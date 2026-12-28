//! Bounded external renderer orchestration.

use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    fmt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use bytes::Bytes;
use quick_xml::{
    Reader,
    events::{BytesStart, Event},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::{Semaphore, mpsc},
    task::AbortHandle,
};

use crate::model::{
    GeometryFactsRecord, ModelOutputSummaryRecord, OutputManifest, Page, RedrawnSheet,
    RenderedModelOutput, RenderedOutput, Repository, RepositoryError, ShadedProjectionImages,
    TechnicalProjection, TechnicalProjectionImages, release::ResolvedProject,
    validate_geometry_facts, validate_output_summaries,
};
use crate::visual::{UnavailableVisualRenderer, VisualCoordinator, VisualRendererError};

mod inspect;
pub(crate) use inspect::{
    Failures, InspectError, Inspection, Inspector, Look, summary as failure_summary,
};

pub(crate) const PROJECTION_WIDTH: u32 = 640;
pub(crate) const PROJECTION_HEIGHT: u32 = 480;
pub(crate) const MAX_PROJECTION_IMAGE_BYTES: usize = 512 * 1024;
const MAX_DRAWING_SVG_BYTES: usize = 4 * 1024 * 1024;
const MAX_DRAWING_PNG_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_INSTRUCTIONS_SVG_BYTES: usize = 8 * 1024 * 1024;
const MAX_INSTRUCTIONS_PNG_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_VISUAL_IMAGE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_GLB_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_STL_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_BUNDLE_BYTES: u64 = 192 * 1024 * 1024;

#[derive(Clone)]
pub struct RenderConfig {
    pub command: Vec<String>,
    pub queue_capacity: usize,
    pub concurrency: usize,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl fmt::Debug for RenderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RenderConfig")
            .field("queue_capacity", &self.queue_capacity)
            .field("concurrency", &self.concurrency)
            .field("timeout", &self.timeout)
            .field("max_output_bytes", &self.max_output_bytes)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct RenderJob {
    model_id: String,
    revision: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct StlJob {
    model_id: String,
    revision: String,
    output_id: String,
}

type InFlightStl = Arc<Mutex<HashMap<StlJob, Weak<tokio::sync::Mutex<()>>>>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StlError {
    NotFound,
    InvalidGeometry,
    Unavailable,
    Timeout,
}

#[derive(Clone, Debug)]
pub(crate) struct StlCoordinator {
    repository: Repository,
    config: RenderConfig,
    admission: Arc<Semaphore>,
    execution: Arc<Semaphore>,
    execution_slots: u32,
    in_flight: InFlightStl,
}

impl StlCoordinator {
    pub(crate) fn new(repository: Repository, config: RenderConfig, renders: &RenderQueue) -> Self {
        Self {
            repository,
            admission: Arc::new(Semaphore::new(config.queue_capacity.min(16) + 1)),
            execution: renders.execution.clone(),
            execution_slots: renders.execution_slots,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            config,
        }
    }

    pub(crate) async fn get(
        &self,
        model_id: String,
        revision: String,
        output_id: String,
    ) -> Result<Bytes, StlError> {
        tokio::time::timeout(
            self.config.timeout.saturating_mul(3),
            self.get_inner(model_id, revision, output_id),
        )
        .await
        .map_err(|_| StlError::Timeout)?
    }

    async fn get_inner(
        &self,
        model_id: String,
        revision: String,
        output_id: String,
    ) -> Result<Bytes, StlError> {
        let job = StlJob {
            model_id,
            revision,
            output_id,
        };
        if let Some(bytes) = self.lookup(&job).await? {
            return Ok(bytes);
        }
        let _admission = self
            .admission
            .clone()
            .try_acquire_owned()
            .map_err(|_| StlError::Unavailable)?;
        let lock = {
            let mut entries = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.retain(|_, weak| weak.strong_count() > 0);
            entries
                .get(&job)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    entries.insert(job.clone(), Arc::downgrade(&lock));
                    lock
                })
        };
        let _key = lock.lock().await;
        if let Some(bytes) = self.lookup(&job).await? {
            return Ok(bytes);
        }
        let _execution = self
            .execution
            .clone()
            .acquire_many_owned(self.execution_slots)
            .await
            .map_err(|_| StlError::Unavailable)?;
        // A different revision may have succeeded while this request waited for capacity.
        if let Some(bytes) = self.lookup(&job).await? {
            return Ok(bytes);
        }
        let bytes = export_stl(&self.repository, &self.config, &job).await?;
        self.repository
            .cache_stl(&job.model_id, &job.revision, &job.output_id, bytes)
            .await
            .map_err(stl_repository_error)?;
        self.lookup(&job).await?.ok_or(StlError::Unavailable)
    }

    async fn lookup(&self, job: &StlJob) -> Result<Option<Bytes>, StlError> {
        self.repository
            .cached_stl(&job.model_id, &job.revision, &job.output_id)
            .await
            .map_err(stl_repository_error)?
            .map(|bytes| {
                validate_stl(&bytes)?;
                Ok(bytes)
            })
            .transpose()
    }
}

const fn stl_repository_error(error: RepositoryError) -> StlError {
    match error {
        RepositoryError::Invalid | RepositoryError::NotFound => StlError::NotFound,
        RepositoryError::Conflict | RepositoryError::Unavailable | RepositoryError::Corrupt => {
            StlError::Unavailable
        }
    }
}

#[cfg(unix)]
struct StlProcessGuard(Option<u32>);

#[cfg(unix)]
impl Drop for StlProcessGuard {
    fn drop(&mut self) {
        if let Some(id) = self.0
            && let Ok(id) = i32::try_from(id)
            && let Some(group) = rustix::process::Pid::from_raw(id)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

async fn export_stl(
    repository: &Repository,
    config: &RenderConfig,
    job: &StlJob,
) -> Result<Bytes, StlError> {
    let directory = tempfile::tempdir().map_err(|_| StlError::Unavailable)?;
    let (project_root, entrypoint, dependency_root) = tokio::time::timeout(
        config.timeout,
        materialize_render_inputs(
            repository,
            directory.path(),
            &RenderJob {
                model_id: job.model_id.clone(),
                revision: job.revision.clone(),
            },
        ),
    )
    .await
    .map_err(|_| StlError::Timeout)?
    .map_err(|_| StlError::Unavailable)?;
    let destination = directory.path().join("model.stl");
    run_stl_export(
        config,
        job,
        (&project_root, &entrypoint, &dependency_root),
        &destination,
    )
    .await?;
    let metadata = tokio::fs::symlink_metadata(&destination)
        .await
        .map_err(|_| StlError::Unavailable)?;
    if !metadata.is_file() || metadata.len() < 134 || metadata.len() > MAX_STL_BYTES as u64 {
        return Err(StlError::Unavailable);
    }
    let bytes = tokio::fs::read(&destination)
        .await
        .map_err(|_| StlError::Unavailable)?;
    validate_stl(&bytes)?;
    Ok(Bytes::from(bytes))
}

async fn run_stl_export(
    config: &RenderConfig,
    job: &StlJob,
    inputs: (&Path, &str, &Path),
    destination: &Path,
) -> Result<(), StlError> {
    let (project_root, entrypoint, dependency_root) = inputs;
    let mut command = tokio::process::Command::new(&config.command[0]);
    command
        .args(&config.command[1..])
        .arg("export-stl")
        .arg(project_root)
        .arg(entrypoint)
        .arg(dependency_root)
        .arg(destination)
        .arg(&job.output_id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|_| StlError::Unavailable)?;
    let deadline = tokio::time::Instant::now() + config.timeout;
    #[cfg(unix)]
    let mut process_guard = StlProcessGuard(child.id());
    let mut stderr = child.stderr.take().ok_or(StlError::Unavailable)?;
    let capture = async {
        let mut first = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    first.extend_from_slice(&chunk[..n.min(256_usize.saturating_sub(first.len()))]);
                }
            }
        }
        first
    };
    let (status, stderr) = match tokio::time::timeout_at(deadline, async {
        tokio::join!(child.wait(), capture)
    })
    .await
    {
        Ok((Ok(status), stderr)) => (status, stderr),
        Ok((Err(_), _)) => return Err(StlError::Unavailable),
        Err(_) => {
            terminate_renderer(&mut child).await;
            return Err(StlError::Timeout);
        }
    };
    #[cfg(unix)]
    {
        process_guard.0 = None;
    }
    if !status.success() {
        return Err(
            if [
                b"renderer_error=invalid_geometry".as_slice(),
                b"renderer_error=unsupported_geometry",
                b"renderer_error=missing_output",
                b"renderer_error=invalid_stl",
            ]
            .iter()
            .any(|code| stderr.windows(code.len()).any(|window| window == *code))
            {
                StlError::InvalidGeometry
            } else {
                StlError::Unavailable
            },
        );
    }
    Ok(())
}

fn validate_stl(bytes: &[u8]) -> Result<(), StlError> {
    if bytes.len() < 134 || bytes.len() > MAX_STL_BYTES {
        return Err(StlError::Unavailable);
    }
    let triangles = u32::from_le_bytes(
        bytes[80..84]
            .try_into()
            .map_err(|_| StlError::Unavailable)?,
    ) as usize;
    if triangles == 0
        || triangles.checked_mul(50).and_then(|n| n.checked_add(84)) != Some(bytes.len())
        || !bytes[84..].chunks_exact(50).all(|record| {
            record[..48]
                .chunks_exact(4)
                .all(|chunk| f32::from_le_bytes(chunk.try_into().expect("four bytes")).is_finite())
        })
    {
        return Err(StlError::Unavailable);
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct DependencyManifest<'a> {
    format: &'static str,
    root_model_id: &'a str,
    nodes: Vec<DependencyNode<'a>>,
}

#[derive(serde::Serialize)]
struct DependencyNode<'a> {
    model_id: &'a str,
    package: &'a str,
    project_revision: &'a str,
    dependencies: &'a [String],
}

#[derive(Clone, Debug)]
pub struct RenderQueue {
    sender: mpsc::Sender<RenderJob>,
    execution: Arc<Semaphore>,
    execution_slots: u32,
    admitted: Arc<Mutex<HashMap<RenderJob, usize>>>,
    repository: Repository,
    visual: VisualCoordinator,
    inspector: Inspector,
    config: RenderConfig,
    feeder: Arc<Mutex<Option<AbortHandle>>>,
    #[cfg(test)]
    worker: AbortHandle,
}

#[derive(Debug)]
pub struct RenderReservation {
    permit: mpsc::OwnedPermit<RenderJob>,
    admitted: Arc<Mutex<HashMap<RenderJob, usize>>>,
}

impl RenderReservation {
    pub fn submit(self, model_id: String, revision: String) {
        let Self { permit, admitted } = self;
        let job = RenderJob { model_id, revision };
        let should_send = match admitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(job.clone())
        {
            Entry::Vacant(entry) => {
                entry.insert(1);
                true
            }
            Entry::Occupied(mut entry) if *entry.get() == 1 => {
                *entry.get_mut() = 2;
                true
            }
            Entry::Occupied(_) => false,
        };
        if should_send {
            permit.send(job);
        }
    }
}

impl RenderQueue {
    pub fn start(repository: Repository, config: RenderConfig) -> Result<Self, RepositoryError> {
        Self::start_with_visual(
            repository,
            config,
            VisualCoordinator::new(Arc::new(UnavailableVisualRenderer), Duration::from_secs(1)),
        )
    }

