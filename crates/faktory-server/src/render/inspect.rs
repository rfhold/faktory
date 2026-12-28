//! Looks and measurements of projects, saved or not, without a stored bundle.

use std::{collections::VecDeque, fmt::Write as _};

use serde_json::{Value, json};

use super::*;
use crate::{model::project::ProjectBundle, visual::VisualCamera};

pub(super) const DIAGNOSTIC_ENV: &str = "FAKTORY_DIAGNOSTIC_FILE";
const MAX_DIAGNOSTIC_BYTES: usize = 128 * 1024;
const MAX_REPORT_BYTES: usize = 4 * 1024 * 1024;
const MAX_FAILURES: usize = 64;
const MAX_WAITING: usize = 8;

/// Last failure details per model. They can quote source, so they never reach logs or storage.
#[derive(Clone, Debug, Default)]
pub struct Failures(Arc<Mutex<VecDeque<Failure>>>);

/// Model id, project revision and details.
type Failure = (String, String, Value);

impl Failures {
    pub(super) fn clear(&self, model_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _, _)| id != model_id);
    }

    pub(super) fn record(&self, model_id: &str, revision: &str, details: Value) {
        self.clear(model_id);
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.push_back((model_id.to_owned(), revision.to_owned(), details));
        if entries.len() > MAX_FAILURES {
            entries.pop_front();
        }
    }

    pub fn get(&self, model_id: &str, revision: &str) -> Option<Value> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(id, at, _)| id == model_id && at == revision)
            .map(|(_, _, details)| details.clone())
    }
}

#[derive(Debug)]
pub enum InspectError {
    /// The source or geometry failed; details name the project line when known.
    Rejected(Value),
    Busy,
    Unavailable(&'static str),
}

#[derive(Clone, Debug)]
pub struct Look {
    pub report: Value,
    pub image: Option<Bytes>,
}

#[derive(Clone, Debug)]
pub struct Inspection {
    pub outputs: Value,
    pub sheets: u64,
    pub measures: Vec<Value>,
    pub printed: String,
    pub looks: Vec<Look>,
    pub models: Vec<(String, Bytes)>,
}

#[derive(Clone, Debug)]
pub struct Inspector {
    repository: Repository,
    config: RenderConfig,
    waiting: Arc<Semaphore>,
    execution: Arc<Semaphore>,
    visual: VisualCoordinator,
    pub failures: Failures,
}

pub(super) fn timed_out(config: &RenderConfig) -> Value {
    json!({
        "code":"timed_out",
        "message":format!(
            "Building took longer than {} seconds. Simplify the geometry, or draft one part at a time.",
            config.timeout.as_secs()
        )
    })
}

pub(super) async fn read_diagnostic(path: &Path) -> Value {
    let unknown = || {
        json!({
            "code":"stopped",
            "message":"The build stopped without saying why. It may have run out of memory or crashed in the geometry kernel."
        })
    };
    let Ok(bytes) = read_bounded(path, MAX_DIAGNOSTIC_BYTES, "missing", "diagnostic").await else {
        return unknown();
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(unknown)
}

/// One readable line for a failure, with its place in the project.
pub fn summary(details: &Value) -> String {
    let mut text = String::new();
    if let Some(kind) = details["type"]
        .as_str()
        .filter(|kind| *kind != "SourceError")
    {
        let _ = write!(text, "{kind}: ");
    }
    text.push_str(details["message"].as_str().unwrap_or("The build failed."));
    if let Some(file) = details["file"].as_str() {
        let _ = write!(text, " ({file}");
        if let Some(line) = details["line"].as_u64() {
            let _ = write!(text, ":{line}");
        }
        text.push(')');
    }
    text
}

impl Inspector {
    pub(super) fn new(
        repository: Repository,
        config: RenderConfig,
        execution: Arc<Semaphore>,
        visual: VisualCoordinator,
    ) -> Self {
        Self {
            repository,
            config,
            waiting: Arc::new(Semaphore::new(MAX_WAITING)),
            execution,
            visual,
            failures: Failures::default(),
        }
    }

    pub async fn run(
        &self,
        model_id: &str,
        project: ProjectBundle,
        looks: &[Value],
        measures: &[Value],
    ) -> Result<Inspection, InspectError> {
        let closure = self
            .repository
            .resolve_draft_closure(model_id, project)
            .await
            .map_err(|error| match error {
                RepositoryError::Unavailable => {
                    InspectError::Unavailable("Faktory storage is temporarily unavailable.")
                }
                _ => InspectError::Rejected(json!({
                    "code":"invalid_project",
                    "message":"The project is not valid. Check that every faktory_models import is a declared requirement, and that no required model depends on this one."
                })),
            })?;
        let _waiting = self
            .waiting
            .clone()
            .try_acquire_owned()
            .map_err(|_| InspectError::Busy)?;
        let _permit = self
            .execution
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| InspectError::Unavailable("The renderer has stopped."))?;
        let directory = tempfile::tempdir()
            .map_err(|_| InspectError::Unavailable("Temporary storage is unavailable."))?;
        let root = directory.path();
        let inputs = materialize_closure(root, model_id, closure)
            .await
            .map_err(InspectError::Unavailable)?;
        let request = root.join("request.json");
        tokio::fs::write(
            &request,
            json!({"looks":looks,"measures":measures}).to_string(),
        )
        .await
        .map_err(|_| InspectError::Unavailable("Temporary storage is unavailable."))?;
        self.execute(root, &inputs, &request).await?;
        self.read(&root.join("output")).await
    }

    async fn execute(
        &self,
        root: &Path,
        (project, entrypoint, dependencies): &(PathBuf, String, PathBuf),
        request: &Path,
    ) -> Result<(), InspectError> {
        let diagnostic = root.join("diagnostic");
        let mut command = tokio::process::Command::new(&self.config.command[0]);
        command
            .args(&self.config.command[1..])
            .arg("inspect")
            .arg(project)
            .arg(entrypoint)
            .arg(dependencies)
            .arg(root.join("output"))
            .arg(request)
            .env(DIAGNOSTIC_ENV, &diagnostic)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|_| InspectError::Unavailable("The renderer could not start."))?;
        #[cfg(unix)]
        let mut guard = StlProcessGuard(child.id());
        let status = tokio::time::timeout(self.config.timeout, child.wait()).await;
        let Ok(status) = status else {
            terminate_renderer(&mut child).await;
            return Err(InspectError::Rejected(timed_out(&self.config)));
        };
        #[cfg(unix)]
        {
            guard.0 = None;
        }
        if status
            .map_err(|_| InspectError::Unavailable("The renderer could not run."))?
            .success()
        {
            Ok(())
        } else {
            Err(InspectError::Rejected(read_diagnostic(&diagnostic).await))
        }
    }

