//! Unsaved project changes, built and looked at on the server.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt::Write as _,
    time::Duration,
};

use bytes::Bytes;
use tokio::sync::Mutex;

use super::{uniform::model_uri, *};
use crate::{
    changes::now,
    model::{
        StoredRenderState,
        project::{ProjectBundle, normalize_text, normalize_user_path},
        validate_model_id,
    },
    render::{InspectError, Inspection, Look, failure_summary},
};

const MAX_WORK: usize = 16;
const MAX_STEPS: usize = 24;
const MAX_KEPT_BYTES: usize = 96 * 1024 * 1024;
const MAX_LOOKS: usize = 8;
const MAX_MEASURES: usize = 32;
const MAX_REQUEST_BYTES: usize = 48 * 1024;
const MAX_NOTE_CHARS: usize = 200;
const MAX_WAIT_SECONDS: u64 = 280;

type Answer = Result<McpToolResult, McpToolResult>;

#[derive(Clone, Debug, Default)]
pub(super) struct Workshop(Arc<Mutex<BTreeMap<String, Work>>>);

#[derive(Debug, Default)]
struct Work {
    name: String,
    draft: Option<Draft>,
    steps: VecDeque<Step>,
    count: u64,
    touched: String,
}

#[derive(Clone, Debug)]
struct Draft {
    base: Option<String>,
    name: Option<String>,
    project: ProjectBundle,
}