    pub fn start_with_visual(
        repository: Repository,
        config: RenderConfig,
        visual: VisualCoordinator,
    ) -> Result<Self, RepositoryError> {
        if config.command.is_empty()
            || config.queue_capacity == 0
            || config.concurrency == 0
            || config.concurrency > Semaphore::MAX_PERMITS
            || config.timeout.is_zero()
            || config.max_output_bytes < 12
        {
            return Err(RepositoryError::Invalid);
        }
        let (sender, mut receiver) = mpsc::channel::<RenderJob>(config.queue_capacity);
        let semaphore = Arc::new(Semaphore::new(config.concurrency));
        let execution = Arc::new(Semaphore::new(config.concurrency));
        let execution_slots =
            u32::try_from(config.concurrency).map_err(|_| RepositoryError::Invalid)?;
        let admitted = Arc::new(Mutex::new(HashMap::new()));
        let worker_admitted = admitted.clone();
        let worker_repository = repository.clone();
        let worker_visual = visual.clone();
        let worker_execution = execution.clone();
        let inspector = Inspector::new(
            repository.clone(),
            config.clone(),
            execution.clone(),
            visual.clone(),
        );
        let worker_failures = inspector.failures.clone();
        let queue_config = config.clone();
        let worker = tokio::spawn(async move {
            loop {
                let Ok(permit) = semaphore.clone().acquire_owned().await else {
                    return;
                };
                let Some(job) = receiver.recv().await else {
                    return;
                };
                let repository = worker_repository.clone();
                let config = config.clone();
                let admitted = worker_admitted.clone();
                let visual = worker_visual.clone();
                let execution = worker_execution.clone();
                let failures = worker_failures.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    run_job(&repository, &config, &visual, &job, &execution, &failures).await;
                    let mut admitted = admitted
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Entry::Occupied(mut entry) = admitted.entry(job) {
                        if *entry.get() == 1 {
                            entry.remove();
                        } else {
                            *entry.get_mut() -= 1;
                        }
                    }
                });
            }
        });
        #[cfg(test)]
        let worker = worker.abort_handle();
        #[cfg(not(test))]
        drop(worker);
        Ok(Self {
            sender,
            execution,
            execution_slots,
            admitted,
            repository,
            visual,
            inspector,
            config: queue_config,
            feeder: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            worker,
        })
    }

    #[must_use]
    pub fn visual(&self) -> VisualCoordinator {
        self.visual.clone()
    }

    pub(crate) const fn inspector(&self) -> &Inspector {
        &self.inspector
    }

    pub async fn reserve(&self) -> Result<RenderReservation, RepositoryError> {
        let permit = self.sender.clone().reserve_owned().await.map_err(|_| {
            self.repository.mark_degraded();
            tracing::warn!("render queue stopped before work could be admitted");
            RepositoryError::Unavailable
        })?;
        Ok(RenderReservation {
            permit,
            admitted: self.admitted.clone(),
        })
    }

    pub async fn reconcile(&self, repository: &Repository) -> Result<usize, RepositoryError> {
        let jobs = repository.reconcile().await?;
        let count = jobs.len();
        let queue = self.clone();
        let repository = repository.clone();
        let feeder = tokio::spawn(async move {
            for (model_id, revision) in jobs {
                let Ok(reservation) = queue.reserve().await else {
                    return;
                };
                reservation.submit(model_id, revision);
            }
            queue.redraw_outdated_sheets(&repository).await;
        })
        .abort_handle();
        let previous = self
            .feeder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(feeder);
        if let Some(previous) = previous {
            previous.abort();
        }
        Ok(count)
    }

    /// Redraws old sheets one model at a time. A failure keeps the sheets that exist.
    async fn redraw_outdated_sheets(&self, repository: &Repository) {
        let outdated = match repository.outdated_sheets().await {
            Ok(outdated) => outdated,
            Err(error) => {
                tracing::warn!(
                    repository.error.kind = error.kind(),
                    "outdated sheets could not be listed"
                );
                return;
            }
        };
        for (model_id, revision) in outdated {
            let job = RenderJob { model_id, revision };
            let sheets = {
                let Ok(_permit) = self.execution.clone().acquire_owned().await else {
                    return;
                };
                redraw_sheets(repository, &self.config, &job).await
            };
            let result = match sheets {
                Ok(sheets) => repository
                    .store_redrawn_sheets(&job.model_id, &job.revision, sheets)
                    .await
                    .map_err(RepositoryError::kind),
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => tracing::info!("sheets redrawn in the current style"),
                Err(error) => tracing::warn!(error, "sheets keep their earlier style"),
            }
        }
    }

    #[cfg(test)]
    fn stop_worker(&self) {
        self.worker.abort();
    }

    #[cfg(test)]
    fn admitted_len(&self) -> usize {
        self.admitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .sum()
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    repository: &Repository,
    config: &RenderConfig,
    visual: &VisualCoordinator,
    job: &RenderJob,
    execution: &Arc<Semaphore>,
    failures: &Failures,
) {
    if !claim_render(repository, job).await {
        return;
    }
    let result = match execution.clone().acquire_owned().await {
        Ok(_permit) => render(repository, config, visual, job, failures).await,
        Err(_) => Err("render capacity unavailable"),
    };
    persist_terminal(repository, job, &result).await;
}

async fn claim_render(repository: &Repository, job: &RenderJob) -> bool {
    let mut delay = Duration::from_millis(50);
    for attempt in 0..5 {
        match repository.set_rendering(&job.model_id, &job.revision).await {
            Ok(claimed) => return claimed,
            Err(RepositoryError::NotFound) => return false,
            Err(_) if attempt < 4 => {
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2);
            }
            Err(error) => {
                repository.mark_degraded();
                tracing::warn!(
                    repository.error.kind = error.kind(),
                    "render claim remains recoverable only by startup reconciliation"
                );
                return false;
            }
        }
    }
    false
}

async fn persist_terminal(
    repository: &Repository,
    job: &RenderJob,
    result: &Result<RenderedOutput, &'static str>,
) {
    let mut delay = Duration::from_millis(50);
    for attempt in 0..5 {
        let persisted = match result {
            Ok(output) => {
                match repository
                    .complete_render(&job.model_id, &job.revision, output.clone())
                    .await
                {
                    Err(RepositoryError::Conflict) => {
                        repository
                            .fail_render(
                                &job.model_id,
                                &job.revision,
                                "rendered artifacts conflict with immutable storage",
                            )
                            .await
                    }
                    result => result,
                }
            }
            Err(message) => {
                repository
                    .fail_render(&job.model_id, &job.revision, message)
                    .await
            }
        };
        match persisted {
            Ok(()) => return,
            Err(_) if attempt < 4 => {
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2);
            }
            Err(error) => {
                repository.mark_degraded();
                tracing::warn!(
                    repository.error.kind = error.kind(),
                    "render terminal state remains recoverable only by startup reconciliation"
                );
                return;
            }
        }
    }
}

async fn render(
    repository: &Repository,
    config: &RenderConfig,
    visual: &VisualCoordinator,
    job: &RenderJob,
    failures: &Failures,
) -> Result<RenderedOutput, &'static str> {
    failures.clear(&job.model_id);
    let directory = tempfile::tempdir().map_err(|_| "temporary storage unavailable")?;
    let output_root = run_renderer(repository, config, job, failures, directory.path()).await?;
    read_rendered_bundle(&output_root, config.max_output_bytes, visual).await
}

async fn redraw_sheets(
    repository: &Repository,
    config: &RenderConfig,
    job: &RenderJob,
) -> Result<Vec<RedrawnSheet>, &'static str> {
    let directory = tempfile::tempdir().map_err(|_| "temporary storage unavailable")?;
    // The model itself is fine, so its last failure stays untouched.
    let failures = Failures::default();
    let output_root = run_renderer(repository, config, job, &failures, directory.path()).await?;
    let (_, parsed) = read_manifest(&output_root, config.max_output_bytes).await?;
    let mut sheets = Vec::new();
    for summary in &parsed.outputs {
        let root = output_root.join("outputs").join(&summary.output_id);
        let (drawing, instructions) = read_pages(&root, summary, config.max_output_bytes).await?;
        for (page, (svg, png)) in summary.pages().zip(drawing.into_iter().chain(instructions)) {
            sheets.push(RedrawnSheet {
                output_id: summary.output_id.clone(),
                page,
                svg,
                png,
            });
        }
    }
    Ok(sheets)
}

async fn run_renderer(
    repository: &Repository,
    config: &RenderConfig,
    job: &RenderJob,
    failures: &Failures,
    directory: &Path,
) -> Result<PathBuf, &'static str> {
    let (project_root, entrypoint, dependency_root) =
        materialize_render_inputs(repository, directory, job).await?;
    let output_root = directory.join("output");
    let mut command = tokio::process::Command::new(&config.command[0]);
    command
        .args(&config.command[1..])
        .arg(&project_root)
        .arg(&entrypoint)
        .arg(&dependency_root)
        .arg(&output_root)
        .env(inspect::DIAGNOSTIC_ENV, directory.join("diagnostic"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|_| "renderer could not start")?;
    let status = if let Ok(status) = tokio::time::timeout(config.timeout, child.wait()).await {
        status.map_err(|_| "renderer could not run")?
    } else {
        terminate_renderer(&mut child).await;
        failures.record(&job.model_id, &job.revision, inspect::timed_out(config));
        return Err("render timed out");
    };
    if !status.success() {
        failures.record(
            &job.model_id,
            &job.revision,
            inspect::read_diagnostic(&directory.join("diagnostic")).await,
        );
        return Err("renderer rejected source");
    }
    Ok(output_root)
}

async fn read_manifest(
    output_root: &Path,
    max_bytes: usize,
) -> Result<(Bytes, OutputManifest), &'static str> {
    let manifest = read_bounded(
        &output_root.join("outputs.json"),
        max_bytes,
        "renderer produced no output manifest",
        "rendered manifest",
    )
    .await?;
    let parsed: OutputManifest =
        serde_json::from_slice(&manifest).map_err(|_| "rendered output manifest is invalid")?;
    if parsed.format != OutputManifest::FORMAT
        || parsed.outputs.is_empty()
        || parsed.outputs.len() > 64
        || parsed
            .canonical_bytes()
            .map_err(|_| "rendered output manifest is invalid")?
            != manifest
    {
        return Err("rendered output manifest is invalid");
    }
    validate_output_summaries(&parsed.outputs)
        .map_err(|_| "rendered output manifest is invalid")?;
    validate_bundle_size(output_root, &parsed).await?;
    Ok((manifest, parsed))
}

async fn read_rendered_bundle(
    output_root: &Path,
    max_bytes: usize,
    visual: &VisualCoordinator,
) -> Result<RenderedOutput, &'static str> {
    let (manifest, parsed) = read_manifest(output_root, max_bytes).await?;
    let mut outputs = Vec::with_capacity(parsed.outputs.len());
    for summary in parsed.outputs {
        let root = output_root.join("outputs").join(&summary.output_id);
        let glb = read_glb(&root.join("model.glb"), max_bytes).await?;
        let preview = read_svg(&root.join("preview.svg"), max_bytes).await?;
        let (drawing, instructions) = read_pages(&root, &summary, max_bytes).await?;
        let facts = read_facts(&root.join("facts.json"), max_bytes).await?;
        if facts != summary.facts {
            return Err("rendered facts do not match output manifest");
        }
        let mut images = Vec::with_capacity(TechnicalProjection::ALL.len());
        for projection in TechnicalProjection::ALL {
            let svg = read_svg(
                &root
                    .join("projections")
                    .join(format!("{}.svg", projection.as_str())),
                max_bytes,
            )
            .await?;
            images.push(rasterize_projection(&svg)?);
        }
        let [isometric, front, back, left, right, top, bottom] = images
            .try_into()
            .map_err(|_| "renderer produced incomplete projections")?;
        let projections = TechnicalProjectionImages {
            isometric,
            front,
            back,
            left,
            right,
            top,
            bottom,
        };
        let shaded = if summary.primary {
            Some(render_shaded(visual, glb.clone()).await?)
        } else {
            None
        };
        outputs.push(RenderedModelOutput {
            summary,
            glb,
            preview,
            drawing,
            instructions,
            projections,
            shaded,
        });
    }
    Ok(RenderedOutput { manifest, outputs })
}