    async fn read(&self, output: &Path) -> Result<Inspection, InspectError> {
        let invalid = |_| InspectError::Unavailable("The renderer returned an invalid result.");
        let bytes = read_bounded(
            &output.join("report.json"),
            MAX_REPORT_BYTES,
            "missing",
            "report",
        )
        .await
        .map_err(invalid)?;
        let mut report: Value = serde_json::from_slice(&bytes)
            .map_err(|_| InspectError::Unavailable("The renderer returned an invalid result."))?;
        let mut models = Vec::new();
        for item in report["outputs"].as_array().into_iter().flatten() {
            let id = item["output_id"].as_str().unwrap_or_default();
            crate::model::validate_model_id(id).map_err(|_| {
                InspectError::Unavailable("The renderer returned an invalid result.")
            })?;
            let glb = read_glb(
                &output.join(format!("{id}.glb")),
                self.config.max_output_bytes,
            )
            .await
            .map_err(invalid)?;
            models.push((id.to_owned(), glb));
        }
        let mut looks = Vec::new();
        for look in report["looks"].as_array().cloned().unwrap_or_default() {
            looks.push(self.look(&output.join("looks"), look).await);
        }
        Ok(Inspection {
            sheets: report["sheets"].as_u64().unwrap_or_default(),
            measures: report["measures"].as_array().cloned().unwrap_or_default(),
            printed: report["printed"].as_str().unwrap_or_default().to_owned(),
            outputs: report["outputs"].take(),
            looks,
            models,
        })
    }

    async fn look(&self, root: &Path, mut report: Value) -> Look {
        let image = match self.picture(root, &report).await {
            Ok(image) => image,
            Err(message) => {
                report = json!({"error":message});
                None
            }
        };
        if let Some(object) = report.as_object_mut() {
            object.remove("file");
        }
        Look { report, image }
    }

    async fn picture(&self, root: &Path, look: &Value) -> Result<Option<Bytes>, &'static str> {
        const INVALID: &str = "This look could not be drawn.";
        let Some(file) = look["file"].as_str() else {
            return Ok(None);
        };
        let path = root.join(safe_relative_path(file).map_err(|()| INVALID)?);
        if path.extension().is_some_and(|extension| extension == "glb") {
            let glb = read_glb(&path, self.config.max_output_bytes).await?;
            let corner = |name: &str| -> Option<[f64; 3]> {
                serde_json::from_value(look["bounds"][name].clone()).ok()
            };
            let (Some(min), Some(max), Some(azimuth), Some(elevation)) = (
                corner("min"),
                corner("max"),
                look["azimuth"].as_f64(),
                look["elevation"].as_f64(),
            ) else {
                return Err(INVALID);
            };
            return self
                .visual
                .render_look(glb, VisualCamera::look(azimuth, elevation, min, max))
                .await
                .map(Some)
                .map_err(|_| {
                    "The picture service is busy or unavailable. Try again, or use style lines."
                });
        }
        let svg = read_svg(&path, MAX_INSTRUCTIONS_SVG_BYTES).await?;
        let page = look["page"]
            .as_u64()
            .and_then(|page| u8::try_from(page).ok());
        match page {
            None => rasterize_projection(&svg),
            Some(0) => rasterize_page(&svg, Page::Drawing),
            Some(page) => rasterize_page(&svg, Page::Instructions(page)),
        }
        .map(Some)
    }
}