#[derive(Debug)]
struct Step {
    number: u64,
    note: String,
    at: String,
    state: &'static str,
    revision: String,
    changed: Vec<String>,
    report: Value,
    looks: Vec<Look>,
    models: Vec<(String, Bytes)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEdit {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    from: String,
    to: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(super) struct ChangeInput {
    model_id: String,
    note: String,
    name: Option<String>,
    files: Vec<ProjectFile>,
    edits: Vec<FileEdit>,
    rename: Vec<Rename>,
    delete: Vec<String>,
    entrypoint: Option<String>,
    requirements: Option<Vec<DirectRequirement>>,
    hints: Option<String>,
    looks: Option<Vec<Value>>,
    measures: Vec<Value>,
    save: bool,
    restart: bool,
    wait_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SaveInput {
    model_id: String,
    name: Option<String>,
    expected_revision: Option<String>,
    wait_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LookInput {
    model_id: String,
    revision: Option<String>,
    #[serde(default)]
    saved: bool,
    #[serde(default)]
    looks: Vec<Value>,
    #[serde(default)]
    measures: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitInput {
    model_id: String,
    wait_seconds: Option<u64>,
}

fn problem(code: &str, message: impl Into<String>) -> McpToolResult {
    let message = message.into();
    McpToolResult::new(json!({
        "content":[{"type":"text","text":message}],
        "structuredContent":{"error":{"code":code,"message":message}},
        "isError":true
    }))
}

fn stored(error: RepositoryError, message: &str) -> McpToolResult {
    match error {
        RepositoryError::Invalid => problem("invalid_argument", message),
        error => tool_error(error),
    }
}

fn wait(seconds: Option<u64>) -> Duration {
    Duration::from_secs(seconds.unwrap_or(150).min(MAX_WAIT_SECONDS))
}

fn check_requests(looks: &[Value], measures: &[Value]) -> Result<(), McpToolResult> {
    if looks.len() > MAX_LOOKS || measures.len() > MAX_MEASURES {
        return Err(problem(
            "invalid_argument",
            format!("Ask for at most {MAX_LOOKS} looks and {MAX_MEASURES} measurements at once."),
        ));
    }
    if json!([looks, measures]).to_string().len() > MAX_REQUEST_BYTES {
        return Err(problem(
            "invalid_argument",
            "The looks and measurements are too long.",
        ));
    }
    Ok(())
}

fn user_path(path: &str) -> Result<String, McpToolResult> {
    normalize_user_path(path).map_err(|_| {
        problem(
            "invalid_path",
            format!("{path:?} is not a usable project path. Use a relative path such as parts/lid.py; AGENTS.md is written by Faktory, use hints instead."),
        )
    })
}

/// Turn a change into ordered project operations, explaining the first problem.
#[allow(clippy::too_many_lines)]
fn operations(
    project: &ProjectBundle,
    input: &ChangeInput,
) -> Result<(Vec<ProjectOperation>, Vec<String>), McpToolResult> {
    let mut texts: BTreeMap<String, String> = project
        .caller_files()
        .into_iter()
        .map(|file| (file.path, file.content))
        .collect();
    let mut operations = Vec::new();
    let mut changed = Vec::new();
    for rename in &input.rename {
        let (from, to) = (user_path(&rename.from)?, user_path(&rename.to)?);
        let Some(text) = texts.remove(&from) else {
            return Err(missing_file(&from, &texts));
        };
        if texts.contains_key(&to) {
            return Err(problem("path_exists", format!("{to} already exists.")));
        }
        texts.insert(to.clone(), text);
        changed.push(to.clone());
        operations.push(ProjectOperation::FileRename { from, to });
    }
    let before = texts.clone();
    for file in &input.files {
        texts.insert(user_path(&file.path)?, normalize_text(&file.content));
    }
    for (index, edit) in input.edits.iter().enumerate() {
        let path = user_path(&edit.path)?;
        let old = normalize_text(&edit.old_text);
        let Some(text) = texts.get_mut(&path) else {
            return Err(missing_file(&path, &texts));
        };
        let found = if old.is_empty() {
            0
        } else {
            text.matches(&old).count()
        };
        if found == 0 || (found > 1 && !edit.all) {
            let reason = if found == 0 {
                "does not contain old_text exactly as given".to_owned()
            } else {
                format!("contains old_text {found} times; add surrounding lines, or set all")
            };
            return Err(problem(
                "edit_not_applied",
                format!(
                    "Edit {} was not applied: {path} {reason}. Nothing was changed.",
                    index + 1
                ),
            ));
        }
        *text = text.replace(&old, &normalize_text(&edit.new_text));
    }
    for (path, content) in &texts {
        let operation = match before.get(path) {
            Some(old) if old == content => continue,
            Some(_) => ProjectOperation::FileTextSet {
                path: path.clone(),
                content: content.clone(),
            },
            None => ProjectOperation::FileAdd {
                path: path.clone(),
                content: content.clone(),
            },
        };
        operations.push(operation);
        if !changed.contains(path) {
            changed.push(path.clone());
        }
    }
    if let Some(path) = &input.entrypoint {
        let path = user_path(path)?;
        if !texts.contains_key(&path) {
            return Err(missing_file(&path, &texts));
        }
        if path != project.entrypoint {
            operations.push(ProjectOperation::EntrypointSet { path });
        }
    }
    for path in &input.delete {
        let path = user_path(path)?;
        if texts.remove(&path).is_none() {
            return Err(missing_file(&path, &texts));
        }
        operations.push(ProjectOperation::FileDelete { path: path.clone() });
        changed.push(path);
    }
    if let Some(requirements) = &input.requirements {
        let mut sorted = requirements.clone();
        sorted.sort_by(|left, right| left.model_id.cmp(&right.model_id));
        if sorted != project.requirements {
            operations.push(ProjectOperation::DependenciesSet {
                requirements: sorted,
            });
        }
    }
    if let Some(hints) = &input.hints
        && project
            .hints()
            .is_ok_and(|old| old.trim() != normalize_text(hints).trim())
    {
        operations.push(ProjectOperation::HintsTextSet {
            content: hints.clone(),
        });
        changed.push("hints".to_owned());
    }
    Ok((operations, changed))
}

fn missing_file(path: &str, texts: &BTreeMap<String, String>) -> McpToolResult {
    let known = texts
        .keys()
        .take(40)
        .map(String::as_str)
        .collect::<Vec<_>>();
    problem(
        "no_such_file",
        format!(
            "The project has no file {path}. Files: {}. Nothing was changed.",
            known.join(", ")
        ),
    )
}

const INVALID_CHANGE: &str = "The project would not be valid, so nothing was changed. The entrypoint must be an existing, nonempty .py file that is not deleted, requirement ranges must look like >=1.2.0,<2.0.0, and hints cannot use # headings.";

fn size_line(output: &Value) -> String {
    let facts = &output["facts"];
    let size = ["x", "y", "z"]
        .map(|axis| {
            format!(
                "{:.2}",
                facts["size_millimeters"][axis].as_f64().unwrap_or_default()
            )
        })
        .join(" x ");
    let mut line = format!(
        "- {}: {size} mm, {:.0} mm3",
        output["output_id"].as_str().unwrap_or_default(),
        facts["volume_cubic_millimeters"]
            .as_f64()
            .unwrap_or_default()
    );
    if output["valid"] == false {
        line.push_str(", INVALID geometry: a boolean or fillet left a broken solid");
    }
    if let Some(parts) = output["parts"].as_array().filter(|parts| !parts.is_empty()) {
        let names = parts.iter().filter_map(Value::as_str).collect::<Vec<_>>();
        let _ = write!(line, "; parts {}", names.join(", "));
    }
    line
}

fn report(inspection: &Inspection) -> Value {
    json!({
        "outputs":inspection.outputs,
        "sheets":inspection.sheets,
        "measures":inspection.measures,
        "printed":inspection.printed,
    })
}

fn describe(report: &Value) -> String {
    let mut text = String::new();
    if let Some(error) = report.get("error") {
        text.push_str(&failure_summary(error));
        for line in error["excerpt"].as_array().into_iter().flatten() {
            let marker = if line["line"] == error["line"] {
                '>'
            } else {
                ' '
            };
            let _ = write!(
                text,
                "\n{marker} {:>4}  {}",
                line["line"].as_u64().unwrap_or_default(),
                line["text"].as_str().unwrap_or_default()
            );
        }
        let trace = error["trace"].as_array().into_iter().flatten();
        for frame in trace {
            let _ = write!(
                text,
                "\nfrom {}:{} {}",
                frame["file"].as_str().unwrap_or_default(),
                frame["line"].as_u64().unwrap_or_default(),
                frame["text"].as_str().unwrap_or_default()
            );
        }
        if let Some(printed) = error["printed"].as_str().filter(|text| !text.is_empty()) {
            let _ = write!(text, "\nPrinted:\n{}", printed.trim_end());
        }
        return text;
    }
    let outputs = report["outputs"].as_array().into_iter().flatten();
    text.push_str(&outputs.map(size_line).collect::<Vec<_>>().join("\n"));
    for (index, measure) in report["measures"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let _ = write!(text, "\nMeasurement {}: {measure}", index + 1);
    }
    if let Some(printed) = report["printed"].as_str().filter(|text| !text.is_empty()) {
        let _ = write!(text, "\nPrinted:\n{}", printed.trim_end());
    }
    text
}

fn answer(text: String, structured: Value, looks: &[Look], failed: bool) -> McpToolResult {
    let mut content = vec![json!({"type":"text","text":text})];
    for (index, look) in looks.iter().enumerate() {
        if let Some(image) = &look.image {
            content
                .push(json!({"type":"image","data":BASE64.encode(image),"mimeType":"image/png"}));
        } else {
            let reason = look.report["error"].as_str().unwrap_or("not drawn");
            content.push(json!({"type":"text","text":format!("Look {}: {reason}", index + 1)}));
        }
    }
    let mut structured = structured;
    structured["looks"] = looks.iter().map(|look| look.report.clone()).collect();
    McpToolResult::new(json!({"content":content,"structuredContent":structured,"isError":failed}))
}

fn inspect_failure(error: InspectError) -> Result<Value, McpToolResult> {
    match error {
        InspectError::Rejected(details) => Ok(details),
        InspectError::Busy => Err(problem(
            "busy",
            "Too many builds are waiting. Try again shortly.",
        )),
        InspectError::Unavailable(message) => Err(problem("unavailable", message)),
    }
}

impl Work {
    fn step(&self, number: u64) -> Option<&Step> {
        self.steps.iter().find(|step| step.number == number)
    }

    fn state(&self) -> &'static str {
        self.steps.back().map_or("open", |step| step.state)
    }
}

/// Forget the oldest results once they use too much memory, newest steps last.
fn trim(all: &mut BTreeMap<String, Work>) {
    while all.len() > MAX_WORK {
        let oldest = all
            .iter()
            .min_by_key(|(_, work)| (work.draft.is_some(), work.touched.clone()))
            .map(|(id, _)| id.clone());
        let Some(oldest) = oldest else { return };
        all.remove(&oldest);
    }
    let size = |step: &Step| {
        step.models.iter().map(|(_, glb)| glb.len()).sum::<usize>()
            + step
                .looks
                .iter()
                .filter_map(|look| look.image.as_ref().map(Bytes::len))
                .sum::<usize>()
    };
    let mut kept = 0;
    let mut steps: Vec<&mut Step> = all
        .values_mut()
        .flat_map(|work| {
            while work.steps.len() > MAX_STEPS {
                work.steps.pop_front();
            }
            work.steps.iter_mut()
        })
        .collect();
    steps.sort_by(|left, right| right.at.cmp(&left.at));
    for step in steps {
        kept += size(step);
        if kept > MAX_KEPT_BYTES {
            step.models.clear();
            for look in &mut step.looks {
                look.image = None;
            }
        }
    }
}

struct Started {
    number: u64,
    project: ProjectBundle,
    looks: Vec<Value>,
    measures: Vec<Value>,
    save: bool,
}

impl FaktoryMcp {
    fn work_changed(&self, model_id: &str, state: &str, step: u64, note: &str) {
        self.repository.changes().push(
            model_id,
            json!({"kind":"work","state":state,"step":step,"note":note}),
        );
    }

    /// Change a draft and build it. The build finishes even if the caller goes away.
    pub(super) async fn change_draft(&self, input: ChangeInput) -> McpToolResult {
        let server = self.clone();
        let patience = wait(input.wait_seconds);
        let model_id = input.model_id.clone();
        let started = match self.start_change(input).await {
            Ok(started) => started,
            Err(error) => return error,
        };
        let number = started.number;
        let build = {
            let model_id = model_id.clone();
            tokio::spawn(async move { server.build_change(&model_id, started).await })
        };
        match tokio::time::timeout(patience, build).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => problem("unavailable", "The build stopped unexpectedly."),
            Err(_) => answer(
                format!(
                    "Step {number} is still building. Read {}/work for its result.",
                    model_uri(&model_id)
                ),
                json!({"model_id":model_id,"step":number,"state":"building"}),
                &[],
                false,
            ),
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn start_change(&self, input: ChangeInput) -> Result<Started, McpToolResult> {
        validate_model_id(&input.model_id).map_err(|_| {
            problem(
                "invalid_argument",
                "model_id must be kebab-case, at most 64 characters.",
            )
        })?;
        let looks = input
            .looks
            .clone()
            .unwrap_or_else(|| vec![json!({"angle":"iso"})]);
        check_requests(&looks, &input.measures)?;
        let mut all = self.workshop.0.lock().await;
        let open = all
            .get(&input.model_id)
            .and_then(|work| work.draft.clone())
            .filter(|_| !input.restart);
        let (mut draft, mut changed) = if let Some(draft) = open {
            self.edit_draft(draft, &input).await?
        } else {
            match self.repository.get_model(&input.model_id).await {
                Ok(model) => {
                    let base = model.record.desired_source_revision;
                    let project = self
                        .repository
                        .get_project(&input.model_id, &base)
                        .await
                        .map_err(tool_error)?;
                    let draft = Draft {
                        base: Some(base),
                        name: None,
                        project,
                    };
                    self.edit_draft(draft, &input).await?
                }
                Err(RepositoryError::NotFound) => self.new_draft(&input).await?,
                Err(error) => return Err(tool_error(error)),
            }
        };
        changed.dedup();
        if input.name.is_some() {
            draft.name.clone_from(&input.name);
        }
        let name = match &draft.name {
            Some(name) => name.clone(),
            None => self
                .repository
                .get_model(&input.model_id)
                .await
                .map_or_else(|_| input.model_id.clone(), |model| model.record.name),
        };
        let revision = draft.project.digest().map_err(tool_error)?;
        let project = draft.project.clone();
        let work = all.entry(input.model_id.clone()).or_default();
        work.name = name;
        work.draft = Some(draft);
        work.count += 1;
        work.touched = now();
        let number = work.count;
        let note = if input.note.trim().is_empty() {
            if changed.is_empty() {
                "Built again".to_owned()
            } else {
                format!("Changed {}", changed.join(", "))
            }
        } else {
            input.note.trim().to_owned()
        }
        .chars()
        .take(MAX_NOTE_CHARS)
        .collect::<String>();
        work.steps.push_back(Step {
            number,
            note: note.clone(),
            at: now(),
            state: "building",
            revision,
            changed,
            report: json!({}),
            looks: Vec::new(),
            models: Vec::new(),
        });
        trim(&mut all);
        drop(all);
        self.work_changed(&input.model_id, "building", number, &note);
        Ok(Started {
            number,
            project,
            looks,
            measures: input.measures,
            save: input.save,
        })
    }

    async fn edit_draft(
        &self,
        mut draft: Draft,
        input: &ChangeInput,
    ) -> Result<(Draft, Vec<String>), McpToolResult> {
        let (operations, changed) = operations(&draft.project, input)?;
        if !operations.is_empty() {
            let edit =
                ProjectEdit::new(operations).map_err(|error| stored(error, INVALID_CHANGE))?;
            draft.project = self
                .repository
                .apply_project_edit(&draft.project, &edit)
                .await
                .map_err(|error| match error {
                    RepositoryError::NotFound => problem(
                        "no_such_release",
                        "A required model has no published release in that range. Nothing was changed.",
                    ),
                    error => stored(error, INVALID_CHANGE),
                })?;
        }
        Ok((draft, changed))
    }

    async fn new_draft(&self, input: &ChangeInput) -> Result<(Draft, Vec<String>), McpToolResult> {
        let entrypoint = input.entrypoint.clone().or_else(|| {
            let python = input
                .files
                .iter()
                .filter(|file| {
                    std::path::Path::new(&file.path)
                        .extension()
                        .is_some_and(|extension| extension == "py")
                })
                .collect::<Vec<_>>();
            python
                .iter()
                .find(|file| file.path == "main.py")
                .or_else(|| python.first().filter(|_| python.len() == 1))
                .map(|file| file.path.clone())
        });
        let Some(entrypoint) = entrypoint else {
            return Err(problem(
                "not_found",
                format!(
                    "There is no model {} yet. To start it, send files with a main.py, or name the entrypoint.",
                    input.model_id
                ),
            ));
        };
        if !(input.edits.is_empty() && input.rename.is_empty() && input.delete.is_empty()) {
            return Err(problem(
                "invalid_argument",
                "A new model starts from files only; edits, rename and delete need an existing one.",
            ));
        }
        let project = self
            .repository
            .assemble_project(
                input.files.clone(),
                entrypoint,
                input.requirements.clone().unwrap_or_default(),
                input.hints.as_deref().unwrap_or_default(),
            )
            .await
            .map_err(|error| stored(error, INVALID_CHANGE))?;
        let changed = input.files.iter().map(|file| file.path.clone()).collect();
        Ok((
            Draft {
                base: None,
                name: None,
                project,
            },
            changed,
        ))
    }

    async fn build_change(&self, model_id: &str, started: Started) -> McpToolResult {
        let result = self
            .renders
            .inspector()
            .run(model_id, started.project, &started.looks, &started.measures)
            .await;
        let number = started.number;
        let (state, report, looks, models) = match result {
            Ok(inspection) => {
                let report = report(&inspection);
                ("ok", report, inspection.looks, inspection.models)
            }
            Err(error) => match inspect_failure(error) {
                Ok(details) => ("failed", json!({"error":details}), Vec::new(), Vec::new()),
                Err(problem) => {
                    let report = json!({"error":problem.raw["structuredContent"]["error"]});
                    ("failed", report, Vec::new(), Vec::new())
                }
            },
        };
        let failed = state == "failed";
        let mut note = String::new();
        {
            let mut all = self.workshop.0.lock().await;
            if let Some(step) = all
                .get_mut(model_id)
                .and_then(|work| work.steps.iter_mut().find(|step| step.number == number))
            {
                step.state = state;
                step.report = report.clone();
                step.looks.clone_from(&looks);
                step.models = models;
                note.clone_from(&step.note);
            }
            trim(&mut all);
            drop(all);
        }
        self.work_changed(model_id, state, number, &note);
        let mut text = if failed {
            format!(
                "Step {number} did not build. The draft keeps the change, so fix it with another one.\n"
            )
        } else {
            format!("Step {number} builds. The draft is not saved yet.\n")
        };
        text.push_str(&describe(&report));
        let mut structured = report;
        structured["model_id"] = json!(model_id);
        structured["step"] = json!(number);
        structured["state"] = json!(state);
        structured["work_uri"] = json!(format!("{}/work", model_uri(model_id)));
        if started.save && !failed {
            let input = SaveInput {
                model_id: model_id.to_owned(),
                name: None,
                expected_revision: None,
                wait_seconds: None,
            };
            let (saved, message, ok) = match self.commit_draft(&input, Some(number)).await {
                Ok(model) => self.settled(&model, wait(None)).await,
                Err(error) => (
                    error.raw["structuredContent"].clone(),
                    error.raw["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    false,
                ),
            };
            text = text.replace("The draft is not saved yet.", &message);
            structured["saved"] = saved;
            return answer(text, structured, &looks, !ok);
        }
        answer(text, structured, &looks, failed)
    }

    pub(super) async fn save_draft(&self, input: SaveInput) -> McpToolResult {
        match self.commit_draft(&input, None).await {
            Ok(model) => {
                let (value, text, ok) = self.settled(&model, wait(input.wait_seconds)).await;
                answer(text, value, &[], !ok)
            }
            Err(error) => error,
        }
    }

    async fn commit_draft(
        &self,
        input: &SaveInput,
        only: Option<u64>,
    ) -> Result<ModelRecord, McpToolResult> {
        let reservation = self.renders.reserve().await.map_err(tool_error)?;
        let mut all = self.workshop.0.lock().await;
        let id = &input.model_id;
        let work = all
            .get_mut(id)
            .filter(|work| work.draft.is_some())
            .ok_or_else(|| problem("no_draft", format!("{id} has no draft to save.")))?;
        let last = work.steps.back();
        if only.is_some_and(|only| last.is_none_or(|step| step.number != only)) {
            return Err(problem(
                "draft_moved_on",
                "Not saved: the draft was changed again while this step was building.",
            ));
        }
        if last.is_none_or(|step| step.state != "ok") {
            return Err(problem(
                "draft_not_built",
                "Not saved: the last step of this draft has not built.",
            ));
        }
        let draft = work.draft.clone().expect("draft checked above");
        let name = input.name.clone().or_else(|| draft.name.clone());
        let model = if let Some(base) = &draft.base {
            let expected = input.expected_revision.as_ref().unwrap_or(base);
            self.repository
                .save_project(id, expected, name.as_deref(), &draft.project)
                .await
                .map_err(|error| match error {
                    RepositoryError::Conflict => problem(
                        "conflict",
                        format!("Not saved: {id} was changed after this draft began. Read {}/open, then either save with its revision as expected_revision to replace it, or use restart to begin again from it.", model_uri(id)),
                    ),
                    error => stored(error, "Not saved: the project or name is not valid."),
                })?
        } else {
            let name = name.unwrap_or_else(|| id.clone());
            self.repository
                .create_project(id, &name, draft.project.clone())
                .await
                .map_err(|error| match error {
                    RepositoryError::Conflict => problem(
                        "conflict",
                        format!("Not saved: a model named {id} already exists, or did before."),
                    ),
                    error => stored(error, "Not saved: the project or name is not valid."),
                })?
        };
        reservation.submit(model.id.clone(), model.desired_source_revision.clone());
        work.draft = None;
        work.name.clone_from(&model.name);
        work.touched = now();
        let (step, note) = work
            .steps
            .back()
            .map_or((0, String::new()), |step| (step.number, step.note.clone()));
        drop(all);
        self.work_changed(id, "saved", step, &note);
        Ok(model)
    }

    /// Wait for a saved revision to finish rendering, then describe it.
    async fn settled(&self, model: &ModelRecord, patience: Duration) -> (Value, String, bool) {
        let deadline = tokio::time::Instant::now() + patience;
        let revision = &model.desired_source_revision;
        let mut changes = self.repository.changes().subscribe();
        let mut model = model.clone();
        loop {
            changes.borrow_and_update();
            if let Ok(current) = self.repository.get_model(&model.id).await {
                model = current.record;
            }
            let pending = matches!(
                model.render_state,
                StoredRenderState::Pending | StoredRenderState::Rendering
            );
            if !pending
                || model.desired_source_revision != *revision
                || tokio::time::timeout_at(deadline, changes.changed())
                    .await
                    .is_err()
            {
                break;
            }
        }
        let short = &revision[..12];
        let mut value = json!({
            "model_id":model.id,
            "revision":model.desired_source_revision,
            "render_state":model.render_state,
            "uri":model_uri(&model.id),
        });
        let (text, ok) = match model.render_state {
            _ if model.desired_source_revision != *revision => (
                "A newer revision replaced this one before it finished.".to_owned(),
                false,
            ),
            StoredRenderState::Ready => {
                value["outputs"] = json!(model.effective_outputs());
                (format!("{} is saved as {short} and ready.", model.id), true)
            }
            StoredRenderState::Failed => {
                let details = self
                    .failure(&model)
                    .unwrap_or_else(|| json!({"message":model.render_error}));
                let text = describe(&json!({"error":details}));
                value["error"] = details;
                (
                    format!("{} is at {short}, but rendering failed. {text}", model.id),
                    false,
                )
            }
            _ => (
                format!(
                    "{} is at {short} and still rendering. Use model.wait.",
                    model.id
                ),
                true,
            ),
        };
        (value, text, ok)
    }

    pub(super) async fn wait_model(&self, input: WaitInput) -> McpToolResult {
        match self.repository.get_model(&input.model_id).await {
            Ok(model) => {
                let (value, text, ok) = self.settled(&model.record, wait(input.wait_seconds)).await;
                answer(text, value, &[], !ok)
            }
            Err(error) => tool_error(error),
        }
    }

    /// Why the desired revision failed, while the server still remembers.
    pub(super) fn failure(&self, model: &ModelRecord) -> Option<Value> {
        (model.render_state == StoredRenderState::Failed)
            .then(|| {
                self.renders
                    .inspector()
                    .failures
                    .get(&model.id, &model.desired_source_revision)
            })
            .flatten()
    }

    pub(super) async fn discard_draft(
        &self,
        input: &ModelIdInput,
    ) -> Result<Value, RepositoryError> {
        let mut all = self.workshop.0.lock().await;
        let work = all
            .get_mut(&input.model_id)
            .filter(|work| work.draft.is_some())
            .ok_or(RepositoryError::NotFound)?;
        work.draft = None;
        work.touched = now();
        let step = work.count;
        drop(all);
        self.work_changed(&input.model_id, "discarded", step, "");
        Ok(json!({"model_id":input.model_id,"discarded":true}))
    }

    /// Look at or measure the draft, the saved project, or an exact revision.
    pub(super) async fn look(&self, input: LookInput) -> McpToolResult {
        self.try_look(input).await.unwrap_or_else(|error| error)
    }

    async fn try_look(&self, input: LookInput) -> Answer {
        check_requests(&input.looks, &input.measures)?;
        if input.looks.is_empty() && input.measures.is_empty() {
            return Err(problem("invalid_argument", "Ask for at least one."));
        }
        let draft = if input.saved || input.revision.is_some() {
            None
        } else {
            let all = self.workshop.0.lock().await;
            all.get(&input.model_id)
                .and_then(|work| work.draft.as_ref())
                .map(|draft| draft.project.clone())
        };
        let (project, source) = if let Some(project) = draft {
            (project, "draft".to_owned())
        } else {
            let revision = match input.revision {
                Some(revision) => revision,
                None => {
                    self.repository
                        .get_model(&input.model_id)
                        .await
                        .map_err(tool_error)?
                        .record
                        .desired_source_revision
                }
            };
            let project = self
                .repository
                .get_project(&input.model_id, &revision)
                .await
                .map_err(tool_error)?;
            (project, revision)
        };
        let result = self
            .renders
            .inspector()
            .run(&input.model_id, project, &input.looks, &input.measures)
            .await;
        let (mut report, looks, failed) = match result {
            Ok(inspection) => (report(&inspection), inspection.looks, false),
            Err(error) => (json!({"error":inspect_failure(error)?}), Vec::new(), true),
        };
        let text = describe(&report);
        report["model_id"] = json!(input.model_id);
        report["source"] = json!(source);
        Ok(answer(text, report, &looks, failed))
    }

    pub(super) async fn work_exists(&self, model_id: &str) -> bool {
        self.workshop.0.lock().await.contains_key(model_id)
    }

    pub(super) async fn work_index(&self) -> Value {
        let all = self.workshop.0.lock().await;
        let mut items: Vec<_> = all
            .iter()
            .map(|(id, work)| {
                let last = work.steps.back();
                json!({
                    "model_id":id,"name":work.name,"draft":work.draft.is_some(),
                    "state":work.state(),"step":work.count,
                    "note":last.map(|step| step.note.as_str()),
                    "updated_at":work.touched,"uri":format!("{}/work", model_uri(id)),
                })
            })
            .collect();
        drop(all);
        items.sort_by(|left, right| {
            right["updated_at"]
                .as_str()
                .cmp(&left["updated_at"].as_str())
        });
        json!({"work":items})
    }

    pub(super) async fn work(&self, model_id: &str) -> Result<Value, RepositoryError> {
        let all = self.workshop.0.lock().await;
        let base = format!("{}/work", model_uri(model_id));
        let Some(work) = all.get(model_id) else {
            drop(all);
            self.repository.get_model(model_id).await?;
            return Ok(json!({"model_id":model_id,"draft":null,"steps":[]}));
        };
        let steps = work.steps.iter().map(|step| {
            let uri = format!("{base}/steps/{}", step.number);
            json!({
                "step":step.number,"note":step.note,"at":step.at,"state":step.state,
                "revision":step.revision,"changed":step.changed,"result":step.report,
                "models":step.models.iter().map(|(id, _)| json!({
                    "output_id":id,"uri":format!("{uri}/outputs/{id}/model.glb"),
                    "mimeType":"model/gltf-binary"
                })).collect::<Vec<_>>(),
                "looks":step.looks.iter().enumerate().map(|(index, look)| {
                    let mut item = look.report.clone();
                    if look.image.is_some() {
                        item["uri"] = json!(format!("{uri}/looks/{}", index + 1));
                    }
                    item
                }).collect::<Vec<_>>(),
            })
        });
        Ok(json!({
            "model_id":model_id,"name":work.name,"state":work.state(),
            "updated_at":work.touched,
            "draft":work.draft.as_ref().map(|draft| json!({
                "base_revision":draft.base,"entrypoint":draft.project.entrypoint,
                "requirements":draft.project.requirements,
                "files":workspace::file_index(&draft.project.files).into_iter().map(|mut file| {
                    let path = uniform::encoded_path(file["path"].as_str().unwrap_or_default());
                    file["uri"] = json!(format!("{base}/files/{path}"));
                    file
                }).collect::<Vec<_>>(),
            })),
            "steps":steps.collect::<Vec<_>>(),
        }))
    }

    pub(super) async fn work_file(
        &self,
        model_id: &str,
        path: &str,
    ) -> Result<String, RepositoryError> {
        let all = self.workshop.0.lock().await;
        all.get(model_id)
            .and_then(|work| work.draft.as_ref())
            .and_then(|draft| draft.project.files.iter().find(|file| file.path == path))
            .map(|file| file.content.clone())
            .ok_or(RepositoryError::NotFound)
    }

    pub(super) async fn work_blob(
        &self,
        model_id: &str,
        step: &str,
        kind: &str,
        key: &str,
    ) -> Result<Bytes, RepositoryError> {
        let number = step.parse().map_err(|_| RepositoryError::Invalid)?;
        let all = self.workshop.0.lock().await;
        let step = all
            .get(model_id)
            .and_then(|work| work.step(number))
            .ok_or(RepositoryError::NotFound)?;
        let found = if kind == "outputs" {
            step.models
                .iter()
                .find(|(id, _)| id == key)
                .map(|(_, glb)| glb.clone())
        } else {
            key.parse::<usize>()
                .ok()
                .and_then(|index| step.looks.get(index.checked_sub(1)?))
                .and_then(|look| look.image.clone())
        };
        drop(all);
        found.ok_or(RepositoryError::NotFound)
    }
}