async fn validate_bundle_size(
    output_root: &Path,
    manifest: &OutputManifest,
) -> Result<(), &'static str> {
    let mut total = 0_u64;
    add_bundle_file_size(&mut total, &output_root.join("outputs.json")).await?;
    for summary in &manifest.outputs {
        let root = output_root.join("outputs").join(&summary.output_id);
        for relative in ["model.glb", "preview.svg", "facts.json"] {
            add_bundle_file_size(&mut total, &root.join(relative)).await?;
        }
        for page in summary.pages() {
            add_bundle_file_size(&mut total, &root.join(page.filename(false))).await?;
        }
        for projection in TechnicalProjection::ALL {
            add_bundle_file_size(
                &mut total,
                &root
                    .join("projections")
                    .join(format!("{}.svg", projection.as_str())),
            )
            .await?;
        }
    }
    Ok(())
}

async fn add_bundle_file_size(total: &mut u64, path: &Path) -> Result<(), &'static str> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| "rendered output bundle is invalid")?;
    if !metadata.is_file() {
        return Err("rendered output bundle is invalid");
    }
    *total =
        checked_bundle_total(*total, metadata.len()).ok_or("rendered output bundle is invalid")?;
    Ok(())
}

fn checked_bundle_total(total: u64, file_size: u64) -> Option<u64> {
    total
        .checked_add(file_size)
        .filter(|total| *total <= MAX_BUNDLE_BYTES)
}

async fn materialize_render_inputs(
    repository: &Repository,
    staging_root: &Path,
    job: &RenderJob,
) -> Result<(PathBuf, String, PathBuf), &'static str> {
    let closure = repository
        .resolve_project_closure(&job.model_id, &job.revision)
        .await
        .map_err(|_| "model dependency closure unavailable")?;
    materialize_closure(staging_root, &job.model_id, closure).await
}

#[allow(clippy::too_many_lines)]
async fn materialize_closure(
    staging_root: &Path,
    model_id: &str,
    closure: Vec<ResolvedProject>,
) -> Result<(PathBuf, String, PathBuf), &'static str> {
    let project = closure
        .iter()
        .find(|item| item.identity.model_id == model_id)
        .ok_or("project unavailable")?
        .project
        .clone();
    let project_root = staging_root.join("project");
    let dependency_root = staging_root.join("dependencies");
    tokio::fs::create_dir(&project_root)
        .await
        .map_err(|_| "temporary storage unavailable")?;
    tokio::fs::create_dir(&dependency_root)
        .await
        .map_err(|_| "temporary storage unavailable")?;

    let mut project_paths = BTreeSet::new();
    for file in &project.files {
        materialize_file(
            &project_root,
            &file.path,
            file.content.as_bytes(),
            &mut project_paths,
        )
        .await
        .map_err(|()| "project unavailable")?;
    }

    let mut dependency_paths = BTreeSet::new();
    materialize_file(
        &dependency_root,
        "faktory_models/__init__.py",
        b"",
        &mut dependency_paths,
    )
    .await
    .map_err(|()| "temporary storage unavailable")?;
    for resolved in &closure {
        let package = format!(
            "faktory_models/m_{}",
            resolved.identity.model_id.replace('-', "_")
        );
        let mut exported = false;
        for file in resolved.project.files.iter().filter(|file| {
            file.path == "faktory_model/__init__.py" || file.path.starts_with("faktory_model/")
        }) {
            exported = true;
            let suffix = file
                .path
                .strip_prefix("faktory_model/")
                .ok_or("model dependency closure unavailable")?;
            materialize_file(
                &dependency_root,
                &format!("{package}/{suffix}"),
                file.content.as_bytes(),
                &mut dependency_paths,
            )
            .await
            .map_err(|()| "model dependency closure unavailable")?;
        }
        if !exported && resolved.identity.model_id == model_id {
            materialize_file(
                &dependency_root,
                &format!("{package}/__init__.py"),
                b"",
                &mut dependency_paths,
            )
            .await
            .map_err(|()| "temporary storage unavailable")?;
        }
    }
    let manifest = DependencyManifest {
        format: "faktory-model-dependencies-v1",
        root_model_id: model_id,
        nodes: closure
            .iter()
            .map(|item| DependencyNode {
                model_id: &item.identity.model_id,
                package: &item.identity.package,
                project_revision: &item.identity.project_revision,
                dependencies: &item.identity.dependencies,
            })
            .collect(),
    };
    let mut manifest_bytes =
        serde_json::to_vec(&manifest).map_err(|_| "model dependency closure unavailable")?;
    manifest_bytes.push(b'\n');
    materialize_file(
        &dependency_root,
        "dependencies.json",
        &manifest_bytes,
        &mut dependency_paths,
    )
    .await
    .map_err(|()| "temporary storage unavailable")?;
    safe_relative_path(&project.entrypoint).map_err(|()| "project unavailable")?;
    Ok((project_root, project.entrypoint, dependency_root))
}

async fn materialize_file(
    root: &Path,
    relative: &str,
    content: &[u8],
    paths: &mut BTreeSet<PathBuf>,
) -> Result<(), ()> {
    let relative = safe_relative_path(relative)?;
    if !paths.insert(relative.clone()) {
        return Err(());
    }
    let destination = root.join(relative);
    let parent = destination.parent().ok_or(())?;
    tokio::fs::create_dir_all(parent).await.map_err(|_| ())?;
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await
        .map_err(|_| ())?;
    output.write_all(content).await.map_err(|_| ())?;
    output.flush().await.map_err(|_| ())
}

fn safe_relative_path(path: &str) -> Result<PathBuf, ()> {
    if path.is_empty() {
        return Err(());
    }
    let path = Path::new(path);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(());
    }
    Ok(path.to_owned())
}

async fn render_shaded(
    visual: &VisualCoordinator,
    glb: Bytes,
) -> Result<ShadedProjectionImages, &'static str> {
    let shaded = visual
        .render_canonical(glb)
        .await
        .map_err(|error| match error {
            VisualRendererError::Unavailable => "visual renderer unavailable",
            VisualRendererError::InvalidResponse => "visual renderer returned invalid output",
        })?;
    let [
        shaded_isometric,
        shaded_front,
        shaded_back,
        shaded_left,
        shaded_right,
        shaded_top,
        shaded_bottom,
    ] = shaded
        .images
        .into_iter()
        .map(|(_, image)| image)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "visual renderer produced incomplete projections")?;
    Ok(ShadedProjectionImages {
        isometric: shaded_isometric,
        front: shaded_front,
        back: shaded_back,
        left: shaded_left,
        right: shaded_right,
        top: shaded_top,
        bottom: shaded_bottom,
    })
}

async fn read_pages(
    root: &Path,
    summary: &ModelOutputSummaryRecord,
    max_bytes: usize,
) -> Result<(Option<(Bytes, Bytes)>, Vec<(Bytes, Bytes)>), &'static str> {
    let mut drawing = None;
    let mut instructions = Vec::new();
    for page in summary.pages() {
        let limit = match page {
            Page::Drawing => MAX_DRAWING_SVG_BYTES,
            Page::Instructions(_) => MAX_INSTRUCTIONS_SVG_BYTES,
        };
        let svg = read_bounded(
            &root.join(page.filename(false)),
            max_bytes.min(limit),
            "renderer produced no drawing",
            "rendered drawing",
        )
        .await?;
        let png = rasterize_page(&svg, page)?;
        match page {
            Page::Drawing => drawing = Some((svg, png)),
            Page::Instructions(_) => instructions.push((svg, png)),
        }
    }
    Ok((drawing, instructions))
}

fn drawing_attribute(name: &str, value: &str) -> bool {
    let number = |s: &str| s.parse::<f32>().is_ok_and(|n| n.abs() <= 1_000_000.0);
    match name {
        "fill" | "stroke" => {
            matches!(value, "none" | "white" | "black")
                || value.strip_prefix('#').is_some_and(|hex| {
                    matches!(hex.len(), 3 | 6) && hex.bytes().all(|b| b.is_ascii_hexdigit())
                })
        }
        "stroke-linecap" => matches!(value, "butt" | "round" | "square"),
        "stroke-linejoin" => matches!(value, "miter" | "round" | "bevel"),
        "fill-rule" => matches!(value, "nonzero" | "evenodd"),
        "stroke-dasharray" => {
            value == "none"
                || value.len() <= 128
                    && value.split([',', ' ']).filter(|s| !s.is_empty()).all(|s| {
                        s.parse::<f32>()
                            .is_ok_and(|n| (0.1..=10_000.0).contains(&n))
                    })
        }
        "opacity" | "fill-opacity" | "stroke-opacity" => {
            value.parse::<f32>().is_ok_and(|n| (0.0..=1.0).contains(&n))
        }
        "x" | "y" | "width" | "height" | "x1" | "x2" | "y1" | "y2" | "cx" | "cy" | "r" | "rx"
        | "ry" | "stroke-width" | "stroke-dashoffset" | "stroke-miterlimit" => number(value),
        "transform" => value.split_terminator(')').all(|step| {
            step.split_once('(').is_some_and(|(kind, args)| {
                matches!(
                    kind.trim_matches([',', ' ', '\t', '\n']),
                    "matrix" | "translate" | "scale" | "rotate" | "skewX" | "skewY"
                ) && args.split([',', ' ']).filter(|s| !s.is_empty()).all(number)
            })
        }),
        "viewBox" | "points" | "d" => value.bytes().all(|b| {
            b.is_ascii_digit()
                || b.is_ascii_whitespace()
                || b"+-.,eE".contains(&b)
                || (name == "d" && b"MmLlHhVvCcSsQqTtAaZz".contains(&b))
        }),
        _ => false,
    }
}

pub(crate) fn validate_page(svg: &[u8], page: Page) -> Result<(u16, usize), &'static str> {
    const INVALID: &str = "rendered drawing is invalid";
    const SVG_NS: &str = "http://www.w3.org/2000/svg";
    let text = std::str::from_utf8(svg).map_err(|_| INVALID)?;
    if text.contains("<!") || text.contains("<?") || text.contains('&') {
        return Err(INVALID);
    }
    let document = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            nodes_limit: 50_000,
            ..Default::default()
        },
    )
    .map_err(|_| INVALID)?;
    let root = document.root_element();
    let (height, png_limit): (u16, usize) = match page {
        Page::Drawing => (900, MAX_DRAWING_PNG_BYTES),
        Page::Instructions(_) => (1600, MAX_INSTRUCTIONS_PNG_BYTES),
    };
    if !root.has_tag_name((SVG_NS, "svg"))
        || root.attribute("width") != Some("1200")
        || root.attribute("height") != Some(height.to_string().as_str())
    {
        return Err(INVALID);
    }
    for node in root.descendants() {
        if node.is_text() && node.text().is_some_and(|s| s.trim().is_empty()) {
            continue;
        }
        if node.ancestors().take(18).count() > 17
            || node.tag_name().namespace() != Some(SVG_NS)
            || node
                .namespaces()
                .any(|ns| ns.name().is_some() || ns.uri() != SVG_NS)
            || (node != root
                && !matches!(
                    node.tag_name().name(),
                    "g" | "path" | "rect" | "circle" | "line" | "polyline" | "polygon"
                ))
            || node.attributes().any(|attr| {
                attr.namespace().is_some() || !drawing_attribute(attr.name(), attr.value())
            })
        {
            return Err(INVALID);
        }
    }
    Ok((height, png_limit))
}

fn rasterize_page(svg: &[u8], page: Page) -> Result<Bytes, &'static str> {
    const INVALID: &str = "rendered drawing is invalid";
    let (height, png_limit) = validate_page(svg, page)?;
    let png = rasterize_svg(svg, 1200.0, f32::from(height)).map_err(|_| INVALID)?;
    if png.len() > png_limit {
        return Err(INVALID);
    }
    Ok(png)
}

fn rasterize_projection(svg: &[u8]) -> Result<Bytes, &'static str> {
    let png = rasterize_svg(svg, 640.0, 480.0)?;
    validate_projection_png(&png)?;
    Ok(png)
}

fn rasterize_svg(svg: &[u8], width: f32, height: f32) -> Result<Bytes, &'static str> {
    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
        .map_err(|_| "rendered projection is invalid")?;
    let expected_size =
        resvg::tiny_skia::Size::from_wh(width, height).ok_or("invalid projection dimensions")?;
    if tree.size() != expected_size {
        return Err("rendered projection has invalid dimensions");
    }
    let size = expected_size.to_int_size();
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size.width(), size.height())
        .ok_or("projection rasterization failed")?;
    pixmap.fill(resvg::tiny_skia::Color::WHITE);
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::default(),
        &mut pixmap.as_mut(),
    );
    let png = pixmap
        .encode_png()
        .map_err(|_| "projection encoding failed")?;
    Ok(Bytes::from(png))
}

pub(crate) fn validate_projection_png(png: &[u8]) -> Result<(), &'static str> {
    validate_png(png, MAX_PROJECTION_IMAGE_BYTES)
}

pub(crate) fn validate_visual_png(png: &[u8]) -> Result<(), &'static str> {
    validate_png(png, MAX_VISUAL_IMAGE_BYTES)
}

fn validate_png(png: &[u8], max_bytes: usize) -> Result<(), &'static str> {
    if png.len() > max_bytes
        || png.len() < 24
        || &png[..8] != b"\x89PNG\r\n\x1a\n"
        || &png[12..16] != b"IHDR"
        || u32::from_be_bytes(
            png[16..20]
                .try_into()
                .map_err(|_| "rendered projection is invalid")?,
        ) != PROJECTION_WIDTH
        || u32::from_be_bytes(
            png[20..24]
                .try_into()
                .map_err(|_| "rendered projection is invalid")?,
        ) != PROJECTION_HEIGHT
    {
        return Err("rendered projection has invalid size");
    }
    let decoded =
        resvg::tiny_skia::Pixmap::decode_png(png).map_err(|_| "rendered projection is invalid")?;
    if decoded.width() != PROJECTION_WIDTH
        || decoded.height() != PROJECTION_HEIGHT
        || decoded.pixels().iter().any(|pixel| pixel.alpha() != 255)
    {
        return Err("rendered projection is invalid");
    }
    Ok(())
}

#[cfg(unix)]
async fn terminate_renderer(child: &mut tokio::process::Child) {
    if let Some(id) = child.id()
        && let Ok(id) = i32::try_from(id)
        && let Some(group) = rustix::process::Pid::from_raw(id)
    {
        let _kill_result =
            rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    drop(child.wait().await);
}

#[cfg(not(unix))]
async fn terminate_renderer(child: &mut tokio::process::Child) {
    drop(child.kill().await);
    drop(child.wait().await);
}

async fn read_glb(path: &Path, max_bytes: usize) -> Result<Bytes, &'static str> {
    let max_bytes = max_bytes.min(MAX_GLB_BYTES);
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|_| "renderer produced no artifact")?;
    let length = usize::try_from(metadata.len()).map_err(|_| "rendered artifact is too large")?;
    if length < 12 || length > max_bytes {
        return Err("rendered artifact has invalid size");
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| "rendered artifact is unavailable")?;
    if bytes.len() < 12 || bytes.len() > max_bytes {
        return Err("rendered artifact has invalid size");
    }
    if &bytes[0..4] != b"glTF"
        || u32::from_le_bytes(
            bytes[4..8]
                .try_into()
                .map_err(|_| "rendered artifact is invalid")?,
        ) != 2
        || usize::try_from(u32::from_le_bytes(
            bytes[8..12]
                .try_into()
                .map_err(|_| "rendered artifact is invalid")?,
        ))
        .ok()
            != Some(bytes.len())
    {
        return Err("rendered artifact is invalid");
    }
    validate_glb_chunks(&bytes)?;
    Ok(Bytes::from(bytes))
}

fn validate_glb_chunks(bytes: &[u8]) -> Result<(), &'static str> {
    const JSON_CHUNK: u32 = 0x4e4f_534a;
    const BIN_CHUNK: u32 = 0x004e_4942;
    let mut offset = 12;
    let (json_type, json) = read_glb_chunk(bytes, &mut offset)?;
    if json_type != JSON_CHUNK || json.is_empty() {
        return Err("rendered artifact is invalid");
    }
    let mut values = serde_json::Deserializer::from_slice(json).into_iter::<serde_json::Value>();
    let Some(Ok(value)) = values.next() else {
        return Err("rendered artifact is invalid");
    };
    if !value.is_object()
        || !json[values.byte_offset()..]
            .iter()
            .all(|byte| *byte == b' ')
    {
        return Err("rendered artifact is invalid");
    }
    if offset < bytes.len() {
        let (bin_type, _) = read_glb_chunk(bytes, &mut offset)?;
        if bin_type != BIN_CHUNK {
            return Err("rendered artifact is invalid");
        }
    }
    if offset != bytes.len() {
        return Err("rendered artifact is invalid");
    }
    Ok(())
}

fn read_glb_chunk<'a>(
    bytes: &'a [u8],
    offset: &mut usize,
) -> Result<(u32, &'a [u8]), &'static str> {
    let header_end = offset
        .checked_add(8)
        .filter(|end| *end <= bytes.len())
        .ok_or("rendered artifact is invalid")?;
    let length = usize::try_from(u32::from_le_bytes(
        bytes[*offset..*offset + 4]
            .try_into()
            .map_err(|_| "rendered artifact is invalid")?,
    ))
    .map_err(|_| "rendered artifact is invalid")?;
    if length % 4 != 0 {
        return Err("rendered artifact is invalid");
    }
    let chunk_type = u32::from_le_bytes(
        bytes[*offset + 4..header_end]
            .try_into()
            .map_err(|_| "rendered artifact is invalid")?,
    );
    let chunk_end = header_end
        .checked_add(length)
        .filter(|end| *end <= bytes.len())
        .ok_or("rendered artifact is invalid")?;
    *offset = chunk_end;
    Ok((chunk_type, &bytes[header_end..chunk_end]))
}

async fn read_svg(path: &Path, max_bytes: usize) -> Result<Bytes, &'static str> {
    let bytes = read_bounded(
        path,
        max_bytes,
        "renderer produced no preview",
        "rendered preview",
    )
    .await?;
    let svg = std::str::from_utf8(&bytes).map_err(|_| "rendered preview is invalid")?;
    validate_svg(svg)?;
    Ok(bytes)
}

async fn read_facts(path: &Path, max_bytes: usize) -> Result<GeometryFactsRecord, &'static str> {
    let bytes = read_bounded(
        path,
        max_bytes,
        "renderer produced no facts",
        "rendered facts",
    )
    .await?;
    let facts: GeometryFactsRecord =
        serde_json::from_slice(&bytes).map_err(|_| "rendered facts are invalid")?;
    validate_geometry_facts(facts).map_err(|_| "rendered facts are invalid")?;
    Ok(facts)
}

async fn read_bounded(
    path: &Path,
    max_bytes: usize,
    missing: &'static str,
    description: &'static str,
) -> Result<Bytes, &'static str> {
    let metadata = tokio::fs::metadata(path).await.map_err(|_| missing)?;
    let length = usize::try_from(metadata.len()).map_err(|_| match description {
        "rendered preview" => "rendered preview is too large",
        "rendered drawing" => "rendered drawing is too large",
        _ => "rendered facts are too large",
    })?;
    if length == 0 || length > max_bytes {
        return Err(match description {
            "rendered preview" => "rendered preview has invalid size",
            "rendered drawing" => "rendered drawing has invalid size",
            _ => "rendered facts have invalid size",
        });
    }
    let bytes = tokio::fs::read(path).await.map_err(|_| match description {
        "rendered preview" => "rendered preview is unavailable",
        "rendered drawing" => "rendered drawing is unavailable",
        _ => "rendered facts are unavailable",
    })?;
    if bytes.is_empty() || bytes.len() > max_bytes {
        return Err(match description {
            "rendered preview" => "rendered preview has invalid size",
            "rendered drawing" => "rendered drawing has invalid size",
            _ => "rendered facts have invalid size",
        });
    }
    Ok(Bytes::from(bytes))
}

fn validate_svg(svg: &str) -> Result<(), &'static str> {
    let mut reader = Reader::from_str(svg);
    let mut depth = 0_usize;
    let mut root_seen = false;
    let mut root_closed = false;
    let mut declaration_seen = false;
    loop {
        let event = reader
            .read_event()
            .map_err(|_| "rendered preview is invalid")?;
        match event {
            Event::Start(element) => {
                if root_closed || (depth == 0 && root_seen) {
                    return Err("rendered preview is invalid");
                }
                validate_svg_element(&element, reader.decoder(), depth == 0)?;
                root_seen = true;
                depth = depth.checked_add(1).ok_or("rendered preview is invalid")?;
            }
            Event::Empty(element) => {
                if root_closed || (depth == 0 && root_seen) {
                    return Err("rendered preview is invalid");
                }
                validate_svg_element(&element, reader.decoder(), depth == 0)?;
                root_seen = true;
                if depth == 0 {
                    root_closed = true;
                }
            }
            Event::End(_) => {
                depth = depth.checked_sub(1).ok_or("rendered preview is invalid")?;
                if depth == 0 {
                    root_closed = true;
                }
            }
            Event::Decl(_) if !declaration_seen && !root_seen => declaration_seen = true,
            Event::Text(text) if text.iter().all(u8::is_ascii_whitespace) => {}
            Event::Comment(_) => {}
            Event::Eof if root_seen && root_closed && depth == 0 => return Ok(()),
            Event::Eof | Event::Decl(_) | Event::Text(_) => {
                return Err("rendered preview is invalid");
            }
            Event::CData(_) | Event::PI(_) | Event::DocType(_) | Event::GeneralRef(_) => {
                return Err("rendered preview contains active content");
            }
        }
    }
}

fn validate_svg_element(
    element: &BytesStart<'_>,
    decoder: quick_xml::encoding::Decoder,
    root: bool,
) -> Result<(), &'static str> {
    let name = element.name();
    let name = name.as_ref();
    if (root && name != b"svg") || !matches!(name, b"svg" | b"g" | b"path") {
        return Err("rendered preview contains active content");
    }
    for attribute in element.attributes() {
        let attribute = attribute.map_err(|_| "rendered preview is invalid")?;
        let key = attribute.key.as_ref();
        let local_key = key.rsplit(|byte| *byte == b':').next().unwrap_or(key);
        let lowercase_key = local_key.to_ascii_lowercase();
        if lowercase_key.len() > 2 && lowercase_key.starts_with(b"on") {
            return Err("rendered preview contains active content");
        }
        let value = attribute
            .decode_and_unescape_value(decoder)
            .map_err(|_| "rendered preview is invalid")?;
        let value = value.trim();
        if matches!(lowercase_key.as_slice(), b"href" | b"src")
            && !value.is_empty()
            && !value.starts_with('#')
        {
            return Err("rendered preview contains active content");
        }
        if lowercase_key == b"style" {
            let lowercase_value = value.to_ascii_lowercase();
            if lowercase_value.contains("url(")
                || lowercase_value.contains("@import")
                || lowercase_value.contains("expression(")
            {
                return Err("rendered preview contains active content");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        io,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::prelude::*;

    use super::*;
    use crate::model::project::ProjectFile;
    use crate::storage::{
        InMemoryObjectStore, ObjectStore, PutCondition, StorageError, StoredObject,
    };
    use crate::visual::{VisualRenderResult, VisualRenderSpec, VisualRenderer};

    const PRIVATE_SENTINEL: &str = "private-render-repository-material";

    #[derive(Debug)]
    struct SuccessfulVisualRenderer;

    #[async_trait]
    impl VisualRenderer for SuccessfulVisualRenderer {
        async fn render(
            &self,
            _glb: Bytes,
            spec: VisualRenderSpec,
        ) -> Result<VisualRenderResult, VisualRendererError> {
            let mut pixmap = resvg::tiny_skia::Pixmap::new(PROJECTION_WIDTH, PROJECTION_HEIGHT)
                .expect("visual pixmap");
            pixmap.fill(resvg::tiny_skia::Color::WHITE);
            let image = Bytes::from(pixmap.encode_png().expect("visual PNG"));
            let names: Vec<&str> = match spec {
                VisualRenderSpec::Canonical { .. } => TechnicalProjection::ALL
                    .into_iter()
                    .map(TechnicalProjection::as_str)
                    .collect(),
                VisualRenderSpec::View { .. } => vec!["view"],
            };
            Ok(VisualRenderResult {
                images: names
                    .into_iter()
                    .map(|name| (name.to_owned(), image.clone()))
                    .collect(),
            })
        }
    }

    fn visual() -> VisualCoordinator {
        VisualCoordinator::new(Arc::new(SuccessfulVisualRenderer), Duration::from_secs(1))
    }

    #[derive(Debug, Default)]
    struct TransientPutFailures {
        inner: InMemoryObjectStore,
        remaining: AtomicUsize,
        attempts: AtomicUsize,
    }

    #[async_trait]
    impl ObjectStore for TransientPutFailures {
        async fn get(&self, key: &str) -> Result<StoredObject, StorageError> {
            self.inner.get(key).await
        }

        async fn list(&self, prefix: &str) -> Result<Vec<String>, StorageError> {
            self.inner.list(prefix).await
        }

        async fn put(
            &self,
            key: &str,
            bytes: Bytes,
            condition: PutCondition,
        ) -> Result<String, StorageError> {
            if key.ends_with("/model.json") {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                if self
                    .remaining
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .is_ok()
                {
                    return Err(StorageError::Unavailable);
                }
            }
            self.inner.put(key, bytes, condition).await
        }

        async fn delete(&self, key: &str, expected_etag: &str) -> Result<(), StorageError> {
            self.inner.delete(key, expected_etag).await
        }

        async fn ready(&self) -> Result<(), StorageError> {
            self.inner.ready().await
        }
    }

    #[derive(Clone, Debug, Default)]
    struct RecordingWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for RecordingWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("recording writer").extend(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn warning_subscriber(output: &RecordingWriter) -> tracing::Dispatch {
        let writer = output.clone();
        tracing::Dispatch::new(
            tracing_subscriber::registry().with(
                tracing_subscriber::fmt::layer()
                    .event_format(crate::observability::JsonEventFormatter)
                    .with_writer(move || writer.clone())
                    .with_filter(crate::observability::json_filter()),
            ),
        )
    }

    fn assert_repository_warning(output: &RecordingWriter, message: &str) {
        let stdout = String::from_utf8(output.0.lock().expect("recording writer").clone())
            .expect("UTF-8 stdout");
        assert!(!stdout.contains(PRIVATE_SENTINEL));
        let events = stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON event"))
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 1, "unexpected warning events: {stdout}");
        let event = events[0].as_object().expect("event object");
        assert_eq!(event["level"], "WARN");
        assert_eq!(event["message"], message);
        assert_eq!(event["repository.error.kind"], "unavailable");
        assert_eq!(event["target"], "faktory_server::render");
        assert!(event["timestamp"].is_string());
        assert_eq!(
            event.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "level",
                "message",
                "repository.error.kind",
                "target",
                "timestamp",
            ])
        );
    }

    fn glb_fixture(bin: Option<&[u8]>) -> Vec<u8> {
        let json = br#"{"asset":{"version":"2.0"}} "#;
        let length = 12 + 8 + json.len() + bin.map_or(0, |bin| 8 + bin.len());
        let mut bytes = Vec::with_capacity(length);
        bytes.extend_from_slice(b"glTF");
        bytes.extend_from_slice(&2_u32.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(length).expect("fixture length").to_le_bytes());
        bytes.extend_from_slice(
            &u32::try_from(json.len())
                .expect("JSON length")
                .to_le_bytes(),
        );
        bytes.extend_from_slice(b"JSON");
        bytes.extend_from_slice(json);
        if let Some(bin) = bin {
            bytes.extend_from_slice(&u32::try_from(bin.len()).expect("BIN length").to_le_bytes());
            bytes.extend_from_slice(b"BIN\0");
            bytes.extend_from_slice(bin);
        }
        bytes
    }

    fn pseudo_projection_png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend_from_slice(&PROJECTION_WIDTH.to_be_bytes());
        bytes.extend_from_slice(&PROJECTION_HEIGHT.to_be_bytes());
        bytes
    }

    fn rendered_output(glb: &'static [u8]) -> RenderedOutput {
        let summary = crate::model::ModelOutputSummaryRecord {
            drawing: false,
            instructions: false,
            instruction_pages: None,
            printable: None,
            output_id: "primary".to_owned(),
            role: crate::model::OutputRoleRecord::Assembly,
            primary: true,
            facts: GeometryFactsRecord {
                volume_cubic_millimeters: 1.0,
                size_millimeters: crate::model::GeometrySizeRecord {
                    x: 1.0,
                    y: 1.0,
                    z: 1.0,
                },
            },
        };
        RenderedOutput {
            manifest: OutputManifest {
                format: OutputManifest::FORMAT.to_owned(),
                outputs: vec![summary.clone()],
            }
            .canonical_bytes()
            .expect("manifest"),
            outputs: vec![RenderedModelOutput {
                drawing: None,
                instructions: Vec::new(),
                summary,
                glb: Bytes::from_static(glb),
                preview: Bytes::from_static(b"<svg></svg>"),
                projections: TechnicalProjectionImages::all(Bytes::from_static(b"png")),
                shaded: Some(ShadedProjectionImages::all(Bytes::from_static(
                    b"shaded-png",
                ))),
            }],
        }
    }

    #[test]
    fn accepts_only_normal_relative_staging_paths() {
        assert_eq!(
            safe_relative_path("parts/main.py"),
            Ok(PathBuf::from("parts/main.py"))
        );
        for path in ["", ".", "../main.py", "parts/../main.py", "/main.py"] {
            assert_eq!(safe_relative_path(path), Err(()), "accepted {path}");
        }
    }

    #[test]
    fn stl_binary_validation_rejects_truncated_nonfinite_and_oversized_data() {
        let mut valid = vec![0; 134];
        valid[80..84].copy_from_slice(&1_u32.to_le_bytes());
        valid[84..88].copy_from_slice(&1_f32.to_le_bytes());
        assert_eq!(validate_stl(&valid), Ok(()));
        let mut truncated = valid.clone();
        truncated.pop();
        assert_eq!(validate_stl(&truncated), Err(StlError::Unavailable));
        let mut nonfinite = valid.clone();
        nonfinite[84..88].copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert_eq!(validate_stl(&nonfinite), Err(StlError::Unavailable));
        assert_eq!(
            validate_stl(&vec![0; MAX_STL_BYTES + 1]),
            Err(StlError::Unavailable)
        );
        assert_eq!(MAX_STL_BYTES, 64 * 1024 * 1024);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stl_parent_exit_with_inherited_stderr_kills_descendant_on_timeout_and_cancel() {
        for cancel in [false, true] {
            let directory = tempfile::tempdir().expect("test directory");
            let ready = directory.path().join("ready");
            let survived = directory.path().join("survived");
            let script = "( printf ready > \"$1\"; sleep 1; printf survived > \"$2\" ) & while [ ! -f \"$1\" ]; do sleep 0.01; done; exit 0";
            let config = RenderConfig {
                command: vec![
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    script.to_owned(),
                    "stl-test".to_owned(),
                    ready.to_string_lossy().into_owned(),
                    survived.to_string_lossy().into_owned(),
                ],
                queue_capacity: 1,
                concurrency: 1,
                timeout: Duration::from_millis(200),
                max_output_bytes: 1024,
            };
            let job = StlJob {
                model_id: "test".to_owned(),
                revision: "test".to_owned(),
                output_id: "primary".to_owned(),
            };
            let destination = directory.path().join("model.stl");
            let mut export = tokio::spawn(async move {
                run_stl_export(
                    &config,
                    &job,
                    (Path::new("/"), "main.py", Path::new("/")),
                    &destination,
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                while !ready.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("descendant started");
            if cancel {
                // Give the short-lived parent time to exit before cancelling the pipe wait.
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(!export.is_finished(), "stderr pipe should still be open");
                export.abort();
                assert!(export.await.expect_err("cancelled export").is_cancelled());
            } else {
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(1), &mut export)
                        .await
                        .expect("bounded stderr wait")
                        .expect("export task"),
                    Err(StlError::Timeout)
                );
            }
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert!(!survived.exists(), "descendant survived export cleanup");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stl_export_drains_large_stderr_but_only_classifies_first_256_bytes() {
        for category_first in [false, true] {
            let directory = tempfile::tempdir().expect("test directory");
            let script = if category_first {
                "printf 'renderer_error=invalid_geometry' >&2; i=0; while [ $i -lt 10000 ]; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; i=$((i+1)); done; exit 1"
            } else {
                "i=0; while [ $i -lt 10000 ]; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; i=$((i+1)); done; printf 'renderer_error=invalid_geometry' >&2; exit 1"
            };
            let config = RenderConfig {
                command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()],
                queue_capacity: 1,
                concurrency: 1,
                timeout: Duration::from_secs(3),
                max_output_bytes: 1024,
            };
            let job = StlJob {
                model_id: "test".to_owned(),
                revision: "test".to_owned(),
                output_id: "primary".to_owned(),
            };
            assert_eq!(
                run_stl_export(
                    &config,
                    &job,
                    (Path::new("/"), "main.py", Path::new("/")),
                    &directory.path().join("model.stl"),
                )
                .await,
                Err(if category_first {
                    StlError::InvalidGeometry
                } else {
                    StlError::Unavailable
                })
            );
        }
    }

    #[tokio::test]
    async fn stl_and_render_share_exclusive_export_capacity() {
        let (renders, stl, model, stl_bytes) = stl_capacity_fixture().await;
        assert!(Arc::ptr_eq(&stl.execution, &renders.execution));
        let render_one = renders
            .execution
            .clone()
            .acquire_owned()
            .await
            .expect("render slot");
        let render_two = renders
            .execution
            .clone()
            .acquire_owned()
            .await
            .expect("render slot");
        assert_eq!(
            tokio::time::timeout(
                Duration::from_millis(500),
                stl.get(
                    model.id,
                    model.desired_source_revision,
                    "primary".to_owned()
                ),
            )
            .await
            .expect("cache hit bypasses execution capacity"),
            Ok(Bytes::from(stl_bytes))
        );
        let mut export_task = tokio::spawn({
            let execution = stl.execution.clone();
            let slots = stl.execution_slots;
            async move {
                execution
                    .acquire_many_owned(slots)
                    .await
                    .expect("export slots")
            }
        });
        tokio::task::yield_now().await;
        drop(render_one);
        assert!(!export_task.is_finished(), "export overlapped a render");
        drop(render_two);
        let export_permit = tokio::time::timeout(Duration::from_secs(1), &mut export_task)
            .await
            .expect("export unblocked")
            .expect("export task");
        drop(export_task);
        let mut pending_render_task = tokio::spawn({
            let execution = renders.execution.clone();
            async move { execution.acquire_owned().await.expect("render slot") }
        });
        tokio::task::yield_now().await;
        assert!(
            !pending_render_task.is_finished(),
            "render overlapped export"
        );
        drop(export_permit);
        let permit = tokio::time::timeout(Duration::from_secs(1), &mut pending_render_task)
            .await
            .expect("render unblocked")
            .expect("render task");
        drop(pending_render_task);
        drop(permit);
        renders.stop_worker();
    }

    async fn stl_capacity_fixture() -> (
        RenderQueue,
        StlCoordinator,
        crate::model::ModelRecord,
        Vec<u8>,
    ) {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"result = 1")
            .await
            .expect("model");
        repository
            .complete_render(
                &model.id,
                &model.desired_source_revision,
                rendered_output(b"glb"),
            )
            .await
            .expect("ready");
        let mut stl_bytes = vec![0; 134];
        stl_bytes[80..84].copy_from_slice(&1_u32.to_le_bytes());
        repository
            .cache_stl(
                &model.id,
                &model.desired_source_revision,
                "primary",
                Bytes::from(stl_bytes.clone()),
            )
            .await
            .expect("cached STL");
        let config = RenderConfig {
            command: vec!["/bin/true".to_owned()],
            queue_capacity: 1,
            concurrency: 2,
            timeout: Duration::from_secs(1),
            max_output_bytes: 1024,
        };
        let renders = RenderQueue::start(repository.clone(), config.clone()).expect("queue");
        let stl = StlCoordinator::new(repository, config, &renders);
        (renders, stl, model, stl_bytes)
    }

    #[tokio::test]
    async fn materializes_root_project_export_and_dependency_manifest() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_project_from_files(
                "part",
                "Part",
                vec![
                    ProjectFile {
                        path: "parts/main.py".to_owned(),
                        content: "from faktory_models.m_part import VALUE\nresult = VALUE\n"
                            .to_owned(),
                    },
                    ProjectFile {
                        path: "parts/helper.py".to_owned(),
                        content: "HELPER = True\n".to_owned(),
                    },
                    ProjectFile {
                        path: "faktory_model/__init__.py".to_owned(),
                        content: "VALUE = 123\n".to_owned(),
                    },
                ],
                "parts/main.py".to_owned(),
                vec![],
                "Project hints",
            )
            .await
            .expect("create project");
        let directory = tempfile::tempdir().expect("temp directory");

        let (project_root, entrypoint, dependency_root) = materialize_render_inputs(
            &repository,
            directory.path(),
            &RenderJob {
                model_id: model.id,
                revision: model.desired_source_revision,
            },
        )
        .await
        .expect("materialize render inputs");

        assert_eq!(entrypoint, "parts/main.py");
        assert_eq!(
            tokio::fs::read_to_string(project_root.join("parts/helper.py"))
                .await
                .expect("project helper"),
            "HELPER = True\n"
        );
        assert!(project_root.join("AGENTS.md").is_file());
        assert_eq!(
            tokio::fs::read_to_string(dependency_root.join("faktory_models/m_part/__init__.py"))
                .await
                .expect("root package"),
            "VALUE = 123\n"
        );
        assert!(dependency_root.join("faktory_models/__init__.py").is_file());
        assert!(dependency_root.join("dependencies.json").is_file());
    }

    #[tokio::test]
    async fn validates_complete_glb_v2_chunk_structure() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("model.glb");
        for valid in [glb_fixture(None), glb_fixture(Some(&[1, 2, 3, 0]))] {
            tokio::fs::write(&path, &valid)
                .await
                .expect("write fixture");
            assert_eq!(
                read_glb(&path, valid.len()).await.expect("exact limit"),
                valid
            );
            assert_eq!(
                read_glb(&path, valid.len() - 1).await,
                Err("rendered artifact has invalid size")
            );
            assert_eq!(read_glb(&path, 100).await.expect("valid GLB"), valid);
        }
        assert_eq!(MAX_GLB_BYTES, 64 * 1024 * 1024);

        let mut zero_json = b"glTF\x02\0\0\0\x14\0\0\0\0\0\0\0JSON".to_vec();
        let mut invalid_json = glb_fixture(None);
        invalid_json[20..48].copy_from_slice(b"null                        ");
        let mut invalid_utf8 = glb_fixture(None);
        invalid_utf8[20] = 0xff;
        let mut illegal_padding = glb_fixture(None);
        *illegal_padding.last_mut().expect("JSON padding") = b'\n';
        let mut truncated = glb_fixture(Some(&[1, 2, 3, 0]));
        truncated.truncate(truncated.len() - 1);
        let truncated_length = u32::try_from(truncated.len()).expect("fixture length");
        truncated[8..12].copy_from_slice(&truncated_length.to_le_bytes());
        for invalid in [
            b"glTF\x02\0\0\0\x0c\0\0\0".to_vec(),
            std::mem::take(&mut zero_json),
            invalid_json,
            invalid_utf8,
            illegal_padding,
            truncated,
            b"not a glb!!!".to_vec(),
        ] {
            tokio::fs::write(&path, invalid)
                .await
                .expect("write fixture");
            assert!(read_glb(&path, 100).await.is_err());
        }
    }

    #[test]
    fn enforces_exact_aggregate_bundle_boundary_with_checked_arithmetic() {
        assert_eq!(
            checked_bundle_total(MAX_BUNDLE_BYTES - 1, 1),
            Some(MAX_BUNDLE_BYTES)
        );
        assert_eq!(checked_bundle_total(MAX_BUNDLE_BYTES, 1), None);
        assert_eq!(checked_bundle_total(u64::MAX, 1), None);
        assert_eq!(MAX_BUNDLE_BYTES, 192 * 1024 * 1024);
    }

    #[tokio::test]
    async fn parses_exact_box_facts_and_rejects_invalid_facts() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("facts.json");
        let valid = br#"{"volume_cubic_millimeters":24,"size_millimeters":{"x":2,"y":3,"z":4}}"#;
        tokio::fs::write(&path, valid).await.expect("write facts");
        assert_eq!(
            read_facts(&path, valid.len()).await.expect("valid facts"),
            GeometryFactsRecord {
                volume_cubic_millimeters: 24.0,
                size_millimeters: crate::model::GeometrySizeRecord {
                    x: 2.0,
                    y: 3.0,
                    z: 4.0,
                },
            }
        );

        for invalid in [
            br#"{"volume_cubic_millimeters":24,"size_millimeters":{"x":2,"y":3}}"#.as_slice(),
            br#"{"volume_cubic_millimeters":-1,"size_millimeters":{"x":2,"y":3,"z":4}}"#,
            br#"{"volume_cubic_millimeters":1e400,"size_millimeters":{"x":2,"y":3,"z":4}}"#,
            br#"{"volume_cubic_millimeters":24,"size_millimeters":{"x":2,"y":3,"z":4},"extra":true}"#,
            b"not json",
        ] {
            tokio::fs::write(&path, invalid).await.expect("write facts");
            assert_eq!(read_facts(&path, 1024).await, Err("rendered facts are invalid"));
        }
        tokio::fs::write(&path, valid).await.expect("write facts");
        assert_eq!(
            read_facts(&path, valid.len() - 1).await,
            Err("rendered facts have invalid size")
        );
    }

    #[tokio::test]
    async fn validates_svg_root_and_rejects_active_content() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("preview.svg");
        for valid in [
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><path/></svg>",
            "<?xml version=\"1.0\"?><svg></svg>",
        ] {
            tokio::fs::write(&path, valid).await.expect("write SVG");
            read_svg(&path, 1024).await.expect("valid SVG");
        }
        for invalid in [
            "not svg",
            "<svg>",
            "<svg><g></svg>",
            "<svg><script>alert(1)</script></svg>",
            "<svg onload=\"alert(1)\"></svg>",
            "<svg><path href=\"java&#x73;cript:alert(1)\"/></svg>",
            "<!DOCTYPE svg [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><svg></svg>",
        ] {
            tokio::fs::write(&path, invalid).await.expect("write SVG");
            assert!(read_svg(&path, 1024).await.is_err());
        }
    }

    #[test]
    fn drawing_requires_passive_geometry_and_fixed_page() {
        for body in [
            "<script/>",
            "<foreignObject/>",
            "<text/>",
            "<image/>",
            "<use/>",
            "<path onload='alert(1)'/>",
            "<path style='fill:red'/>",
            "<path href='#id'/>",
            "<rect fill='url(https://invalid)'/>",
            "<g xmlns='urn:unknown'/>",
            "<path stroke='u&#114;l(#id)'/>",
            "<svg/>",
            "<?xml-stylesheet href='external'?>",
        ] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='900'>{body}</svg>"
            );
            assert!(
                rasterize_page(svg.as_bytes(), Page::Drawing).is_err(),
                "{body}"
            );
            let portrait = svg.replace("height='900'", "height='1600'");
            assert!(
                rasterize_page(portrait.as_bytes(), Page::Instructions(1)).is_err(),
                "{body}"
            );
        }
        assert!(
            rasterize_page(
                b"<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='899'/>",
                Page::Drawing
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn reads_only_declared_drawing_and_instructions_and_rasterizes_pixels() {
        let tmp = tempfile::tempdir().expect("directory");
        let root = tmp.path().join("outputs/primary");
        std::fs::create_dir_all(root.join("projections")).expect("directories");
        let output = rendered_output(b"");
        let mut manifest: OutputManifest = serde_json::from_slice(&output.manifest).unwrap();
        let manifest_path = tmp.path().join("outputs.json");
        std::fs::write(&manifest_path, &output.manifest).unwrap();
        std::fs::write(root.join("model.glb"), glb_fixture(None)).unwrap();
        std::fs::write(
            root.join("facts.json"),
            serde_json::to_vec(&manifest.outputs[0].facts).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("preview.svg"), "<svg/>").unwrap();
        for projection in TechnicalProjection::ALL {
            std::fs::write(
                root.join(format!("projections/{}.svg", projection.as_str())),
                "<svg width='640' height='480'/>",
            )
            .unwrap();
        }
        let drawing_path = root.join("drawing.svg");
        let sheet_path = root.join("instructions.svg");
        std::fs::write(&sheet_path, "ignored").unwrap();
        std::fs::write(&drawing_path, "ignored").unwrap();
        let visual = visual();
        let bundle = read_rendered_bundle(tmp.path(), 1024, &visual)
            .await
            .unwrap();
        assert!(bundle.outputs[0].drawing.is_none());
        assert!(bundle.outputs[0].instructions.is_empty());
        manifest.outputs[0].drawing = true;
        manifest.outputs[0].instructions = true;
        manifest.outputs[0].instruction_pages = Some(2);
        std::fs::write(manifest_path, manifest.canonical_bytes().unwrap()).unwrap();
        assert!(
            read_rendered_bundle(tmp.path(), 1024, &visual)
                .await
                .is_err()
        );
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='900' viewBox='0 0 1200 900'><g transform='translate(1 1)' opacity='1'><rect width='100' height='50' fill='#112233' fill-opacity='1'/><path d='M0 0L10 0' stroke='#fff' stroke-width='1' stroke-opacity='.5' stroke-linecap='round' stroke-linejoin='round' stroke-dasharray='2 3'/></g></svg>";
        std::fs::write(drawing_path, svg).unwrap();
        assert!(rasterize_page(svg, Page::Instructions(1)).is_err());
        let sheet = b"<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='1600'><rect y='1500' width='100' height='50' fill='#446688'/></svg>";
        std::fs::write(&sheet_path, sheet).unwrap();
        assert!(validate_bundle_size(tmp.path(), &manifest).await.is_err());
        let second_path = root.join("instructions-2.svg");
        let second = b"<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='1600'/>";
        std::fs::write(&second_path, second).unwrap();
        let bundle = read_rendered_bundle(tmp.path(), 1024, &visual)
            .await
            .unwrap();
        let (stored, png) = bundle.outputs[0].drawing.as_ref().unwrap();
        assert_eq!(stored.as_ref(), svg);
        let pixmap = resvg::tiny_skia::Pixmap::decode_png(png).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (1200, 900));
        assert_eq!(pixmap.pixel(10, 10).unwrap().red(), 0x11);
        let [(stored, png), (last, _)] = bundle.outputs[0].instructions.as_slice() else {
            panic!("expected two instruction pages");
        };
        assert_eq!(last.as_ref(), second);
        assert_eq!(stored.as_ref(), sheet);
        let pixmap = resvg::tiny_skia::Pixmap::decode_png(png).unwrap();
        assert_eq!((pixmap.width(), pixmap.height()), (1200, 1600));
        assert_eq!(pixmap.pixel(10, 1510).unwrap().red(), 0x44);
        std::fs::File::create(&second_path)
            .unwrap()
            .set_len(MAX_BUNDLE_BYTES)
            .unwrap();
        assert!(validate_bundle_size(tmp.path(), &manifest).await.is_err());
        manifest.outputs[0].instruction_pages = None;
        validate_bundle_size(tmp.path(), &manifest).await.unwrap();
    }

    #[test]
    fn rasterizes_deterministic_bounded_pngs() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="640" height="480"><path d="M10 10L100 100" stroke="#000"/></svg>"##;
        let first = rasterize_projection(svg).expect("rasterize SVG");
        let second = rasterize_projection(svg).expect("rasterize SVG again");

        assert_eq!(first, second);
        assert!(first.len() <= MAX_PROJECTION_IMAGE_BYTES);
        assert_eq!(&first[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(first[16..20].try_into().unwrap()), 640);
        assert_eq!(u32::from_be_bytes(first[20..24].try_into().unwrap()), 480);
        let decoded = resvg::tiny_skia::Pixmap::decode_png(&first).expect("decode PNG");
        let background = decoded.pixel(639, 479).expect("background pixel");
        assert_eq!(
            (
                background.red(),
                background.green(),
                background.blue(),
                background.alpha(),
            ),
            (255, 255, 255, 255)
        );
        assert!(rasterize_projection(b"not svg").is_err());

        let mut wrong_dimensions = first.to_vec();
        wrong_dimensions[16..20].copy_from_slice(&639_u32.to_be_bytes());
        assert!(validate_projection_png(&wrong_dimensions).is_err());
        let oversized = vec![0; MAX_PROJECTION_IMAGE_BYTES + 1];
        assert!(validate_projection_png(&oversized).is_err());
        let pseudo_png = pseudo_projection_png();
        assert!(validate_projection_png(&pseudo_png).is_err());
        let transparent = resvg::tiny_skia::Pixmap::new(PROJECTION_WIDTH, PROJECTION_HEIGHT)
            .expect("transparent pixmap")
            .encode_png()
            .expect("encode transparent PNG");
        assert!(validate_projection_png(&transparent).is_err());
    }

    #[test]
    fn rejects_projection_svgs_without_exact_intrinsic_dimensions() {
        for invalid in [
            br#"<svg xmlns="http://www.w3.org/2000/svg"><path/></svg>"#.as_slice(),
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="639" height="480"><path/></svg>"#,
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="640" height="479"><path/></svg>"#,
        ] {
            assert!(rasterize_projection(invalid).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn renderer_receives_all_projection_paths_and_returns_complete_outputs() {
        let directory = tempfile::tempdir().expect("temp directory");
        let script_path = directory.path().join("renderer.sh");
        tokio::fs::write(
            &script_path,
            b"test \"$#\" -eq 4 || exit 2\nmkdir -p \"$4.tmp/outputs/primary/projections\"\nprintf '{\"format\":\"faktory-outputs-v1\",\"outputs\":[{\"output_id\":\"primary\",\"role\":\"assembly\",\"primary\":true,\"facts\":{\"volume_cubic_millimeters\":24.0,\"size_millimeters\":{\"x\":2.0,\"y\":3.0,\"z\":4.0}}}]}\\n' > \"$4.tmp/outputs.json\"\nprintf 'glTF\\002\\000\\000\\000\\060\\000\\000\\000\\034\\000\\000\\000JSON{\"asset\":{\"version\":\"2.0\"}} ' > \"$4.tmp/outputs/primary/model.glb\"\nprintf '<svg></svg>' > \"$4.tmp/outputs/primary/preview.svg\"\nprintf '{\"volume_cubic_millimeters\":24,\"size_millimeters\":{\"x\":2,\"y\":3,\"z\":4}}' > \"$4.tmp/outputs/primary/facts.json\"\nfor name in isometric front back left right top bottom; do printf '<svg width=\"640\" height=\"480\"></svg>' > \"$4.tmp/outputs/primary/projections/$name.svg\"; done\nmv \"$4.tmp\" \"$4\"\n",
        )
        .await
        .expect("write renderer");
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        let output = render(
            &repository,
            &RenderConfig {
                command: vec![
                    "/bin/sh".to_owned(),
                    script_path.to_string_lossy().into_owned(),
                ],
                queue_capacity: 1,
                concurrency: 1,
                timeout: Duration::from_secs(1),
                max_output_bytes: 1024,
            },
            &visual(),
            &RenderJob {
                model_id: model.id,
                revision: model.desired_source_revision,
            },
            &Failures::default(),
        )
        .await
        .expect("render outputs");
        assert_eq!(output.outputs[0].glb, glb_fixture(None));
        for projection in TechnicalProjection::ALL {
            validate_projection_png(output.outputs[0].projections.get(projection))
                .expect("valid PNG");
        }
        assert_eq!(
            output.outputs[0].preview,
            Bytes::from_static(b"<svg></svg>")
        );
        assert!(
            (output.outputs[0].summary.facts.volume_cubic_millimeters - 24.0).abs() < f64::EPSILON
        );
    }

    #[tokio::test]
    async fn python_worker_bundle_is_consumed_by_rust_reader() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("workspace root");
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model(
                "python-worker",
                "Python worker",
                b"import cadquery as cq\nresult = cq.Workplane(\"XY\").box(2, 3, 4)\n",
            )
            .await
            .expect("create model");
        let output = render(
            &repository,
            &RenderConfig {
                command: vec![
                    "uv".to_owned(),
                    "run".to_owned(),
                    "--directory".to_owned(),
                    workspace.to_string_lossy().into_owned(),
                    "python".to_owned(),
                    "-m".to_owned(),
                    "renderer".to_owned(),
                ],
                queue_capacity: 1,
                concurrency: 1,
                timeout: Duration::from_secs(30),
                max_output_bytes: 64 * 1024 * 1024,
            },
            &visual(),
            &RenderJob {
                model_id: model.id,
                revision: model.desired_source_revision,
            },
            &Failures::default(),
        )
        .await
        .expect("consume Python worker bundle");

        assert_eq!(output.outputs.len(), 1);
        assert_eq!(output.outputs[0].summary.output_id, "primary");
        assert_eq!(
            output.outputs[0].summary.role,
            crate::model::OutputRoleRecord::Part
        );
        for projection in TechnicalProjection::ALL {
            validate_projection_png(output.outputs[0].projections.get(projection))
                .expect("valid projection PNG");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn visual_failure_fails_desired_render_and_preserves_last_good_revision() {
        let directory = tempfile::tempdir().expect("temp directory");
        let script_path = directory.path().join("renderer.sh");
        tokio::fs::write(
            &script_path,
            b"mkdir -p \"$4.tmp/outputs/primary/projections\"\nprintf '{\"format\":\"faktory-outputs-v1\",\"outputs\":[{\"output_id\":\"primary\",\"role\":\"assembly\",\"primary\":true,\"facts\":{\"volume_cubic_millimeters\":24.0,\"size_millimeters\":{\"x\":2.0,\"y\":3.0,\"z\":4.0}}}]}\\n' > \"$4.tmp/outputs.json\"\nprintf 'glTF\\002\\000\\000\\000\\060\\000\\000\\000\\034\\000\\000\\000JSON{\"asset\":{\"version\":\"2.0\"}} ' > \"$4.tmp/outputs/primary/model.glb\"\nprintf '<svg></svg>' > \"$4.tmp/outputs/primary/preview.svg\"\nprintf '{\"volume_cubic_millimeters\":24,\"size_millimeters\":{\"x\":2,\"y\":3,\"z\":4}}' > \"$4.tmp/outputs/primary/facts.json\"\nfor name in isometric front back left right top bottom; do printf '<svg width=\"640\" height=\"480\"></svg>' > \"$4.tmp/outputs/primary/projections/$name.svg\"; done\nmv \"$4.tmp\" \"$4\"\n",
        )
        .await
        .expect("write renderer");
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("create model");
        repository
            .complete_render(
                &first.id,
                &first.desired_source_revision,
                rendered_output(b"old"),
            )
            .await
            .expect("complete old render");
        let edited = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[crate::model::SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("edit model")
            .record;
        let config = RenderConfig {
            command: vec![
                "/bin/sh".to_owned(),
                script_path.to_string_lossy().into_owned(),
            ],
            queue_capacity: 1,
            concurrency: 1,
            timeout: Duration::from_secs(1),
            max_output_bytes: 1024,
        };
        let unavailable =
            VisualCoordinator::new(Arc::new(UnavailableVisualRenderer), Duration::from_secs(1));
        run_job(
            &repository,
            &config,
            &unavailable,
            &RenderJob {
                model_id: edited.id.clone(),
                revision: edited.desired_source_revision,
            },
            &Arc::new(Semaphore::new(1)),
            &Failures::default(),
        )
        .await;

        let failed = repository.get_model("part").await.expect("model").record;
        assert_eq!(failed.render_state, crate::model::StoredRenderState::Failed);
        assert_eq!(
            failed.current_successful_source_revision,
            first.desired_source_revision
        );
        assert_eq!(
            repository
                .geometry("part", &first.desired_source_revision)
                .await
                .expect("last-good geometry"),
            Bytes::from_static(b"old")
        );
    }

    #[tokio::test]
    async fn render_claim_exhaustion_degrades_readiness_and_logs_only_error_kind() {
        let store = Arc::new(TransientPutFailures::default());
        let repository = Repository::new(store.clone());
        let readiness_repository = repository.clone();
        let model = repository
            .create_model(PRIVATE_SENTINEL, "Part", b"source")
            .await
            .expect("accept source");
        let job = RenderJob {
            model_id: model.id,
            revision: model.desired_source_revision,
        };
        store.attempts.store(0, Ordering::SeqCst);
        store.remaining.store(5, Ordering::SeqCst);
        let output = RecordingWriter::default();

        let claimed = claim_render(&repository, &job)
            .with_subscriber(warning_subscriber(&output))
            .await;

        assert!(!claimed);
        assert_eq!(store.attempts.load(Ordering::SeqCst), 5);
        assert_eq!(
            readiness_repository.ready().await,
            Err(RepositoryError::Unavailable)
        );
        assert_eq!(
            repository
                .get_model(&job.model_id)
                .await
                .expect("stranded model")
                .record
                .render_state,
            crate::model::StoredRenderState::Pending
        );
        assert_repository_warning(
            &output,
            "render claim remains recoverable only by startup reconciliation",
        );
    }

    #[tokio::test]
    async fn terminal_state_write_retries_transient_failures() {
        let store = Arc::new(TransientPutFailures::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        let job = RenderJob {
            model_id: model.id.clone(),
            revision: model.desired_source_revision,
        };
        assert!(
            repository
                .set_rendering(&job.model_id, &job.revision)
                .await
                .expect("claim render")
        );
        store.remaining.store(2, Ordering::SeqCst);

        persist_terminal(&repository, &job, &Err("safe failure")).await;

        let model = repository
            .get_model(&model.id)
            .await
            .expect("model after retries")
            .record;
        assert_eq!(model.render_state, crate::model::StoredRenderState::Failed);
        assert_eq!(model.render_error, "safe failure");
        repository
            .ready()
            .await
            .expect("repository remains healthy");
    }

    #[tokio::test]
    async fn immutable_output_conflict_fails_desired_revision_and_preserves_last_good() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("accept first source");
        let first_output = rendered_output(b"first-glb");
        repository
            .complete_render(
                &first.id,
                &first.desired_source_revision,
                first_output.clone(),
            )
            .await
            .expect("complete first render");
        let replacement = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[crate::model::SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("accept replacement")
            .record;
        assert!(
            repository
                .set_rendering(&replacement.id, &replacement.desired_source_revision)
                .await
                .expect("claim render")
        );
        store
            .put(
                &crate::model::output_geometry_key(
                    &replacement.id,
                    &replacement.desired_source_revision,
                    "primary",
                ),
                Bytes::from_static(b"conflicting-glb"),
                PutCondition::Absent,
            )
            .await
            .expect("store conflicting GLB");
        let replacement_output = rendered_output(b"replacement-glb");

        persist_terminal(
            &repository,
            &RenderJob {
                model_id: replacement.id.clone(),
                revision: replacement.desired_source_revision.clone(),
            },
            &Ok(replacement_output),
        )
        .await;

        let failed = repository
            .get_model(&replacement.id)
            .await
            .expect("failed replacement")
            .record;
        assert_eq!(failed.render_state, crate::model::StoredRenderState::Failed);
        assert_eq!(
            failed.render_error,
            "rendered artifacts conflict with immutable storage"
        );
        assert_eq!(
            failed.current_successful_source_revision,
            first.desired_source_revision
        );
        assert_eq!(
            failed.current_successful_facts,
            Some(first_output.outputs[0].summary.facts)
        );
    }

    #[tokio::test]
    async fn stale_terminal_completion_does_not_fail_newer_revision() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("accept first source");
        assert!(
            repository
                .set_rendering(&first.id, &first.desired_source_revision)
                .await
                .expect("claim first render")
        );
        let replacement = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[crate::model::SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("accept replacement")
            .record;
        let stale_output = rendered_output(b"stale-glb");

        persist_terminal(
            &repository,
            &RenderJob {
                model_id: first.id.clone(),
                revision: first.desired_source_revision,
            },
            &Ok(stale_output),
        )
        .await;

        let current = repository
            .get_model(&replacement.id)
            .await
            .expect("newer model")
            .record;
        assert_eq!(
            current.desired_source_revision,
            replacement.desired_source_revision
        );
        assert_eq!(
            current.render_state,
            crate::model::StoredRenderState::Pending
        );
        assert!(current.render_error.is_empty());
    }

    #[tokio::test]
    async fn terminal_state_write_exhaustion_degrades_readiness_and_logs_only_error_kind() {
        let store = Arc::new(TransientPutFailures::default());
        let repository = Repository::new(store.clone());
        let readiness_repository = repository.clone();
        let model = repository
            .create_model(PRIVATE_SENTINEL, "Part", b"source")
            .await
            .expect("accept source");
        let job = RenderJob {
            model_id: model.id,
            revision: model.desired_source_revision,
        };
        assert!(
            repository
                .set_rendering(&job.model_id, &job.revision)
                .await
                .expect("claim render")
        );
        store.attempts.store(0, Ordering::SeqCst);
        store.remaining.store(5, Ordering::SeqCst);
        let output = RecordingWriter::default();

        persist_terminal(&repository, &job, &Err("safe failure"))
            .with_subscriber(warning_subscriber(&output))
            .await;

        assert_eq!(store.attempts.load(Ordering::SeqCst), 5);
        assert_eq!(
            readiness_repository.ready().await,
            Err(RepositoryError::Unavailable)
        );
        assert_eq!(
            repository
                .get_model(&job.model_id)
                .await
                .expect("stranded model")
                .record
                .render_state,
            crate::model::StoredRenderState::Rendering
        );
        assert_repository_warning(
            &output,
            "render terminal state remains recoverable only by startup reconciliation",
        );
    }

    #[tokio::test]
    async fn cancelled_and_dropped_reservations_free_capacity_without_admission() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let queue = RenderQueue::start(
            repository.clone(),
            RenderConfig {
                command: vec!["unused".to_owned()],
                queue_capacity: 1,
                concurrency: 1,
                timeout: Duration::from_secs(1),
                max_output_bytes: 12,
            },
        )
        .expect("render queue");
        let reservation = queue.reserve().await.expect("first reservation");
        for _ in 0..20 {
            assert!(
                tokio::time::timeout(Duration::from_millis(1), queue.reserve())
                    .await
                    .is_err()
            );
        }
        assert_eq!(queue.admitted_len(), 0);
        assert!(repository.list_models().await.expect("models").is_empty());

        drop(reservation);
        let recovered = tokio::time::timeout(Duration::from_secs(1), queue.reserve())
            .await
            .expect("reservation wait")
            .expect("capacity recovered");
        drop(recovered);
        assert_eq!(queue.admitted_len(), 0);
    }

    #[tokio::test]
    async fn closed_admission_is_unavailable_and_degrades_readiness() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let queue = RenderQueue::start(
            repository.clone(),
            RenderConfig {
                command: vec!["unused".to_owned()],
                queue_capacity: 1,
                concurrency: 1,
                timeout: Duration::from_secs(1),
                max_output_bytes: 12,
            },
        )
        .expect("render queue");
        queue.stop_worker();
        queue.sender.closed().await;

        assert!(matches!(
            queue.reserve().await,
            Err(RepositoryError::Unavailable)
        ));
        assert_eq!(repository.ready().await, Err(RepositoryError::Unavailable));
        assert!(repository.list_models().await.expect("models").is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_queue_accepts_distinct_jobs_and_suppresses_duplicate_renders() {
        let directory = tempfile::tempdir().expect("temp directory");
        let invocations = directory.path().join("invocations");
        let script = format!(
            "sleep 0.05; printf x >> '{}'; exit 1",
            invocations.display()
        );
        let config = RenderConfig {
            command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
            queue_capacity: 1,
            concurrency: 1,
            timeout: Duration::from_secs(2),
            max_output_bytes: 1024,
        };
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let queue = RenderQueue::start(repository.clone(), config).expect("render queue");
        let mut models = Vec::new();
        for (id, name) in [("one", "One"), ("two", "Two"), ("three", "Three")] {
            models.push(
                repository
                    .create_model(id, name, b"source")
                    .await
                    .expect("accept source"),
            );
        }
        queue.reserve().await.expect("first admission").submit(
            models[0].id.clone(),
            models[0].desired_source_revision.clone(),
        );
        for _ in 0..20 {
            queue.reserve().await.expect("duplicate admission").submit(
                models[0].id.clone(),
                models[0].desired_source_revision.clone(),
            );
            assert!(queue.admitted_len() <= 2);
        }
        for model in &models[1..] {
            queue
                .reserve()
                .await
                .expect("distinct admission")
                .submit(model.id.clone(), model.desired_source_revision.clone());
            assert!(queue.admitted_len() <= 2);
        }

        for _ in 0..100 {
            let all_failed = repository
                .list_models()
                .await
                .expect("list models")
                .iter()
                .all(|model| model.render_state == crate::model::StoredRenderState::Failed);
            if all_failed {
                let invocations = tokio::fs::read(&invocations).await.expect("invocations");
                assert_eq!(invocations, b"xxx");
                assert_eq!(queue.admitted_len(), 0);
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("accepted render jobs did not drain");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconciliation_installs_one_bounded_feeder_without_waiting_for_backlog() {
        let directory = tempfile::tempdir().expect("temp directory");
        let invocations = directory.path().join("reconciled");
        let script = format!(
            "sleep 0.05; printf x >> '{}'; exit 1",
            invocations.display()
        );
        let config = RenderConfig {
            command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
            queue_capacity: 1,
            concurrency: 1,
            timeout: Duration::from_secs(2),
            max_output_bytes: 1024,
        };
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        for index in 0..6 {
            repository
                .create_model(
                    &format!("part-{index}"),
                    &format!("Part {index}"),
                    b"source",
                )
                .await
                .expect("accept source");
        }
        let queue = RenderQueue::start(repository.clone(), config).expect("render queue");

        let count = tokio::time::timeout(Duration::from_millis(100), queue.reconcile(&repository))
            .await
            .expect("reconciliation should not wait for rendering")
            .expect("reconciliation scan");
        assert_eq!(count, 6);

        for _ in 0..200 {
            assert!(queue.admitted_len() <= 2);
            let all_failed = repository
                .list_models()
                .await
                .expect("list models")
                .iter()
                .all(|model| model.render_state == crate::model::StoredRenderState::Failed);
            if all_failed {
                assert_eq!(
                    tokio::fs::read(&invocations)
                        .await
                        .expect("reconciled invocations"),
                    b"xxxxxx"
                );
                assert_eq!(queue.admitted_len(), 0);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("reconciliation backlog did not drain");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn startup_redraws_old_sheets_and_a_failure_keeps_them() {
        const SHEET: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='1600'><rect width='9' height='9' fill='#112233'/></svg>";
        let directory = tempfile::tempdir().expect("temp directory");
        let bundle = directory.path().join("bundle");
        let root = bundle.join("outputs/primary");
        std::fs::create_dir_all(root.join("projections")).unwrap();
        let mut manifest: OutputManifest =
            serde_json::from_slice(&rendered_output(b"").manifest).unwrap();
        manifest.outputs[0].instructions = true;
        std::fs::write(
            bundle.join("outputs.json"),
            manifest.canonical_bytes().unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("model.glb"), glb_fixture(None)).unwrap();
        std::fs::write(
            root.join("facts.json"),
            serde_json::to_vec(&manifest.outputs[0].facts).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("preview.svg"), "<svg/>").unwrap();
        for projection in TechnicalProjection::ALL {
            std::fs::write(
                root.join(format!("projections/{}.svg", projection.as_str())),
                "<svg width='640' height='480'/>",
            )
            .unwrap();
        }
        std::fs::write(root.join("instructions.svg"), SHEET).unwrap();

        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .unwrap();
        let revision = &model.desired_source_revision;
        let output = read_rendered_bundle(&bundle, 4096, &visual())
            .await
            .unwrap();
        repository
            .complete_render("part", revision, output)
            .await
            .unwrap();
        let marker = format!(
            "models/part/revisions/{revision}/sheets/{}/complete.json",
            crate::model::SHEET_STYLE
        );
        let stored = store.get(&marker).await.unwrap();
        store.delete(&marker, &stored.etag).await.unwrap();
        let changed = SHEET.replace("#112233", "#445566");
        std::fs::write(root.join("instructions.svg"), &changed).unwrap();

        for (script, expected) in [
            ("exit 1".to_owned(), SHEET),
            (
                format!("cp -r '{}' \"$3\"", bundle.display()),
                changed.as_str(),
            ),
        ] {
            let config = RenderConfig {
                command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
                queue_capacity: 1,
                concurrency: 1,
                timeout: Duration::from_secs(2),
                max_output_bytes: 4096,
            };
            let queue = RenderQueue::start(repository.clone(), config).unwrap();
            queue.redraw_outdated_sheets(&repository).await;
            assert_eq!(
                repository
                    .instructions_output("part", revision, "primary", 1, false)
                    .await
                    .unwrap(),
                expected.as_bytes()
            );
            assert_eq!(
                repository
                    .get_model("part")
                    .await
                    .unwrap()
                    .record
                    .render_state,
                crate::model::StoredRenderState::Ready
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_terminates_renderer_descendants() {
        let directory = tempfile::tempdir().expect("temp directory");
        let pid_path = directory.path().join("descendant.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_path.display());
        let config = RenderConfig {
            command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
            queue_capacity: 1,
            concurrency: 1,
            timeout: Duration::from_millis(500),
            max_output_bytes: 1024,
        };
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        let job = RenderJob {
            model_id: model.id,
            revision: model.desired_source_revision,
        };

        assert_eq!(
            render(&repository, &config, &visual(), &job, &Failures::default()).await,
            Err("render timed out")
        );
        let pid = tokio::fs::read_to_string(&pid_path)
            .await
            .expect("descendant pid")
            .trim()
            .parse::<i32>()
            .expect("numeric pid");
        let pid = rustix::process::Pid::from_raw(pid).expect("positive pid");
        for _ in 0..20 {
            if rustix::process::test_kill_process(pid).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("renderer descendant survived timeout");
    }
}
