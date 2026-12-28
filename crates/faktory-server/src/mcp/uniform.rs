//! Resource-first MCP facade over canonical projects, never filesystem access.

use mcp::{
    McpResourceList, McpResourceResult, McpResourceTemplateList, McpToolList,
    server::{BoxFuture, ServerCapabilities, ServerHandler, ServerInfo},
};

use super::*;
use crate::model::{
    ModelRequest,
    project::{MAX_PROJECT_FILE_BYTES, normalize_user_path},
    validate_model_id,
};

const GUIDE: &str = "Faktory builds CadQuery models on the server. Work here, not in local files: draft.change edits a draft, builds it and returns pictures, sizes and the failing line in one call. model.look and model.measure inspect without changing anything. draft.save makes the draft the model. Read a model's /open resource first; it lists changes people asked for.";

/// Every action with its group. Each is also a tool of its own.
const ACTIONS: [(&str, &str, &str); 27] = [
    (
        "execute",
        "draft.change",
        "Change a model's draft and build it, without saving a revision. Takes whole files, exact text edits, renames and deletions together, and returns pictures, sizes, measurements, printed output, or the failing project line. Starts from the saved model, or starts a new model when none exists. Send no changes to build again. Set save to keep the result once it builds.",
    ),
    (
        "execute",
        "draft.save",
        "Save a built draft as the model's next revision and wait for its render. Creates the model if it is new.",
    ),
    (
        "destroy",
        "draft.discard",
        "Throw away a model's unsaved draft.",
    ),
    (
        "query",
        "model.look",
        "Take up to eight pictures from any angle, cut open, with parts hidden, as line drawings or as sheets. Shows the draft when there is one.",
    ),
    (
        "query",
        "model.measure",
        "Measure size, distance and overlap between parts, clashes in an assembly, or a cross-section. Uses the draft when there is one.",
    ),
    (
        "query",
        "model.wait",
        "Wait for the saved model to finish rendering, then return its state or the failing line.",
    ),
    (
        "create",
        "request.create",
        "Note a change someone wants on a model.",
    ),
    (
        "execute",
        "request.finish",
        "Mark a requested change as done, with an optional reply.",
    ),
    ("destroy", "request.delete", "Remove a requested change."),
    (
        "create",
        "model.create",
        "Create a saved model from complete files. Prefer draft.change, which builds before saving.",
    ),
    ("create", "file.create", "Add one file to the saved model."),
    ("create", "view.create", "Save a named camera view."),
    (
        "destroy",
        "file.destroy",
        "Remove one file from the saved model.",
    ),
    ("destroy", "view.destroy", "Delete a saved view."),
    (
        "destroy",
        "model.destroy",
        "Permanently delete an unpublished model.",
    ),
    ("execute", "model.set-name", "Rename a model."),
    (
        "execute",
        "file.rename",
        "Rename one file in the saved model.",
    ),
    (
        "execute",
        "entrypoint.set",
        "Choose the Python file the saved model starts from.",
    ),
    (
        "execute",
        "dependencies.set",
        "Set which released models the saved model uses.",
    ),
    ("execute", "view.update", "Change a saved view."),
    (
        "execute",
        "view.set-default",
        "Choose the view a model opens with.",
    ),
    (
        "execute",
        "model.render.retry",
        "Render a failed saved model again.",
    ),
    (
        "execute",
        "model.release.publish",
        "Permanently publish an immutable release of a ready model. Compatible models that use it are updated.",
    ),
    (
        "query",
        "model.glob",
        "Find saved project files by path pattern.",
    ),
    (
        "query",
        "model.grep",
        "Search saved project files with a regular expression.",
    ),
    (
        "query",
        "view.render",
        "Take the picture of a saved view of the saved model.",
    ),
    (
        "query",
        "model.print",
        "Get a five-minute link to a printable STL, or to a ZIP of all printable parts.",
    ),
];

const GLB_MIME: &str = "model/gltf-binary";
const PDF_MIME: &str = "application/pdf";
const SVG_MIME: &str = "image/svg+xml";
const DRAWINGS: [(&str, &str); 2] = [("drawing.svg", SVG_MIME), ("drawing.png", "image/png")];
const INSTRUCTIONS: [(&str, &str); 2] = [
    ("instructions.svg", SVG_MIME),
    ("instructions.png", "image/png"),
];

impl ServerHandler for FaktoryMcp {
    fn server_info(&self) -> ServerInfo {
        ServerInfo::new("faktory", env!("CARGO_PKG_VERSION"))
    }

    fn instructions(&self) -> Option<String> {
        Some(GUIDE.to_owned())
    }

    fn capabilities(&self) -> ServerCapabilities {
        ServerCapabilities::new()
            .tools()
            .resources()
            .skills()
            .events()
    }

    fn skill_catalog(&self) -> Option<Arc<mcp::skills::SkillCatalog>> {
        Some(self.catalog.clone())
    }

    fn list_tools(
        &self,
        cursor: Option<String>,
        _: ServerContext,
    ) -> BoxFuture<ServerResult<McpToolList>> {
        Box::pin(async move {
            reject_cursor(cursor)?;
            Ok(McpToolList {
                tools: definitions(),
                next_cursor: None,
            })
        })
    }

    fn call_tool(
        &self,
        call: McpToolCall,
        _: ServerContext,
    ) -> BoxFuture<ServerResult<McpToolResult>> {
        let server = self.clone();
        Box::pin(async move {
            if let Some((group, action, _)) =
                ACTIONS.iter().find(|(_, action, _)| *action == call.name)
            {
                if !call.arguments.is_object() {
                    return Err(ServerError::invalid_params("input must be an object"));
                }
                return server.action(group, action, call).await;
            }
            if !["create", "edit", "destroy", "execute", "query"].contains(&call.name.as_str()) {
                return Err(ServerError::method_not_found("unknown tool"));
            }
            if call.name == "edit" {
                let input: TextEditInput = parse(call)?;
                return Ok(match server.edit_text(input).await {
                    Ok(model) => result(json!({"model":model,"uri":model_uri(&model.id)})),
                    Err(error) => tool_error(error),
                });
            }
            let envelope: ActionInput = parse(call.clone())?;
            let action = envelope.action;
            let arguments = envelope.input;
            if !arguments.is_object() {
                return Err(ServerError::invalid_params("input must be an object"));
            }
            let input = McpToolCall {
                arguments,
                ..call.clone()
            };
            server.action(&call.name, &action, input).await
        })
    }

    fn list_events(
        &self,
        cursor: Option<String>,
        _: ServerContext,
    ) -> BoxFuture<ServerResult<mcp::McpEventList>> {
        Box::pin(async move {
            reject_cursor(cursor)?;
            Ok(events::list())
        })
    }

    fn stream_events(
        &self,
        request: mcp::McpEventStreamRequest,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<()>> {
        Box::pin(events::stream(self.clone(), request, context))
    }

    fn list_resources(
        &self,
        cursor: Option<String>,
        _: ServerContext,
    ) -> BoxFuture<ServerResult<McpResourceList>> {
        Box::pin(async move {
            reject_cursor(cursor)?;
            Ok(McpResourceList {
                resources: [
                    json!({
                        "uri":"faktory://models", "name":"Models", "mimeType":"application/json",
                        "description":"Model collection with canonical project, release, view, and stored-image links."
                    }),
                    json!({
                        "uri":"faktory://work", "name":"Work in progress", "mimeType":"application/json",
                        "description":"Drafts and recent build steps, newest first. Kept in memory and lost on restart."
                    }),
                ]
                .iter()
                .map(|value| mcp::parse_resource_definition(value).expect("static resource definition"))
                .collect(),
                next_cursor: None,
            })
        })
    }

    #[allow(clippy::too_many_lines)]
    fn list_resource_templates(
        &self,
        cursor: Option<String>,
        _: ServerContext,
    ) -> BoxFuture<ServerResult<McpResourceTemplateList>> {
        Box::pin(async move {
            reject_cursor(cursor)?;
            let resource_templates = [
                (
                    "faktory://models/{model_id}",
                    "Model metadata",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/project",
                    "Complete desired project",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/open",
                    "Project summary and guidance",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/work",
                    "Draft files and recent build steps",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/work/files/{path}",
                    "Draft file",
                    "text/plain",
                ),
                (
                    "faktory://models/{model_id}/work/steps/{step}/outputs/{output_id}/model.glb",
                    "Output as it was at a build step",
                    GLB_MIME,
                ),
                (
                    "faktory://models/{model_id}/work/steps/{step}/looks/{look}",
                    "Picture from a build step",
                    "image/png",
                ),
                (
                    "faktory://models/{model_id}/requests",
                    "Changes people asked for",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/files",
                    "File index",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/files/{path}",
                    "Desired file",
                    "text/plain",
                ),
                (
                    "faktory://models/{model_id}/revisions/{revision}/files/{path}",
                    "Immutable file",
                    "text/plain",
                ),
                (
                    "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/model.glb",
                    "Last successful render output",
                    GLB_MIME,
                ),
                ("faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/print", "Signed printable STL link", "application/json"),
                ("faktory://models/{model_id}/revisions/{revision}/print-set", "Signed printable ZIP link", "application/json"),
                (
                    "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/drawing.svg",
                    "Dimensioned drawing",
                    SVG_MIME,
                ),
                (
                    "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/drawing.png",
                    "Dimensioned drawing preview",
                    "image/png",
                ),
                ("faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions.svg", "Instruction sheet", SVG_MIME),
                ("faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions.pdf", "Instruction document", PDF_MIME),
                ("faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions.png", "Instruction sheet preview", "image/png"),
                ("faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions-{page}.svg", "Instruction pages 2 to 8", SVG_MIME),
                ("faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions-{page}.png", "Instruction previews 2 to 8", "image/png"),
                (
                    "faktory://models/{model_id}/hints",
                    "Editable hints body",
                    "text/plain",
                ),
                (
                    "faktory://models/{model_id}/releases",
                    "Release collection",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/releases/{version}",
                    "Release metadata and exact closure",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/releases/{version}/outputs",
                    "Published release outputs",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/model.glb",
                    "Published release render output",
                    GLB_MIME,
                ),
                (
                    "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/drawing.svg",
                    "Published dimensioned drawing",
                    SVG_MIME,
                ),
                (
                    "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/drawing.png",
                    "Published dimensioned drawing preview",
                    "image/png",
                ),
                ("faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions.svg", "Published instruction sheet", SVG_MIME),
                ("faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions.pdf", "Published instruction document", PDF_MIME),
                ("faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions.png", "Published instruction sheet preview", "image/png"),
                ("faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions-{page}.svg", "Published instruction pages 2 to 8", SVG_MIME),
                ("faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions-{page}.png", "Published instruction previews 2 to 8", "image/png"),
                (
                    "faktory://models/{model_id}/views",
                    "View collection",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/views/{view_id}",
                    "Saved view",
                    "application/json",
                ),
                (
                    "faktory://models/{model_id}/views/{view_id}/image",
                    "Existing saved-view image; never renders",
                    "image/png",
                ),
                (
                    "faktory://models/{model_id}/images/{output_id}/{style}/{projection}",
                    "Stored last-successful projection",
                    "image/png",
                ),
            ]
            .into_iter()
            .map(|(uri, name, mime)| {
                mcp::parse_resource_template_definition(
                    &json!({"uriTemplate":uri,"name":name,"mimeType":mime}),
                )
                .expect("static template definition")
            })
            .collect();
            Ok(McpResourceTemplateList {
                resource_templates,
                next_cursor: None,
            })
        })
    }

    fn read_resource(
        &self,
        uri: String,
        _: ServerContext,
    ) -> BoxFuture<ServerResult<McpResourceResult>> {
        let server = self.clone();
        Box::pin(async move {
            if let Some(resource) = server.catalog.read(&uri) {
                return Ok(resource);
            }
            server
                .read(&uri)
                .await
                .map_err(|error| resource_error(error, &uri))
        })
    }
}

fn reject_cursor(cursor: Option<String>) -> ServerResult<()> {
    if cursor.is_some() {
        Err(ServerError::invalid_params("invalid cursor"))
    } else {
        Ok(())
    }
}

fn resource_error(error: RepositoryError, uri: &str) -> ServerError {
    match error {
        RepositoryError::Invalid | RepositoryError::NotFound => {
            ServerError::resource_not_found(uri)
        }
        RepositoryError::Conflict => {
            ServerError::invalid_params("Resource changed concurrently; read again.")
        }
        RepositoryError::Corrupt => ServerError::internal("Stored state is invalid."),
        RepositoryError::Unavailable => {
            ServerError::internal("Faktory is temporarily unavailable.")
        }
    }
}

pub(super) fn model_uri(id: &str) -> String {
    format!("faktory://models/{id}")
}

pub(super) fn encoded_path(path: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("write String");
        }
    }
    encoded
}

fn decoded_path(encoded: &str) -> Result<String, RepositoryError> {
    let mut bytes = Vec::new();
    let mut remaining = encoded.as_bytes();
    while let Some((&first, tail)) = remaining.split_first() {
        if first == b'%' {
            let hex = tail.get(..2).ok_or(RepositoryError::Invalid)?;
            let text = std::str::from_utf8(hex).map_err(|_| RepositoryError::Invalid)?;
            bytes.push(u8::from_str_radix(text, 16).map_err(|_| RepositoryError::Invalid)?);
            remaining = &tail[2..];
        } else {
            bytes.push(first);
            remaining = tail;
        }
    }
    let path = String::from_utf8(bytes).map_err(|_| RepositoryError::Invalid)?;
    if encoded_path(&path) != encoded
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(RepositoryError::Invalid);
    }
    if path != "AGENTS.md" {
        normalize_user_path(&path)?;
    }
    Ok(path)
}

fn parts(uri: &str) -> Result<Vec<&str>, RepositoryError> {
    let rest = uri
        .strip_prefix("faktory://models/")
        .ok_or(RepositoryError::Invalid)?;
    if rest.contains(['?', '#']) || rest.ends_with('/') {
        return Err(RepositoryError::Invalid);
    }
    let parts: Vec<_> = rest.split('/').collect();
    validate_model_id(parts[0])?;
    Ok(parts)
}

fn text_resource(uri: &str, mime: &str, text: String, metadata: Value) -> McpResourceResult {
    McpResourceResult {
        raw: json!({"contents":[{"uri":uri,"mimeType":mime,"text":text}],"_meta":metadata}),
    }
}

fn json_resource(uri: &str, value: Value) -> McpResourceResult {
    text_resource(uri, "application/json", value.to_string(), json!({}))
}

async fn desired_project(
    repository: &Repository,
    id: &str,
    revision: &str,
) -> Result<crate::model::project::ProjectBundle, RepositoryError> {
    repository.get_project(id, revision).await.map_err(|error| {
        if error == RepositoryError::NotFound {
            RepositoryError::Corrupt
        } else {
            error
        }
    })
}

fn blob_resource(uri: &str, mime: &str, bytes: &[u8]) -> McpResourceResult {
    McpResourceResult {
        raw: json!({"contents":[{"uri":uri,"mimeType":mime,"blob":BASE64.encode(bytes)}]}),
    }
}

fn image_resource(uri: &str, image: &str, metadata: Value) -> McpResourceResult {
    McpResourceResult {
        raw: json!({"contents":[
            {"uri":uri,"mimeType":"image/png","blob":image},
            {"uri":uri,"mimeType":"application/json","text":metadata.to_string()}
        ]}),
    }
}

fn page_links(
    base: &str,
    outputs: &[crate::model::ModelOutputSummaryRecord],
) -> (Vec<Value>, Vec<Value>, Option<Value>) {
    let mut links = Vec::new();
    let mut instructions = Vec::new();
    let mut pdf = None;
    for output in outputs {
        let link = |(file, mime): (&str, &str)| {
            json!({
                "output_id": output.output_id,
                "uri": format!("{base}/{}/{file}", output.output_id),
                "mimeType": mime,
            })
        };
        if output.drawing {
            links.extend(DRAWINGS.map(link));
        }
        if output.instructions {
            pdf = Some(link(("instructions.pdf", PDF_MIME)));
            for page in 1..=output.instruction_pages.unwrap_or(1) {
                for (name, mime) in INSTRUCTIONS {
                    let file = if page == 1 {
                        name.to_owned()
                    } else {
                        name.replace('.', &format!("-{page}."))
                    };
                    let mut item = link((&file, mime));
                    item["page"] = json!(page);
                    instructions.push(item);
                }
            }
        }
    }
    (links, instructions, pdf)
}

fn page_file(file: &str) -> Option<(Option<u8>, &'static str)> {
    let (stem, ext) = file.rsplit_once('.')?;
    let mime = match ext {
        "svg" => SVG_MIME,
        "png" => "image/png",
        _ => return None,
    };
    let page = match stem {
        "drawing" => None,
        "instructions" => Some(1),
        _ => match stem.strip_prefix("instructions-")?.as_bytes() {
            [digit @ b'2'..=b'8'] => Some(digit - b'0'),
            _ => return None,
        },
    };
    Some((page, mime))
}

fn image_links(model: &ModelRecord) -> Vec<String> {
    let mut links = Vec::new();
    for output in model.effective_outputs() {
        for projection in [
            "isometric",
            "front",
            "back",
            "left",
            "right",
            "top",
            "bottom",
        ] {
            for style in ["technical", "shaded"] {
                if style == "technical" || output.primary {
                    links.push(format!(
                        "{}/images/{}/{style}/{projection}",
                        model_uri(&model.id),
                        output.output_id
                    ));
                }
            }
        }
    }
    links
}

impl FaktoryMcp {
    #[allow(clippy::too_many_lines)]
    async fn read(&self, uri: &str) -> Result<McpResourceResult, RepositoryError> {
        if uri == "faktory://models" {
            let models = self.repository.list_models().await?;
            return Ok(json_resource(
                uri,
                json!({"models":models.iter().map(|model| json!({"model":model,"uri":model_uri(&model.id)})).collect::<Vec<_>>()}),
            ));
        }
        if uri == "faktory://work" {
            return Ok(json_resource(uri, self.work_index().await));
        }
        let segments = parts(uri)?;
        let id = segments[0];
        match &segments[1..] {
            ["work"] => return Ok(json_resource(uri, self.work(id).await?)),
            ["work", "files", path] => {
                let path = decoded_path(path)?;
                let text = self.work_file(id, &path).await?;
                let metadata = json!({"model_id":id,"draft":true,"path":path});
                return Ok(text_resource(uri, "text/plain", text, metadata));
            }
            ["work", "steps", step, "outputs", output, "model.glb"] => {
                let glb = self.work_blob(id, step, "outputs", output).await?;
                return Ok(blob_resource(uri, GLB_MIME, &glb));
            }
            ["work", "steps", step, "looks", look] => {
                let image = self.work_blob(id, step, "looks", look).await?;
                return Ok(blob_resource(uri, "image/png", &image));
            }
            ["requests"] => {
                let requests = self.repository.model_requests(id).await?;
                return Ok(json_resource(
                    uri,
                    json!({"model_id":id,"requests":requests}),
                ));
            }
            _ => {}
        }
        let print = match &segments[1..] {
            ["revisions", revision, "outputs", output_id, "print"] => {
                Some((*revision, Some(*output_id)))
            }
            ["revisions", revision, "print-set"] => Some((*revision, None)),
            _ => None,
        };
        if let Some((revision, output)) = print {
            let link = self
                .prints
                .issue(&self.repository, id, revision, output)
                .await?;
            return Ok(json_resource(uri, link));
        }
        if let [scope, key, "outputs", output_id, "instructions.pdf"] = &segments[1..] {
            let pdf = self
                .repository
                .instruction_pdf(id, scope, key, output_id)
                .await?;
            return Ok(McpResourceResult {
                raw: json!({"contents":[{"uri":uri,"mimeType":PDF_MIME,"blob":BASE64.encode(pdf)}]}),
            });
        }
        if let [scope, key, "outputs", output_id, file] = &segments[1..]
            && let Some((page, mime)) = page_file(file)
        {
            let png = mime == "image/png";
            let bytes = match (*scope, page) {
                ("revisions", Some(number)) => {
                    self.repository
                        .instructions_output(id, key, output_id, number, png)
                        .await?
                }
                ("revisions", None) => {
                    self.repository
                        .drawing_output(id, key, output_id, png)
                        .await?
                }
                ("releases", _) => {
                    let version = Version::parse(key).map_err(|_| RepositoryError::Invalid)?;
                    if let Some(number) = page {
                        self.repository
                            .release_instructions_output(id, &version, output_id, number, png)
                            .await?
                    } else {
                        self.repository
                            .release_drawing_output(id, &version, output_id, png)
                            .await?
                    }
                }
                _ => return Err(RepositoryError::Invalid),
            };
            return Ok(McpResourceResult {
                raw: json!({"contents":[{"uri":uri,"mimeType":mime,"blob":BASE64.encode(bytes)}]}),
            });
        }
        let glb = match &segments[1..] {
            ["revisions", revision, "outputs", output_id, "model.glb"] => Some(
                self.repository
                    .geometry_output(id, revision, output_id)
                    .await?,
            ),
            ["releases", version, "outputs", output_id, "model.glb"] => {
                let version = Version::parse(version).map_err(|_| RepositoryError::Invalid)?;
                Some(
                    self.repository
                        .release_geometry_output(id, &version, output_id)
                        .await?,
                )
            }
            _ => None,
        };
        if let Some(glb) = glb {
            if glb.len() > crate::render::MAX_GLB_BYTES {
                return Err(RepositoryError::Corrupt);
            }
            return Ok(McpResourceResult {
                raw: json!({"contents":[{"uri":uri,"mimeType":GLB_MIME,"blob":BASE64.encode(glb)}]}),
            });
        }
        let model = self.repository.get_model(id).await?.record;
        let base = model_uri(id);
        let desired = model.desired_source_revision.clone();
        let metadata = json!({"model_id":id,"revision":desired});
        let value = match &segments[1..] {
            [] => {
                let revision = &model.current_successful_source_revision;
                let outputs = model.effective_outputs();
                let print_outputs: Vec<_> = outputs.iter().filter(|o| o.printable == Some(true)).map(|o| {
                    json!({"output_id":o.output_id,"uri":format!("{base}/revisions/{revision}/outputs/{}/print",o.output_id)})
                }).collect();
                let print_set_uri = (!print_outputs.is_empty())
                    .then(|| format!("{base}/revisions/{revision}/print-set"));
                let (drawing_outputs, instruction_outputs, instruction_pdf) =
                    page_links(&format!("{base}/revisions/{revision}/outputs"), &outputs);
                let glb_outputs = outputs
                    .iter()
                    .filter(|_| !revision.is_empty())
                    .map(|output| {
                        let output_id = &output.output_id;
                        json!({"output_id":output_id,"uri":format!("{base}/revisions/{revision}/outputs/{output_id}/model.glb"),"mimeType":GLB_MIME})
                    })
                    .collect::<Vec<_>>();
                json!({"model":model,"render_failure":self.failure(&model),"work_uri":format!("{base}/work"),"requests_uri":format!("{base}/requests"),"uri":base,"project_uri":format!("{base}/project"),"open_uri":format!("{base}/open"),"files_uri":format!("{base}/files"),"hints_uri":format!("{base}/hints"),"releases_uri":format!("{base}/releases"),"views_uri":format!("{base}/views"),"images":image_links(&model),"glb_outputs":glb_outputs,"drawing_outputs":drawing_outputs,"instruction_outputs":instruction_outputs,"instruction_pdf":instruction_pdf,"print_outputs":print_outputs,"print_set_uri":print_set_uri})
            }
            ["project"] => {
                let project = desired_project(&self.repository, id, &desired).await?;
                json!({"model":model,"project":project,"revision":desired,"files_uri":format!("{base}/files")})
            }
            ["open"] => {
                let mut value = workspace::model_open(&self.repository, id).await?;
                value["render_failure"] = json!(self.failure(&model));
                value["requests"] = self
                    .repository
                    .model_requests(id)
                    .await?
                    .iter()
                    .filter(|request| request.done_at.is_none())
                    .map(|request| json!(request))
                    .collect();
                value["draft"] = self.work(id).await?["draft"].take();
                value["work_uri"] = json!(format!("{base}/work"));
                value
            }
            ["files"] => {
                let project = desired_project(&self.repository, id, &desired).await?;
                let mut files = workspace::file_index(&project.files);
                for file in &mut files {
                    let path = file["path"]
                        .as_str()
                        .ok_or(RepositoryError::Corrupt)?
                        .to_owned();
                    file["uri"] = json!(format!(
                        "{base}/revisions/{desired}/files/{}",
                        encoded_path(&path)
                    ));
                    if path != "AGENTS.md" {
                        file["edit_uri"] = json!(format!("{base}/files/{}", encoded_path(&path)));
                    }
                }
                json!({"model_id":id,"revision":desired,"files":files})
            }
            ["hints"] => {
                let project = desired_project(&self.repository, id, &desired).await?;
                return Ok(text_resource(
                    uri,
                    "text/plain",
                    project.hints()?.to_owned(),
                    metadata,
                ));
            }
            ["files", path] => {
                return self
                    .file_resource(uri, id, &desired, &decoded_path(path)?)
                    .await;
            }
            ["revisions", revision, "files", path] => {
                return self
                    .file_resource(uri, id, revision, &decoded_path(path)?)
                    .await;
            }
            ["releases"] => {
                json!({"model_id":id,"releases":self.repository.list_model_releases(id).await?.iter().map(|release| json!({"release":model_release_value(release),"uri":format!("{base}/releases/{}",release.version)})).collect::<Vec<_>>()})
            }
            ["releases", version, "outputs"] => {
                let version = Version::parse(version).map_err(|_| RepositoryError::Invalid)?;
                let (revision, outputs) = self.repository.release_outputs(id, &version).await?;
                let glb_outputs: Vec<_> = outputs.iter().map(|output| {
                    let output_id = &output.output_id;
                    json!({"output_id":output_id,"primary":output.primary,"uri":format!("{base}/releases/{version}/outputs/{output_id}/model.glb"),"mimeType":GLB_MIME})
                }).collect();
                let (drawing_outputs, instruction_outputs, instruction_pdf) =
                    page_links(&format!("{base}/releases/{version}/outputs"), &outputs);
                json!({"model_id":id,"version":version,"project_revision":revision,"glb_outputs":glb_outputs,"drawing_outputs":drawing_outputs,"instruction_outputs":instruction_outputs,"instruction_pdf":instruction_pdf})
            }
            ["releases", version] => {
                let input = ModelReleaseGetInput {
                    model_id: id.to_owned(),
                    version: Version::parse(version).map_err(|_| RepositoryError::Invalid)?,
                };
                let mut value = model_release_get_value(&self.repository, &input).await?;
                let revision = value["release"]["project_revision"]
                    .as_str()
                    .ok_or(RepositoryError::Corrupt)?
                    .to_owned();
                if let Some(files) = value["files"].as_array_mut() {
                    for file in files {
                        if let Some(path) = file["path"].as_str() {
                            file["uri"] = json!(format!(
                                "{base}/revisions/{revision}/files/{}",
                                encoded_path(path)
                            ));
                        }
                    }
                }
                value
            }
            ["views"] => {
                json!({"views":self.repository.list_views(id).await?.iter().map(|view| json!({"view":view,"uri":format!("{base}/views/{}",view.id),"image_uri":format!("{base}/views/{}/image",view.id)})).collect::<Vec<_>>()})
            }
            ["views", view] => json!({"view":self.repository.get_view(id,view).await?.record}),
            ["views", view, "image"] => {
                let view = self.repository.get_view(id, view).await?.record;
                let revision = &model.current_successful_source_revision;
                if revision.is_empty() {
                    return Err(RepositoryError::NotFound);
                }
                let output = model.primary_output()?;
                let identity = ViewRenderIdentity {
                    revision: revision.clone(),
                    output_id: output.output_id.clone(),
                    view_id: view.id.clone(),
                    view_etag: view.etag.clone(),
                };
                let image = self.repository.cached_view_image(id, &identity).await?;
                validate_visual_png(&image).map_err(|_| RepositoryError::Corrupt)?;
                let current = self.repository.get_model(id).await?.record;
                let current_view = self.repository.get_view(id, &view.id).await?.record;
                if current.current_successful_source_revision != *revision
                    || current_view.etag != view.etag
                    || current.primary_output()?.output_id != identity.output_id
                {
                    return Err(RepositoryError::Conflict);
                }
                return Ok(image_resource(
                    uri,
                    &BASE64.encode(image),
                    json!({"model_id":id,"output_id":output.output_id,"output_role":output.role,"primary":true,"view_id":view.id,"view_etag":view.etag,"desired_revision":current.desired_source_revision,"rendered_revision":revision,"render_state":current.render_state,"stale":current.desired_source_revision != *revision,"style":"shaded","recipe":VISUAL_RECIPE,"width":PROJECTION_WIDTH,"height":PROJECTION_HEIGHT,"mime_type":"image/png"}),
                ));
            }
            ["images", output, style, projection] => {
                let projection = serde_json::from_value(json!(projection))
                    .map_err(|_| RepositoryError::Invalid)?;
                let style =
                    serde_json::from_value(json!(style)).map_err(|_| RepositoryError::Invalid)?;
                let image =
                    inspect_model(&self.repository, id, Some(output), projection, style).await?;
                return Ok(image_resource(
                    uri,
                    image.raw["content"][1]["data"]
                        .as_str()
                        .ok_or(RepositoryError::Corrupt)?,
                    image.raw["structuredContent"]["metadata"].clone(),
                ));
            }
            _ => return Err(RepositoryError::NotFound),
        };
        let mut value = value;
        if segments.get(1) == Some(&"open") {
            value["files_uri"] = json!(format!("{base}/files"));
            value["hints_uri"] = json!(format!("{base}/hints"));
            let revision = value["revision"]
                .as_str()
                .ok_or(RepositoryError::Corrupt)?
                .to_owned();
            if let Some(files) = value["files"].as_array_mut() {
                for file in files {
                    if let Some(path) = file["path"].as_str() {
                        file["uri"] = json!(format!(
                            "{base}/revisions/{revision}/files/{}",
                            encoded_path(path)
                        ));
                    }
                }
            }
        }
        Ok(json_resource(uri, value))
    }

    async fn file_resource(
        &self,
        uri: &str,
        id: &str,
        revision: &str,
        path: &str,
    ) -> Result<McpResourceResult, RepositoryError> {
        let desired = parts(uri)?.get(1) == Some(&"files");
        let project = if desired {
            desired_project(&self.repository, id, revision).await?
        } else {
            self.repository.get_project(id, revision).await?
        };
        let file = project
            .files
            .iter()
            .find(|file| file.path == path)
            .ok_or(RepositoryError::NotFound)?;
        Ok(text_resource(
            uri,
            "text/plain",
            file.content.clone(),
            json!({"model_id":id,"revision":revision,"path":path}),
        ))
    }

    pub(super) async fn edit_text(
        &self,
        input: TextEditInput,
    ) -> Result<ModelRecord, RepositoryError> {
        let segments = parts(&input.uri)?;
        let id = segments[0];
        let model = self.repository.get_model(id).await?.record;
        if model.desired_source_revision != input.expected_revision {
            return Err(RepositoryError::Conflict);
        }
        let project = desired_project(&self.repository, id, &input.expected_revision).await?;
        let operation = match &segments[1..] {
            ["hints"] => {
                let old = project.hints()?.to_owned();
                let new = apply_edits(&old, &input.edits)?;
                ProjectOperation::HintsTextSet { content: new }
            }
            ["files", path] => {
                let path = decoded_path(path)?;
                normalize_user_path(&path)?;
                let old = project
                    .files
                    .iter()
                    .find(|file| file.path == path)
                    .ok_or(RepositoryError::NotFound)?
                    .content
                    .clone();
                let new = apply_edits(&old, &input.edits)?;
                ProjectOperation::FileTextSet { path, content: new }
            }
            _ => return Err(RepositoryError::Invalid),
        };
        edit_and_schedule(
            self.repository.clone(),
            self.renders.clone(),
            EditInput {
                model_id: id.to_owned(),
                expected_revision: input.expected_revision,
                name: None,
                operations: Some(vec![operation]),
            },
        )
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn action(
        &self,
        tool: &str,
        action: &str,
        call: McpToolCall,
    ) -> ServerResult<McpToolResult> {
        let output = match (tool, action) {
            ("execute", "draft.change") => return Ok(self.change_draft(parse(call)?).await),
            ("execute", "draft.save") => return Ok(self.save_draft(parse(call)?).await),
            ("destroy", "draft.discard") => self.discard_draft(&parse(call)?).await,
            ("query", "model.look") => {
                action_fields(&call, &["model_id", "revision", "saved", "looks"])?;
                return Ok(self.look(parse(call)?).await);
            }
            ("query", "model.measure") => {
                action_fields(&call, &["model_id", "revision", "saved", "measures"])?;
                return Ok(self.look(parse(call)?).await);
            }
            ("query", "model.wait") => return Ok(self.wait_model(parse(call)?).await),
            ("create", "request.create") => self.create_request(parse(call)?).await,
            ("execute", "request.finish") => {
                let input: RequestFinishInput = parse(call)?;
                self.change_request(&input.model_id, &input.request_id, |requests, at| {
                    requests[at].done_at = Some(crate::changes::now());
                    requests[at].reply = input.reply;
                })
                .await
            }
            ("destroy", "request.delete") => {
                let input: RequestIdInput = parse(call)?;
                self.change_request(&input.model_id, &input.request_id, |requests, at| {
                    requests.remove(at);
                })
                .await
            }
            ("destroy", "model.destroy") => {
                let input: ModelDestroyInput = parse(call)?;
                let repository = self.repository.clone();
                let task = tokio::spawn(async move {
                    repository
                        .destroy_model(&input.model_id, &input.expected_revision)
                        .await?;
                    Ok(json!({"model_id":input.model_id,"deleted":true}))
                });
                task.await.unwrap_or(Err(RepositoryError::Unavailable))
            }
            ("create", "model.create") => {
                let input = parse(call)?;
                create_and_schedule(self.repository.clone(), self.renders.clone(), input)
                    .await
                    .map(|model| json!({"uri":model_uri(&model.id),"model":model}))
            }
            ("create", "file.create")
            | ("destroy", "file.destroy")
            | ("execute", "file.rename" | "entrypoint.set" | "dependencies.set") => {
                let fields: &[&str] = match action {
                    "file.create" => &["model_id", "expected_revision", "path", "content"],
                    "file.destroy" | "entrypoint.set" => &["model_id", "expected_revision", "path"],
                    "file.rename" => &["model_id", "expected_revision", "from", "to"],
                    "dependencies.set" => &["model_id", "expected_revision", "requirements"],
                    _ => unreachable!(),
                };
                action_fields(&call, fields)?;
                let input: ProjectActionInput = parse(call)?;
                let operation = input.operation(action)?;
                edit_and_schedule(
                    self.repository.clone(),
                    self.renders.clone(),
                    EditInput {
                        model_id: input.model_id,
                        expected_revision: input.expected_revision,
                        name: None,
                        operations: Some(vec![operation]),
                    },
                )
                .await
                .map(|model| json!({"uri":model_uri(&model.id),"model":model}))
            }
            ("execute", "model.set-name") => {
                let input: NameInput = parse(call)?;
                edit_and_schedule(
                    self.repository.clone(),
                    self.renders.clone(),
                    EditInput {
                        model_id: input.model_id,
                        expected_revision: input.expected_revision,
                        name: Some(input.name),
                        operations: None,
                    },
                )
                .await
                .map(|model| json!({"model":model}))
            }
            ("execute", "model.release.publish") => {
                publish_and_rollout(self.repository.clone(), self.renders.clone(), parse(call)?)
                    .await
            }
            ("execute", "model.render.retry") => {
                retry_and_schedule(self.repository.clone(), self.renders.clone(), parse(call)?)
                    .await
                    .map(|model| json!({"model":model}))
            }
            ("create", "view.create") | ("execute", "view.update") => {
                if tool == "create" {
                    action_fields(&call, &["model_id", "view"])?;
                }
                let input: PutViewInput = parse(call)?;
                let valid = if tool == "create" {
                    input.view.id.is_empty() && input.expected_etag.is_none()
                } else {
                    !input.view.id.is_empty() && input.expected_etag.is_some()
                };
                if !valid {
                    return Err(ServerError::invalid_params(
                        "creation and guarded update are distinct",
                    ));
                }
                self.repository.put_view(&input.model_id,input.view.into_draft(),input.expected_etag.as_deref()).await.map(|view| json!({"uri":format!("{}/views/{}",model_uri(&input.model_id),view.id),"view":view}))
            }
            ("destroy", "view.destroy") => {
                let input: DeleteViewInput = parse(call)?;
                self.repository
                    .delete_view(&input.model_id, &input.view_id, &input.expected_etag)
                    .await
                    .map(|()| json!({"deleted":true}))
            }
            ("execute", "view.set-default") => {
                let input: ViewIdInput = parse(call)?;
                self.repository
                    .set_default_view(&input.model_id, &input.view_id)
                    .await
                    .map(|model| json!({"model":model}))
            }
            ("query", "model.glob") => {
                let input: ModelGlobInput = parse(call)?;
                workspace::model_glob(
                    &self.repository,
                    &input.model_id,
                    &input.pattern,
                    input.revision.as_deref(),
                )
                .await
            }
            ("query", "model.grep") => workspace::model_grep(&self.repository, &parse(call)?).await,
            ("query", "model.print") => {
                let input: PrintInput = parse(call)?;
                self.prints
                    .issue(
                        &self.repository,
                        &input.model_id,
                        &input.revision,
                        input.output_id.as_deref(),
                    )
                    .await
            }
            ("query", "view.render") => {
                let input: ViewIdInput = parse(call)?;
                return Ok(
                    match inspect_view(
                        &self.repository,
                        &self.visual,
                        &input.model_id,
                        &input.view_id,
                    )
                    .await
                    {
                        Ok(image) => image,
                        Err(error) => tool_error(error),
                    },
                );
            }
            _ => return Err(ServerError::invalid_params("unknown action for tool")),
        };
        Ok(match output {
            Ok(value) => result(value),
            Err(error) => tool_error(error),
        })
    }
}

impl FaktoryMcp {
    async fn create_request(&self, input: RequestInput) -> Result<Value, RepositoryError> {
        let text = input.text.trim().to_owned();
        if text.is_empty()
            || text.chars().count() > 2_000
            || input
                .part
                .as_ref()
                .is_some_and(|part| part.is_empty() || part.len() > 200)
        {
            return Err(RepositoryError::Invalid);
        }
        validate_model_id(&input.model_id)?;
        if !self.work_exists(&input.model_id).await {
            self.repository.get_model(&input.model_id).await?;
        }
        let request = ModelRequest {
            id: uuid::Uuid::new_v4().to_string(),
            text,
            part: input.part,
            at: crate::changes::now(),
            done_at: None,
            reply: None,
        };
        let value = json!({"model_id":input.model_id,"request":request});
        self.repository
            .change_requests(&input.model_id, |requests| {
                requests.push(request);
                Ok(())
            })
            .await?;
        Ok(value)
    }

    async fn change_request(
        &self,
        model_id: &str,
        request_id: &str,
        change: impl FnOnce(&mut Vec<ModelRequest>, usize) + Send,
    ) -> Result<Value, RepositoryError> {
        self.repository
            .change_requests(model_id, |requests| {
                let at = requests
                    .iter()
                    .position(|request| request.id == request_id)
                    .ok_or(RepositoryError::NotFound)?;
                change(requests, at);
                Ok(json!({"model_id":model_id,"requests":requests}))
            })
            .await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestInput {
    model_id: String,
    text: String,
    part: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestIdInput {
    model_id: String,
    request_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestFinishInput {
    model_id: String,
    request_id: String,
    reply: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrintInput {
    model_id: String,
    revision: String,
    #[serde(default, deserialize_with = "present_output")]
    output_id: Option<String>,
}

fn present_output<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TextEditInput {
    uri: String,
    expected_revision: String,
    edits: Vec<TextEdit>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum TextEdit {
    Replace {
        old_text: String,
        new_text: String,
    },
    Insert {
        text: String,
        placement: Placement,
        #[serde(default, deserialize_with = "optional_string")]
        anchor: Option<String>,
    },
}

fn optional_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Placement {
    Start,
    End,
    Before,
    After,
}

fn unique_match(text: &str, needle: &str) -> Result<usize, RepositoryError> {
    if needle.is_empty() {
        return Err(RepositoryError::Invalid);
    }
    let mut positions = text
        .as_bytes()
        .windows(needle.len())
        .enumerate()
        .filter_map(|(index, value)| (value == needle.as_bytes()).then_some(index));
    let position = positions.next().ok_or(RepositoryError::Invalid)?;
    if positions.next().is_some() {
        return Err(RepositoryError::Invalid);
    }
    Ok(position)
}

fn apply_edits(old: &str, edits: &[TextEdit]) -> Result<String, RepositoryError> {
    if edits.is_empty() || edits.len() > 256 {
        return Err(RepositoryError::Invalid);
    }
    let mut value = old.to_owned();
    for edit in edits {
        match edit {
            TextEdit::Replace { old_text, new_text } => {
                let position = unique_match(&value, old_text)?;
                if old_text == new_text {
                    return Err(RepositoryError::Invalid);
                }
                value.replace_range(position..position + old_text.len(), new_text);
            }
            TextEdit::Insert {
                text,
                placement,
                anchor,
            } => {
                if text.is_empty() {
                    return Err(RepositoryError::Invalid);
                }
                let position = match placement {
                    Placement::Start | Placement::End => {
                        if anchor.is_some() {
                            return Err(RepositoryError::Invalid);
                        }
                        if matches!(placement, Placement::Start) {
                            0
                        } else {
                            value.len()
                        }
                    }
                    Placement::Before | Placement::After => {
                        let anchor = anchor.as_deref().ok_or(RepositoryError::Invalid)?;
                        let position = unique_match(&value, anchor)?;
                        position
                            + if matches!(placement, Placement::After) {
                                anchor.len()
                            } else {
                                0
                            }
                    }
                };
                value.insert_str(position, text);
            }
        }
        if value.len() > MAX_PROJECT_FILE_BYTES {
            return Err(RepositoryError::Invalid);
        }
    }
    if value == old {
        return Err(RepositoryError::Invalid);
    }
    Ok(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameInput {
    model_id: String,
    expected_revision: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelDestroyInput {
    model_id: String,
    expected_revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectActionInput {
    model_id: String,
    expected_revision: String,
    path: Option<String>,
    content: Option<String>,
    from: Option<String>,
    to: Option<String>,
    requirements: Option<Vec<DirectRequirement>>,
}

fn action_fields(call: &McpToolCall, allowed: &[&str]) -> ServerResult<()> {
    let object = call
        .arguments
        .as_object()
        .ok_or_else(|| ServerError::invalid_params("invalid arguments"))?;
    if object
        .keys()
        .any(|field| !allowed.contains(&field.as_str()))
    {
        return Err(ServerError::invalid_params("unknown action argument"));
    }
    Ok(())
}

impl ProjectActionInput {
    fn operation(&self, action: &str) -> ServerResult<ProjectOperation> {
        let required = |value: &Option<String>| {
            value
                .clone()
                .ok_or_else(|| ServerError::invalid_params("missing action argument"))
        };
        let valid = match action {
            "file.create" => {
                self.path.is_some()
                    && self.content.is_some()
                    && self.from.is_none()
                    && self.to.is_none()
                    && self.requirements.is_none()
            }
            "file.destroy" | "entrypoint.set" => {
                self.path.is_some()
                    && self.content.is_none()
                    && self.from.is_none()
                    && self.to.is_none()
                    && self.requirements.is_none()
            }
            "file.rename" => {
                self.path.is_none()
                    && self.content.is_none()
                    && self.from.is_some()
                    && self.to.is_some()
                    && self.requirements.is_none()
            }
            "dependencies.set" => {
                self.path.is_none()
                    && self.content.is_none()
                    && self.from.is_none()
                    && self.to.is_none()
                    && self.requirements.is_some()
            }
            _ => false,
        };
        if !valid {
            return Err(ServerError::invalid_params("invalid action arguments"));
        }
        Ok(match action {
            "file.create" => ProjectOperation::FileAdd {
                path: required(&self.path)?,
                content: required(&self.content)?,
            },
            "file.destroy" => ProjectOperation::FileDelete {
                path: required(&self.path)?,
            },
            "file.rename" => ProjectOperation::FileRename {
                from: required(&self.from)?,
                to: required(&self.to)?,
            },
            "entrypoint.set" => ProjectOperation::EntrypointSet {
                path: required(&self.path)?,
            },
            "dependencies.set" => ProjectOperation::DependenciesSet {
                requirements: self.requirements.clone().expect("validated requirements"),
            },
            _ => unreachable!("validated action"),
        })
    }
}

fn variant(action: &str, schema: Value) -> Value {
    object(
        json!({"action":{"const":action},"input":schema}),
        &["action", "input"],
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionInput {
    action: String,
    input: Value,
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

fn project_action_schema(action: &str) -> Value {
    let mut properties = json!({"model_id":model_id_property(),"expected_revision":revision_schema("Exact desired project revision.")});
    let mut required = vec!["model_id", "expected_revision"];
    match action {
        "file.create" => {
            properties["path"] = project_path_schema();
            properties["content"] = json!({"type":"string"});
            required.extend(["path", "content"]);
        }
        "file.destroy" | "entrypoint.set" => {
            properties["path"] = project_path_schema();
            required.push("path");
        }
        "file.rename" => {
            properties["from"] = project_path_schema();
            properties["to"] = project_path_schema();
            required.extend(["from", "to"]);
        }
        "dependencies.set" => {
            properties["requirements"] =
                json!({"type":"array","maxItems":64,"items":dependency_schema()});
            required.push("requirements");
        }
        _ => unreachable!(),
    }
    variant(action, object(properties, &required))
}

#[allow(clippy::too_many_lines)]
pub(super) fn definitions() -> Vec<McpToolDefinition> {
    let view = json!({"type":"object","properties":{
        "id":{"type":"string","default":""},"name":{"type":"string"},
        "target":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"number"}},
        "rotation":{"type":"array","minItems":4,"maxItems":4,"items":{"type":"number"}},
        "projection":{"enum":["PERSPECTIVE","ORTHOGRAPHIC"]},
        "distance":{"type":"number"},"field_of_view_degrees":{"type":"number"},"orthographic_scale":{"type":"number"}
    },"required":["name","target","rotation","projection","distance","field_of_view_degrees","orthographic_scale"],"additionalProperties":false});
    let mut create_view = view.clone();
    create_view["properties"]["id"] = json!({"const":""});
    let mut update_view = view;
    update_view["properties"]["id"] = json!({"type":"string","minLength":1,"maxLength":64});
    update_view["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("id"));
    let view_create = variant(
        "view.create",
        object(
            json!({"model_id":model_id_property(),"view":create_view}),
            &["model_id", "view"],
        ),
    );
    let view_update = variant(
        "view.update",
        object(
            json!({"model_id":model_id_property(),"view":update_view,"expected_etag":{"type":"string","minLength":1}}),
            &["model_id", "view", "expected_etag"],
        ),
    );
    let view_id = object(
        json!({"model_id":model_id_property(),"view_id":{"type":"string","minLength":1,"maxLength":64}}),
        &["model_id", "view_id"],
    );
    let mut view_destroy = view_id.clone();
    view_destroy["properties"]["expected_etag"] = json!({"type":"string","minLength":1});
    view_destroy["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("expected_etag"));
    let edit = object(
        json!({
            "uri":{"type":"string","description":"Canonical desired file or hints URI; generated AGENTS.md and immutable files are protected."},
            "expected_revision":revision_schema("Exact desired project revision guarding the whole atomic edit."),
            "edits":{"type":"array","minItems":1,"maxItems":256,"items":{"oneOf":[
                object(json!({"operation":{"const":"replace"},"old_text":{"type":"string","minLength":1},"new_text":{"type":"string"}}),&["operation","old_text","new_text"]),
                object(json!({"operation":{"const":"insert"},"text":{"type":"string","minLength":1},"placement":{"enum":["start","end"]}}),&["operation","text","placement"]),
                object(json!({"operation":{"const":"insert"},"text":{"type":"string","minLength":1},"placement":{"enum":["before","after"]},"anchor":{"type":"string","minLength":1}}),&["operation","text","placement","anchor"])
            ]}}
        }),
        &["uri", "expected_revision", "edits"],
    );
    let model_only = object(json!({"model_id":model_id_property()}), &["model_id"]);
    let request_id = json!({"type":"string","minLength":1,"maxLength":64});
    let mut tools = vec![
        definition(
            "create",
            "Create a new model, caller file, generated-ID saved view, or change request; never upsert.",
            false,
            json!({"type":"object","oneOf":[variant("request.create",object(json!({
                    "model_id":model_id_property(),
                    "text":{"type":"string","minLength":1,"maxLength":2000},
                    "part":{"type":"string","minLength":1,"maxLength":200,"description":"Optional output or output/part the change is about."}
                }),&["model_id","text"])),variant("model.create",model_create_definition().input_schema),project_action_schema("file.create"),view_create]}),
        ),
        definition(
            "edit",
            "Apply 1-256 ordered atomic text edits. Matches including overlaps must be unique; no-op edits are rejected. One source commit schedules one render.",
            false,
            edit,
        ),
        definition(
            "destroy",
            "Guarded removal of an existing caller file, saved view, or unpublished model. Model releases cannot be deleted.",
            false,
            json!({"type":"object","oneOf":[variant("draft.discard",model_only),variant("request.delete",object(json!({"model_id":model_id_property(),"request_id":request_id}),&["model_id","request_id"])),project_action_schema("file.destroy"),variant("view.destroy",view_destroy),variant("model.destroy",object(json!({"model_id":model_id_property(),"expected_revision":revision_schema("Exact desired project revision.")}),&["model_id","expected_revision"]))]}),
        ),
        definition(
            "execute",
            "Change non-text project settings, saved views, retry rendering, or publish an immutable release.",
            false,
            json!({"type":"object","oneOf":[
                variant("draft.change",draft_change_schema()),
                variant("draft.save",object(json!({
                    "model_id":model_id_property(),
                    "name":{"type":"string","minLength":1,"description":"Display name for a new or renamed model."},
                    "expected_revision":revision_schema("Only after a conflict: the current saved revision this draft should replace."),
                    "wait_seconds":wait_schema()
                }),&["model_id"])),
                variant("request.finish",object(json!({
                    "model_id":model_id_property(),"request_id":request_id,
                    "reply":{"type":"string","maxLength":2000}
                }),&["model_id","request_id"])),
                variant("model.set-name",object(json!({"model_id":model_id_property(),"expected_revision":revision_schema("Exact desired revision."),"name":{"type":"string","minLength":1}}),&["model_id","expected_revision","name"])),
                project_action_schema("file.rename"),project_action_schema("entrypoint.set"),project_action_schema("dependencies.set"),
                view_update,variant("view.set-default",view_id.clone()),variant("model.render.retry",model_retry_definition().input_schema),variant("model.release.publish",model_release_publish_definition().input_schema)
            ]}),
        ),
        definition(
            "query",
            "Search, render a saved view, or request a five-minute print link. Omit output_id for a ZIP of all printable outputs.",
            true,
            json!({"type":"object","oneOf":[
                variant("model.look",inspect_schema("looks",&looks_schema())),
                variant("model.measure",inspect_schema("measures",&measures_schema())),
                variant("model.wait",object(json!({"model_id":model_id_property(),"wait_seconds":wait_schema()}),&["model_id"])),
                variant("model.glob",model_glob_definition().input_schema),variant("model.grep",model_grep_definition().input_schema),variant("view.render",view_id),
                variant("model.print",object(json!({"model_id":model_id_property(),"revision":revision_schema("Exact current successful revision."),"output_id":model_id_property()}),&["model_id","revision"]))
            ]}),
        ),
    ];
    let single = tools
        .iter()
        .flat_map(|tool| tool.input_schema["oneOf"].as_array().into_iter().flatten())
        .map(|variant| {
            let name = variant["properties"]["action"]["const"]
                .as_str()
                .expect("static action name");
            let (group, _, description) = ACTIONS
                .iter()
                .find(|(_, action, _)| *action == name)
                .expect("described action");
            let mut tool = definition(
                name,
                description,
                *group == "query",
                variant["properties"]["input"].clone(),
            );
            tool.annotations.as_mut().expect("static annotations")["destructiveHint"] =
                json!(*group == "destroy" || name == "model.release.publish");
            tool
        })
        .collect::<Vec<_>>();
    tools.extend(single);
    tools
}

fn wait_schema() -> Value {
    json!({"type":"integer","minimum":0,"maximum":280,"default":150,"description":"How long to wait before returning while it is still building."})
}

fn cut_schema() -> Value {
    json!({
        "type":"object","description":"Slice the model open at one plane, in millimetres. keep below removes everything past the plane.",
        "properties":{"axis":{"enum":["x","y","z"]},"at":{"type":"number"},"keep":{"enum":["below","above"],"default":"below"}},
        "required":["axis","at"],"additionalProperties":false
    })
}

fn looks_schema() -> Value {
    let paths = json!({"type":"array","maxItems":128,"items":{"type":"string"}});
    json!({
        "type":"array","maxItems":8,
        "description":"Pictures to take. Defaults per look: the primary output, shaded, from angle iso. Outputs are named output, and parts inside an assembly output/part.",
        "items":{
            "type":"object","properties":{
                "output":{"type":"string","description":"One output, or a part as output/part."},
                "targets":paths,"hide":paths,
                "angle":{"enum":["iso","iso-back","iso-left","iso-below","front","back","left","right","top","bottom"]},
                "azimuth":{"type":"number","description":"Degrees around the model instead of angle: 0 front, 90 right, 180 back."},
                "elevation":{"type":"number","minimum":-90,"maximum":90},
                "cut":cut_schema(),
                "style":{"enum":["shaded","lines","drawing"],"description":"drawing shows the output's declared dimensioned drawing."},
                "sheet":{"type":"integer","minimum":1,"maximum":8,"description":"Show this instruction sheet page instead."}
            },"additionalProperties":false
        }
    })
}

fn measures_schema() -> Value {
    json!({
        "type":"array","maxItems":32,
        "description":"Measurements in millimetres. size of a; between a and b gives distance, nearest points, box gaps and overlap; clashes finds overlapping parts in assembly a; section gives the cut area of a at a plane.",
        "items":{
            "type":"object","properties":{
                "kind":{"enum":["size","between","clashes","section"]},
                "a":{"type":"string","description":"Output, or part as output/part."},
                "b":{"type":"string"},
                "axis":{"enum":["x","y","z"]},"at":{"type":"number"}
            },"required":["a"],"additionalProperties":false
        }
    })
}

fn inspect_schema(name: &str, items: &Value) -> Value {
    let mut items = items.clone();
    items["minItems"] = json!(1);
    let mut schema = object(
        json!({
            "model_id":model_id_property(),
            "revision":revision_schema("Optional exact revision to use."),
            "saved":{"type":"boolean","default":false,"description":"Use the saved model even when a draft is open."}
        }),
        &["model_id", name],
    );
    schema["properties"][name] = items;
    schema
}

fn draft_change_schema() -> Value {
    object(
        json!({
            "model_id":model_id_property(),
            "note":{"type":"string","maxLength":200,"description":"A few plain words for the person watching, such as: Lid now clears the fan."},
            "name":{"type":"string","minLength":1,"description":"Display name, limited to 200 UTF-8 bytes."},
            "files":{"type":"array","maxItems":128,"items":project_file_schema(),"description":"Complete files to add or replace."},
            "edits":{"type":"array","maxItems":256,"description":"Exact text replacements, applied in order after files. All apply or none do.","items":object(json!({
                "path":project_path_schema(),
                "old_text":{"type":"string","minLength":1,"description":"Must appear exactly once unless all is set."},
                "new_text":{"type":"string"},
                "all":{"type":"boolean","default":false}
            }),&["path","old_text","new_text"])},
            "rename":{"type":"array","maxItems":64,"items":object(json!({"from":project_path_schema(),"to":project_path_schema()}),&["from","to"]),"description":"Applied before files and edits."},
            "delete":{"type":"array","maxItems":128,"items":project_path_schema(),"description":"Applied last."},
            "entrypoint":project_path_schema(),
            "requirements":{"type":"array","maxItems":64,"items":dependency_schema()},
            "hints":{"type":"string","description":"Replaces the model's own notes for the next author."},
            "looks":looks_schema(),
            "measures":measures_schema(),
            "save":{"type":"boolean","default":false,"description":"Save as the model's next revision if it builds."},
            "restart":{"type":"boolean","default":false,"description":"Drop the open draft and begin again from the saved model."},
            "wait_seconds":wait_schema()
        }),
        &["model_id"],
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::{named_view, rendered_output, valid_projection_png};
    use super::*;
    use crate::{
        render::RenderConfig,
        storage::{InMemoryObjectStore, ObjectStore as _, PutCondition},
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use bytes::Bytes;
    use std::time::Duration;
    use tower::ServiceExt as _;

    fn render_config() -> RenderConfig {
        RenderConfig {
            command: vec!["unused".to_owned()],
            queue_capacity: 32,
            concurrency: 1,
            timeout: Duration::from_secs(1),
            max_output_bytes: 1024,
        }
    }

    fn server(repository: &Repository) -> FaktoryMcp {
        let renders = RenderQueue::start(repository.clone(), render_config()).unwrap();
        FaktoryMcp::new(repository.clone(), renders, "https://example.org").unwrap()
    }

    async fn print_fixture() -> (FaktoryMcp, String, Bytes) {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"alpha")
            .await
            .unwrap();
        let revision = model.desired_source_revision;
        let mut rendered = rendered_output(valid_projection_png());
        for id in ["left", "right", "hidden"] {
            let mut part = rendered.outputs[0].clone();
            part.summary.primary = false;
            part.summary.output_id = id.into();
            part.summary.printable = Some(id != "hidden");
            part.shaded = None;
            rendered.outputs.push(part);
        }
        rendered.manifest = crate::model::OutputManifest {
            format: crate::model::OutputManifest::FORMAT.into(),
            outputs: rendered.outputs.iter().map(|o| o.summary.clone()).collect(),
        }
        .canonical_bytes()
        .unwrap();
        repository
            .complete_render("part", &revision, rendered)
            .await
            .unwrap();
        let mut data = vec![0; 134];
        data[80..84].copy_from_slice(&1_u32.to_le_bytes());
        let data = Bytes::from(data);
        for id in ["left", "right"] {
            repository
                .cache_stl("part", &revision, id, data.clone())
                .await
                .unwrap();
        }
        (server(&repository), revision, data)
    }

    #[tokio::test]
    async fn print_query_limits_active_downloads_and_rejects_null_selection() {
        let (server, revision, _) = print_fixture().await;
        let router = server.print_router(crate::render::StlCoordinator::new(
            server.repository.clone(),
            render_config(),
            &server.renders,
        ));
        let query = |output_id: Value| {
            rpc(
                &server,
                "tools/call",
                json!({"name":"query","arguments":{"action":"model.print","input":{"model_id":"part","revision":revision,"output_id":output_id}}}),
            )
        };
        assert!(query(Value::Null).await["error"].is_object());
        assert_eq!(query(json!("hidden")).await["result"]["isError"], true);
        let response = query(json!("right")).await;
        let link = &response["result"]["structuredContent"];
        assert_eq!(link["filename"], "part-right.stl");
        let fetch = || {
            router.clone().oneshot(
                Request::builder()
                    .uri(link["url"].as_str().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let first = fetch().await.unwrap();
        let second = fetch().await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(second.status(), StatusCode::OK);
        assert_eq!(
            fetch().await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(first);
        assert_eq!(fetch().await.unwrap().status(), StatusCode::OK);
    }

    async fn check_save_page(router: axum::Router, url: &str) {
        let fetch = |uri: &str| {
            router
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        };
        let save = url.replace("/print?", "/print/save?");
        let page = fetch(&save).await.unwrap();
        assert_eq!(page.headers()["referrer-policy"], "no-referrer");
        let html = to_bytes(page.into_body(), 4096).await.unwrap();
        assert!(
            std::str::from_utf8(&html)
                .unwrap()
                .contains(url.trim_start_matches("https://example.org"))
        );
        assert_eq!(
            fetch(&format!("{save}x")).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn signed_print_resources_and_query_scope_stl_and_zip_to_current_printable_outputs() {
        use std::io::{Cursor, Read as _};
        let (server, revision, data) = print_fixture().await;
        let router = server.print_router(crate::render::StlCoordinator::new(
            server.repository.clone(),
            render_config(),
            &server.renders,
        ));
        let fetch = |url: &str| {
            router.clone().oneshot(
                Request::builder()
                    .uri(url)
                    .header("cookie", "session=unused")
                    .header("authorization", "Bearer unused")
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let read = |uri: Value| rpc(&server, "resources/read", json!({"uri":uri}));
        let decode = |v: Value| {
            serde_json::from_str::<Value>(v["result"]["contents"][0]["text"].as_str().unwrap())
                .unwrap()
        };
        let index = decode(read(json!("faktory://models/part")).await);
        let base = format!("faktory://models/part/revisions/{revision}");
        assert_eq!(
            index["print_outputs"],
            json!([
                {"output_id":"left","uri":format!("{base}/outputs/left/print")},
                {"output_id":"right","uri":format!("{base}/outputs/right/print")}
            ])
        );
        for id in ["primary", "hidden", "absent"] {
            assert!(read(json!(format!("{base}/outputs/{id}/print"))).await["error"].is_object());
        }
        let single = decode(read(index["print_outputs"][0]["uri"].clone()).await);
        assert_eq!(single["filename"], "part-left.stl");
        let url = single["url"].as_str().unwrap();
        assert!(url.starts_with("https://example.org/print?token="));
        check_save_page(router.clone(), url).await;
        let stl = fetch(url).await.unwrap();
        assert_eq!(stl.headers()["content-type"], "model/stl");
        assert_eq!(to_bytes(stl.into_body(), 1024).await.unwrap(), data);
        for bad in ["/print".to_owned(), format!("{url}x")] {
            assert_eq!(fetch(&bad).await.unwrap().status(), StatusCode::FORBIDDEN);
        }
        let set = decode(read(index["print_set_uri"].clone()).await);
        let query = rpc(&server,"tools/call",json!({"name":"query","arguments":{"action":"model.print","input":{"model_id":"part","revision":revision}}})).await;
        assert_eq!(
            query["result"]["structuredContent"]["filename"],
            "part-print-set.zip"
        );
        let zip = fetch(set["url"].as_str().unwrap()).await.unwrap();
        assert_eq!(zip.headers()["content-type"], "application/zip");
        assert_eq!(zip.headers()["cache-control"], "private, no-store");
        let mut archive =
            zip::ZipArchive::new(Cursor::new(to_bytes(zip.into_body(), 2048).await.unwrap()))
                .unwrap();
        assert_eq!(archive.len(), 2);
        for name in ["part-left.stl", "part-right.stl"] {
            let mut bytes = vec![];
            archive
                .by_name(name)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(bytes, data);
        }
        replace_print_model(&server, &revision).await;
        assert_eq!(fetch(url).await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(
            fetch(set["url"].as_str().unwrap()).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert!(read(index["print_set_uri"].clone()).await["error"].is_object());
        let old = decode(read(json!("faktory://models/part")).await);
        assert_eq!(old["print_outputs"], json!([]));
        assert!(old["print_set_uri"].is_null());
    }

    async fn replace_print_model(server: &FaktoryMcp, revision: &str) {
        let next = server
            .repository
            .edit_model(
                "part",
                revision,
                None,
                Some(&[crate::model::SourcePatch {
                    old: "alpha".into(),
                    new: "beta".into(),
                }]),
            )
            .await
            .unwrap()
            .record;
        server
            .repository
            .complete_render(
                "part",
                &next.desired_source_revision,
                rendered_output(valid_projection_png()),
            )
            .await
            .unwrap();
    }

    async fn rpc(server: &FaktoryMcp, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"test","version":"1"}});
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", method);
        if let Some(name) = params["name"].as_str().or_else(|| params["uri"].as_str()) {
            request = request.header("mcp-name", name);
        }
        let request = request
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string(),
            ))
            .unwrap();
        let response = server.clone().router().oneshot(request).await.unwrap();
        assert!([StatusCode::OK, StatusCode::BAD_REQUEST].contains(&response.status()));
        let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        serde_json::from_str(
            text.strip_prefix("data: ")
                .and_then(|value| value.strip_suffix("\n\n"))
                .unwrap_or(text),
        )
        .unwrap()
    }

    fn edits(value: Value) -> Vec<TextEdit> {
        serde_json::from_value(value).unwrap()
    }

    #[allow(clippy::too_many_lines)]
    async fn assert_historical_noops_do_not_commit_or_submit(
        repository: &Repository,
        store: &InMemoryObjectStore,
        server: &FaktoryMcp,
        historical: &crate::model::project::ProjectBundle,
    ) {
        use crate::model::{model_key, project::project_key};
        let before = repository.get_model("legacy").await.unwrap().record;
        let revision = &before.desired_source_revision;
        let model_object = store.get(&model_key("legacy")).await.unwrap();
        let project_object = store.get(&project_key("legacy", revision)).await.unwrap();
        let inventory = store.list("").await.unwrap();
        let arguments = [
            (
                "edit",
                json!({"uri":"faktory://models/legacy/hints","expected_revision":revision,"edits":[{"operation":"insert","text":"\n","placement":"end"}]}),
            ),
            (
                "edit",
                json!({"uri":"faktory://models/legacy/hints","expected_revision":revision,"edits":[{"operation":"replace","old_text":"Legacy hints","new_text":"\u{feff}Legacy hints\r\n"}]}),
            ),
            (
                "edit",
                json!({"uri":"faktory://models/legacy/files/main.py","expected_revision":revision,"edits":[{"operation":"replace","old_text":"result = 1","new_text":"\u{feff}result = 1"}]}),
            ),
            (
                "execute",
                json!({"action":"entrypoint.set","input":{"model_id":"legacy","expected_revision":revision,"path":"main.py"}}),
            ),
            (
                "execute",
                json!({"action":"dependencies.set","input":{"model_id":"legacy","expected_revision":revision,"requirements":historical.requirements}}),
            ),
        ];
        // Canonical validation still follows existing admission: a no-op may reserve capacity,
        // but its failed spawned commit must release the reservation without submitting a job.
        let mut reservations = Vec::new();
        for _ in 0..32 {
            reservations.push(server.renders.reserve().await.unwrap());
        }
        for (index, (name, arguments)) in arguments.into_iter().enumerate() {
            let task_server = server.clone();
            let mut request = tokio::spawn(async move {
                rpc(
                    &task_server,
                    "tools/call",
                    json!({"name":name,"arguments":arguments}),
                )
                .await
            });
            if index == 0 {
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), &mut request)
                        .await
                        .is_err()
                );
                drop(reservations.pop());
            }
            let response = tokio::time::timeout(Duration::from_secs(1), request)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response["result"]["isError"], true);
            assert_eq!(repository.get_model("legacy").await.unwrap().record, before);
            let retained_model = store.get(&model_key("legacy")).await.unwrap();
            assert_eq!(retained_model.bytes, model_object.bytes);
            assert_eq!(retained_model.etag, model_object.etag);
            let retained_project = store.get(&project_key("legacy", revision)).await.unwrap();
            assert_eq!(retained_project.bytes, project_object.bytes);
            assert_eq!(retained_project.etag, project_object.etag);
            assert_eq!(store.list("").await.unwrap(), inventory);
            let released = tokio::time::timeout(Duration::from_secs(1), server.renders.reserve())
                .await
                .unwrap()
                .unwrap();
            drop(released);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ordered_text_edits_cover_insertions_unique_overlaps_and_noops() {
        let operations = edits(json!([
            {"operation":"insert","text":"first ","placement":"start"},
            {"operation":"replace","old_text":"body","new_text":"middle"},
            {"operation":"insert","text":"!","placement":"after","anchor":"middle"},
            {"operation":"insert","text":"<","placement":"before","anchor":"middle"},
            {"operation":"insert","text":" last","placement":"end"}
        ]));
        assert_eq!(
            apply_edits("body", &operations).unwrap(),
            "first <middle! last"
        );
        assert_eq!(
            apply_edits(
                "",
                &edits(json!([{"operation":"insert","text":"body","placement":"start"}]))
            )
            .unwrap(),
            "body"
        );
        for (old, edit) in [
            (
                "aaa",
                json!({"operation":"replace","old_text":"aa","new_text":"b"}),
            ),
            (
                "aaa",
                json!({"operation":"insert","text":"b","placement":"after","anchor":"aa"}),
            ),
            (
                "a",
                json!({"operation":"replace","old_text":"","new_text":"b"}),
            ),
            (
                "a",
                json!({"operation":"replace","old_text":"a","new_text":"a"}),
            ),
            (
                "a",
                json!({"operation":"insert","text":"","placement":"start"}),
            ),
            (
                "a",
                json!({"operation":"insert","text":"b","placement":"start","anchor":"a"}),
            ),
            (
                "a",
                json!({"operation":"insert","text":"b","placement":"before"}),
            ),
            (
                "a",
                json!({"operation":"insert","text":"b","placement":"before","anchor":""}),
            ),
        ] {
            assert_eq!(
                apply_edits(old, &edits(json!([edit]))),
                Err(RepositoryError::Invalid)
            );
        }
        assert!(
            serde_json::from_value::<TextEdit>(
                json!({"operation":"insert","text":"x","placement":"start","anchor":null})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<TextEdit>(
                json!({"operation":"replace","old_text":"a","new_text":"b","path":"a"})
            )
            .is_err()
        );
        assert_eq!(apply_edits("x", &[]), Err(RepositoryError::Invalid));
        assert_eq!(
            apply_edits(
                "x",
                &vec![
                    TextEdit::Insert {
                        text: "y".to_owned(),
                        placement: Placement::End,
                        anchor: None
                    };
                    257
                ]
            ),
            Err(RepositoryError::Invalid)
        );
        assert_eq!(
            apply_edits(
                "a",
                &edits(
                    json!([{"operation":"replace","old_text":"a","new_text":"b"},{"operation":"replace","old_text":"b","new_text":"a"}])
                )
            ),
            Err(RepositoryError::Invalid)
        );
        assert_eq!(
            apply_edits(
                "a",
                &edits(
                    json!([{"operation":"insert","text":"x".repeat(MAX_PROJECT_FILE_BYTES),"placement":"end"}])
                )
            ),
            Err(RepositoryError::Invalid)
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn drafts_build_in_place_explain_failures_and_save_once() {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let config = crate::render::RenderConfig {
            command: ["uv", "run", "--directory", workspace.to_str().unwrap()]
                .into_iter()
                .chain(["python", "-m", "renderer"])
                .map(str::to_owned)
                .collect(),
            timeout: std::time::Duration::from_secs(60),
            max_output_bytes: 64 * 1024 * 1024,
            ..render_config()
        };
        let renders = RenderQueue::start(repository.clone(), config).unwrap();
        let server = FaktoryMcp::new(repository.clone(), renders, "https://example.org").unwrap();
        let call = async |name: &str, arguments: Value| {
            rpc(
                &server,
                "tools/call",
                json!({"name":name,"arguments":arguments}),
            )
            .await["result"]
                .clone()
        };
        let read = async |uri: &str| {
            rpc(&server, "resources/read", json!({"uri":uri})).await["result"]["contents"][0]
                .clone()
        };

        let built = call(
            "draft.change",
            json!({
                "model_id":"block","name":"Block","note":"Start with a block",
                "files":[{"path":"main.py","content":"import cadquery as cq\nresult = cq.Workplane(\"XY\").box(20, 10, 5)\n"}],
                "looks":[{"angle":"iso","style":"lines"}],
                "measures":[{"kind":"size"}]
            }),
        )
        .await;
        assert_eq!(built["structuredContent"]["state"], "ok", "{built}");
        assert_eq!(built["structuredContent"]["step"], 1);
        assert!(
            built["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "image")
        );
        assert!(repository.list_models().await.unwrap().is_empty());

        let broken = call(
            "draft.change",
            json!({
                "model_id":"block","note":"Round the edges",
                "edits":[{"path":"main.py","old_text":".box(20, 10, 5)","new_text":".box(20, 10, 5).edges().fillet(9)"}],
                "save":true
            }),
        )
        .await;
        assert_eq!(broken["isError"], true, "{broken}");
        let error = &broken["structuredContent"]["error"];
        assert_eq!(
            (&error["file"], &error["line"]),
            (&json!("main.py"), &json!(2))
        );
        assert!(repository.list_models().await.unwrap().is_empty());
        assert_eq!(
            call("draft.save", json!({"model_id":"block"})).await["isError"],
            true
        );

        let missed = call(
            "draft.change",
            json!({"model_id":"block","edits":[{"path":"main.py","old_text":"nope","new_text":""}]}),
        )
        .await;
        assert_eq!(
            missed["structuredContent"]["error"]["code"],
            "edit_not_applied"
        );

        let fixed = call(
            "draft.change",
            json!({
                "model_id":"block",
                "edits":[{"path":"main.py","old_text":"fillet(9)","new_text":"fillet(1)"}],
                "looks":[]
            }),
        )
        .await;
        assert_eq!(fixed["structuredContent"]["state"], "ok", "{fixed}");
        let work: Value = serde_json::from_str(
            read("faktory://models/block/work").await["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            work["steps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|step| step["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["ok", "failed", "ok"]
        );
        let glb = read(work["steps"][2]["models"][0]["uri"].as_str().unwrap()).await;
        assert!(glb["blob"].as_str().unwrap().starts_with("Z2xURg"));
        let look = read(work["steps"][0]["looks"][0]["uri"].as_str().unwrap()).await;
        assert!(look["blob"].as_str().unwrap().starts_with("iVBOR"));
        let file = read("faktory://models/block/work/files/main.py").await;
        assert!(file["text"].as_str().unwrap().contains("fillet(1)"));

        let saved = call("draft.save", json!({"model_id":"block","wait_seconds":0})).await;
        assert_ne!(saved["isError"], true, "{saved}");
        let model = repository.get_model("block").await.unwrap().record;
        assert_eq!(model.name, "Block");
        assert_eq!(model.desired_source_revision, work["steps"][2]["revision"]);

        let asked = call(
            "request.create",
            json!({"model_id":"block","text":"Make it taller","part":"primary"}),
        )
        .await;
        assert_ne!(asked["isError"], true, "{asked}");
        let open: Value = serde_json::from_str(
            read("faktory://models/block/open").await["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(open["requests"][0]["text"], "Make it taller");
        assert_eq!(open["draft"], Value::Null);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn resources_discover_canonical_files_and_reject_aliases() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_project_from_files(
                "part",
                "Part",
                vec![ProjectFile {
                    path: "dir/a #%.py".to_owned(),
                    content: "alpha\nbeta".to_owned(),
                }],
                "dir/a #%.py".to_owned(),
                vec![],
                "",
            )
            .await
            .unwrap();
        let server = server(&repository);
        let resources = rpc(&server, "resources/list", json!({})).await;
        assert_eq!(
            resources["result"]["resources"][0]["uri"],
            "faktory://models"
        );
        let templates = rpc(&server, "resources/templates/list", json!({})).await;
        assert_eq!(
            templates["result"]["resourceTemplates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|template| template["uriTemplate"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "faktory://models/{model_id}",
                "faktory://models/{model_id}/project",
                "faktory://models/{model_id}/open",
                "faktory://models/{model_id}/work",
                "faktory://models/{model_id}/work/files/{path}",
                "faktory://models/{model_id}/work/steps/{step}/outputs/{output_id}/model.glb",
                "faktory://models/{model_id}/work/steps/{step}/looks/{look}",
                "faktory://models/{model_id}/requests",
                "faktory://models/{model_id}/files",
                "faktory://models/{model_id}/files/{path}",
                "faktory://models/{model_id}/revisions/{revision}/files/{path}",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/model.glb",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/print",
                "faktory://models/{model_id}/revisions/{revision}/print-set",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/drawing.svg",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/drawing.png",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions.svg",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions.pdf",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions.png",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions-{page}.svg",
                "faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/instructions-{page}.png",
                "faktory://models/{model_id}/hints",
                "faktory://models/{model_id}/releases",
                "faktory://models/{model_id}/releases/{version}",
                "faktory://models/{model_id}/releases/{version}/outputs",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/model.glb",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/drawing.svg",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/drawing.png",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions.svg",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions.pdf",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions.png",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions-{page}.svg",
                "faktory://models/{model_id}/releases/{version}/outputs/{output_id}/instructions-{page}.png",
                "faktory://models/{model_id}/views",
                "faktory://models/{model_id}/views/{view_id}",
                "faktory://models/{model_id}/views/{view_id}/image",
                "faktory://models/{model_id}/images/{output_id}/{style}/{projection}",
            ]
        );
        assert_eq!(
            rpc(&server, "resources/list", json!({"cursor":"unknown"})).await["error"]["code"],
            -32602
        );
        assert_eq!(
            rpc(
                &server,
                "resources/templates/list",
                json!({"cursor":"unknown"})
            )
            .await["error"]["code"],
            -32602
        );
        let collection = rpc(&server, "resources/read", json!({"uri":"faktory://models"})).await;
        let value: Value = serde_json::from_str(
            collection["result"]["contents"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["models"][0]["uri"], "faktory://models/part");
        let files = rpc(
            &server,
            "resources/read",
            json!({"uri":"faktory://models/part/files"}),
        )
        .await;
        let files: Value =
            serde_json::from_str(files["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        let uri = format!(
            "faktory://models/part/revisions/{}/files/dir%2Fa%20%23%25.py",
            model.desired_source_revision
        );
        assert_eq!(files["files"][1]["uri"], uri);
        let read = rpc(&server, "resources/read", json!({"uri":uri})).await;
        assert_eq!(read["result"]["contents"][0]["mimeType"], "text/plain");
        assert_eq!(read["result"]["contents"][0]["text"], "alpha\nbeta");
        assert_eq!(
            read["result"]["_meta"]["revision"],
            model.desired_source_revision
        );
        for uri in [
            "file:///etc/passwd",
            "faktory://models/part/files/../x",
            "faktory://models/part/files/%41GENTS.md",
            "faktory://models/part/files/AGENTS.md?x",
            "faktory://models/part/files/%2Fetc",
            "faktory://models/part/unknown",
            "faktory://models/missing",
        ] {
            assert_eq!(
                rpc(&server, "resources/read", json!({"uri":uri})).await["error"]["code"],
                -32602
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn guarded_edits_are_atomic_protect_generated_text_and_support_empty_files_and_hints() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let created = repository
            .create_project_from_files(
                "part",
                "Part",
                vec![
                    ProjectFile {
                        path: "main.py".to_owned(),
                        content: "alpha".to_owned(),
                    },
                    ProjectFile {
                        path: "empty.py".to_owned(),
                        content: String::new(),
                    },
                ],
                "main.py".to_owned(),
                vec![],
                "",
            )
            .await
            .unwrap();
        let server = server(&repository);
        let input = |uri: &str, revision: &str, edits: Value| {
            serde_json::from_value::<TextEditInput>(
                json!({"uri":uri,"expected_revision":revision,"edits":edits}),
            )
            .unwrap()
        };
        let operations = json!([{"operation":"replace","old_text":"alpha","new_text":"beta"},{"operation":"replace","old_text":"missing","new_text":"x"}]);
        assert_eq!(
            server
                .edit_text(input(
                    "faktory://models/part/files/main.py",
                    &created.desired_source_revision,
                    operations
                ))
                .await
                .unwrap_err(),
            RepositoryError::Invalid
        );
        assert_eq!(
            repository
                .get_model("part")
                .await
                .unwrap()
                .record
                .desired_source_revision,
            created.desired_source_revision
        );
        for uri in [
            "faktory://models/part/files/AGENTS.md",
            &format!(
                "faktory://models/part/revisions/{}/files/main.py",
                created.desired_source_revision
            ),
        ] {
            assert_eq!(
                server
                    .edit_text(input(
                        uri,
                        &created.desired_source_revision,
                        json!([{"operation":"insert","text":"x","placement":"end"}])
                    ))
                    .await
                    .unwrap_err(),
                RepositoryError::Invalid
            );
        }
        let updated = server
            .edit_text(input(
                "faktory://models/part/files/empty.py",
                &created.desired_source_revision,
                json!([{"operation":"insert","text":"\u{feff}body\r\n","placement":"start"}]),
            ))
            .await
            .unwrap();
        assert_ne!(
            updated.desired_source_revision,
            created.desired_source_revision
        );
        let project = repository
            .get_project("part", &updated.desired_source_revision)
            .await
            .unwrap();
        assert_eq!(
            project
                .caller_files()
                .iter()
                .find(|file| file.path == "empty.py")
                .unwrap()
                .content,
            "body\n"
        );
        assert_eq!(
            server
                .edit_text(input(
                    "faktory://models/part/hints",
                    &created.desired_source_revision,
                    json!([{"operation":"insert","text":"Keep parametric.","placement":"start"}])
                ))
                .await
                .unwrap_err(),
            RepositoryError::Conflict
        );
        let updated = server
            .edit_text(input(
                "faktory://models/part/hints",
                &updated.desired_source_revision,
                json!([{"operation":"insert","text":"Keep parametric.","placement":"start"}]),
            ))
            .await
            .unwrap();
        let project = repository
            .get_project("part", &updated.desired_source_revision)
            .await
            .unwrap();
        assert_eq!(project.hints().unwrap(), "Keep parametric.");
        assert!(
            project
                .agents_md()
                .unwrap()
                .contains("# Dependency Guidance")
        );
        assert_eq!(
            server
                .edit_text(input(
                    "faktory://models/part/hints",
                    &updated.desired_source_revision,
                    json!([{"operation":"insert","text":"\n# Spoof","placement":"end"}])
                ))
                .await
                .unwrap_err(),
            RepositoryError::Invalid
        );
    }

    const FIRST_PAGE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="1600"><rect width="1200" height="1600" fill="#041328"/></svg>"##;
    const SECOND_PAGE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="1600"><rect width="1200" height="1600" fill="#19334e"/></svg>"##;

    async fn assert_pdf(server: &FaktoryMcp, index: &Value, base: &str) {
        let uri = format!("{base}/primary/instructions.pdf");
        assert_eq!(
            index["instruction_pdf"],
            json!({"output_id":"primary","uri":uri,"mimeType":PDF_MIME})
        );
        let response = rpc(server, "resources/read", json!({"uri":uri})).await;
        let item = &response["result"]["contents"][0];
        assert_eq!(item["uri"], uri);
        assert_eq!(item["mimeType"], PDF_MIME);
        assert!(
            BASE64
                .decode(item["blob"].as_str().unwrap())
                .unwrap()
                .starts_with(b"%PDF-")
        );
    }

    fn with_drawing() -> crate::model::RenderedOutput {
        let mut rendered = rendered_output(valid_projection_png());
        let output = &mut rendered.outputs[0];
        output.summary.drawing = true;
        output.summary.instructions = true;
        output.summary.instruction_pages = Some(2);
        output.instructions = vec![
            (
                bytes::Bytes::from_static(FIRST_PAGE),
                bytes::Bytes::from_static(b"sheet png"),
            ),
            (
                bytes::Bytes::from_static(SECOND_PAGE),
                bytes::Bytes::from_static(b"second png"),
            ),
        ];
        let svg = bytes::Bytes::from_static(br#"<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="900"><rect width="1200" height="900" fill="navy"/></svg>"#);
        let mut pixels = resvg::tiny_skia::Pixmap::new(1200, 900).unwrap();
        pixels.fill(resvg::tiny_skia::Color::from_rgba8(0, 0, 128, 255));
        output.drawing = Some((svg, pixels.encode_png().unwrap().into()));
        rendered.manifest = crate::model::OutputManifest {
            format: crate::model::OutputManifest::FORMAT.to_owned(),
            outputs: vec![output.summary.clone()],
        }
        .canonical_bytes()
        .unwrap();
        rendered
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn glb_links_and_bytes_follow_the_current_successful_revision() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"alpha")
            .await
            .unwrap();
        let server = server(&repository);
        let base = "faktory://models/part";
        let revision = &model.desired_source_revision;
        let uri = format!("{base}/revisions/{revision}/outputs/primary/model.glb");
        let resource = |uri: &str| json!({"uri":uri});
        let model_value = |response: Value| {
            serde_json::from_str::<Value>(
                response["result"]["contents"][0]["text"].as_str().unwrap(),
            )
            .unwrap()
        };

        let before = rpc(&server, "resources/read", resource(base)).await;
        let before = model_value(before);
        assert_eq!(before["glb_outputs"], json!([]));
        assert_eq!(before["drawing_outputs"], json!([]));
        assert!(before["instruction_pdf"].is_null());
        let missing = rpc(&server, "resources/read", resource(&uri)).await;
        assert_eq!(missing["error"]["code"], -32602);
        let rendered = with_drawing();
        let (svg, png) = rendered.outputs[0].drawing.clone().unwrap();
        let expected = rendered.outputs[0].glb.clone();
        repository
            .complete_render("part", revision, rendered)
            .await
            .unwrap();
        let after = rpc(&server, "resources/read", resource(base)).await;
        let after = model_value(after);
        assert_pdf(
            &server,
            &after,
            &format!("{base}/revisions/{revision}/outputs"),
        )
        .await;
        let sheet = format!("{base}/revisions/{revision}/outputs/primary/instructions.png");
        assert_eq!(after["instruction_outputs"][1]["uri"], sheet);
        assert_eq!(after["instruction_outputs"][3]["page"], 2);
        let second = &after["instruction_outputs"][3]["uri"];
        let response = rpc(&server, "resources/read", json!({"uri":second})).await;
        assert_eq!(
            response["result"]["contents"][0]["blob"],
            BASE64.encode(b"second png")
        );
        for suffix in ["0", "1", "02", "3", "9"] {
            let bad = sheet.replace(".png", &format!("-{suffix}.png"));
            assert!(
                rpc(&server, "resources/read", resource(&bad))
                    .await
                    .get("error")
                    .is_some()
            );
        }
        let read = rpc(&server, "resources/read", resource(&sheet)).await;
        assert_eq!(
            read["result"]["contents"][0]["blob"],
            BASE64.encode(b"sheet png")
        );
        for (i, (file, mime, bytes)) in [
            ("drawing.svg", SVG_MIME, svg),
            ("drawing.png", "image/png", png),
        ]
        .into_iter()
        .enumerate()
        {
            let link = &after["drawing_outputs"][i];
            let target = format!("{base}/revisions/{revision}/outputs/primary/{file}");
            assert_eq!(
                link,
                &json!({"output_id":"primary","uri":target,"mimeType":mime})
            );
            let response = rpc(&server, "resources/read", resource(&target)).await;
            assert_eq!(
                response["result"]["contents"][0],
                json!({"uri":target,"mimeType":mime,"blob":BASE64.encode(bytes)})
            );
        }
        assert_eq!(
            after["glb_outputs"],
            json!([{"output_id":"primary","uri":uri,"mimeType":GLB_MIME}])
        );
        let response = rpc(&server, "resources/read", resource(&uri)).await;
        let content = &response["result"]["contents"][0];
        assert_eq!(content["uri"], uri);
        assert_eq!(content["mimeType"], GLB_MIME);
        let decoded = BASE64.decode(content["blob"].as_str().unwrap()).unwrap();
        assert_eq!(decoded.as_slice(), expected.as_ref());
        for invalid in [
            format!(
                "{base}/revisions/{}/outputs/primary/model.glb",
                "0".repeat(64)
            ),
            format!("{base}/revisions/{revision}/outputs/missing/model.glb"),
            format!("{base}/revisions/{revision}/outputs/missing/instructions.pdf"),
        ] {
            let response = rpc(&server, "resources/read", resource(&invalid)).await;
            assert_eq!(response["error"]["code"], -32602);
        }
    }

    #[tokio::test]
    async fn stored_images_are_binary_resources_and_query_preserves_semantic_images() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"alpha")
            .await
            .unwrap();
        repository
            .complete_render(
                "part",
                &model.desired_source_revision,
                rendered_output(valid_projection_png()),
            )
            .await
            .unwrap();
        let view = repository
            .put_view(
                "part",
                named_view(String::new(), crate::model::Projection::Perspective),
                None,
            )
            .await
            .unwrap();
        let server = server(&repository);
        let image_uri = "faktory://models/part/images/primary/technical/front";
        let read = rpc(&server, "resources/read", json!({"uri":image_uri})).await;
        assert_eq!(read["result"]["contents"][0]["mimeType"], "image/png");
        let decoded = BASE64
            .decode(read["result"]["contents"][0]["blob"].as_str().unwrap())
            .unwrap();
        validate_projection_png(&decoded).unwrap();
        let view_uri = format!("faktory://models/part/views/{}/image", view.id);
        assert_eq!(
            rpc(&server, "resources/read", json!({"uri":view_uri})).await["error"]["code"],
            -32602
        );
        repository
            .complete_view_render(
                "part",
                &ViewRenderIdentity {
                    revision: model.desired_source_revision.clone(),
                    output_id: "primary".to_owned(),
                    view_id: view.id.clone(),
                    view_etag: view.etag.clone(),
                },
                valid_projection_png(),
            )
            .await
            .unwrap();
        let query = rpc(&server,"tools/call",json!({"name":"query","arguments":{"action":"view.render","input":{"model_id":"part","view_id":view.id}}})).await;
        assert_eq!(query["result"]["content"][1]["type"], "image");
        assert_eq!(query["result"]["content"][1]["mimeType"], "image/png");
        repository
            .edit_project(
                "part",
                &model.desired_source_revision,
                None,
                Some(
                    &ProjectEdit::new(vec![ProjectOperation::FileTextSet {
                        path: "source.py".to_owned(),
                        content: "beta".to_owned(),
                    }])
                    .unwrap(),
                ),
            )
            .await
            .unwrap();
        let stale = rpc(&server, "resources/read", json!({"uri":image_uri})).await;
        let metadata: Value =
            serde_json::from_str(stale["result"]["contents"][1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["stale"], true);
        assert_eq!(metadata["rendered_revision"], model.desired_source_revision);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn release_resources_link_exact_immutable_source_and_errors_are_safe() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_project_from_files(
                "part",
                "Part",
                vec![
                    ProjectFile {
                        path: "main.py".to_owned(),
                        content: "result = 1".to_owned(),
                    },
                    ProjectFile {
                        path: "faktory_model/__init__.py".to_owned(),
                        content: "value = 1".to_owned(),
                    },
                ],
                "main.py".to_owned(),
                vec![],
                "",
            )
            .await
            .unwrap();
        let rendered = with_drawing();
        let (svg, png) = rendered.outputs[0].drawing.clone().unwrap();
        let expected = rendered.outputs[0].glb.clone();
        repository
            .complete_render("part", &model.desired_source_revision, rendered)
            .await
            .unwrap();
        repository
            .publish_model_release(
                "part",
                Version::new(1, 0, 0),
                &model.desired_source_revision,
            )
            .await
            .unwrap();
        let server = server(&repository);
        let release = rpc(
            &server,
            "resources/read",
            json!({"uri":"faktory://models/part/releases/1.0.0"}),
        )
        .await;
        let release: Value =
            serde_json::from_str(release["result"]["contents"][0]["text"].as_str().unwrap())
                .unwrap();
        let file = release["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == "faktory_model/__init__.py")
            .unwrap();
        assert!(file.get("content").is_none());
        let read = rpc(&server, "resources/read", json!({"uri":file["uri"]})).await;
        assert_eq!(read["result"]["contents"][0]["text"], "value = 1");
        assert_eq!(
            read["result"]["_meta"]["revision"],
            model.desired_source_revision
        );
        let updated = repository
            .edit_project(
                "part",
                &model.desired_source_revision,
                None,
                Some(
                    &ProjectEdit::new(vec![ProjectOperation::FileTextSet {
                        path: "main.py".to_owned(),
                        content: "result = 2".to_owned(),
                    }])
                    .unwrap(),
                ),
            )
            .await
            .unwrap();
        let updated_revision = &updated.record.desired_source_revision;
        assert_ne!(updated_revision, &model.desired_source_revision);
        repository
            .complete_render(
                "part",
                updated_revision,
                rendered_output(valid_projection_png()),
            )
            .await
            .unwrap();
        let index = "faktory://models/part/releases/1.0.0/outputs";
        let uri = format!("{index}/primary/model.glb");
        let response = rpc(&server, "resources/read", json!({"uri":index})).await;
        let result: Value =
            serde_json::from_str(response["result"]["contents"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(result["project_revision"], model.desired_source_revision);
        let sheet = format!("{index}/primary/instructions.svg");
        assert_pdf(&server, &result, index).await;
        for revision in [&model.desired_source_revision, updated_revision] {
            let target = format!(
                "faktory://models/part/revisions/{revision}/outputs/primary/instructions.pdf"
            );
            assert_eq!(
                rpc(&server, "resources/read", json!({"uri":target})).await["error"]["code"],
                -32602
            );
        }
        assert_eq!(result["instruction_outputs"][0]["uri"], sheet);
        let response = rpc(
            &server,
            "resources/read",
            json!({"uri":result["instruction_outputs"][2]["uri"]}),
        )
        .await;
        assert_eq!(
            response["result"]["contents"][0]["blob"],
            BASE64.encode(SECOND_PAGE)
        );
        let read = rpc(&server, "resources/read", json!({"uri":sheet})).await;
        assert_eq!(
            read["result"]["contents"][0]["blob"],
            BASE64.encode(FIRST_PAGE)
        );
        for (i, (file, bytes)) in [("drawing.svg", svg), ("drawing.png", png)]
            .into_iter()
            .enumerate()
        {
            let link = &result["drawing_outputs"][i]["uri"];
            assert_eq!(link, &format!("{index}/primary/{file}"));
            let response = rpc(&server, "resources/read", json!({"uri":link})).await;
            assert_eq!(
                response["result"]["contents"][0]["blob"],
                BASE64.encode(bytes)
            );
            for revision in [&model.desired_source_revision, updated_revision] {
                let target =
                    format!("faktory://models/part/revisions/{revision}/outputs/primary/{file}");
                let response = rpc(&server, "resources/read", json!({"uri":target})).await;
                assert_eq!(response["error"]["code"], -32602);
            }
        }
        assert_eq!(
            result["glb_outputs"],
            json!([{"output_id":"primary","primary":true,"uri":uri,"mimeType":GLB_MIME}])
        );
        let read = rpc(&server, "resources/read", json!({"uri":uri})).await;
        let content = &read["result"]["contents"][0];
        assert_eq!(content["mimeType"], GLB_MIME);
        let decoded = BASE64.decode(content["blob"].as_str().unwrap()).unwrap();
        assert_eq!(decoded.as_slice(), expected.as_ref());
        for invalid in [
            format!("{index}/missing/model.glb"),
            uri.replace("1.0.0", "2.0.0"),
            format!(
                "faktory://models/part/revisions/{}/outputs/primary/model.glb",
                model.desired_source_revision
            ),
        ] {
            let read = rpc(&server, "resources/read", json!({"uri":invalid})).await;
            assert_eq!(read["error"]["code"], -32602);
        }
        let key = crate::model::project::project_key("part", updated_revision);
        store
            .put(
                &key,
                bytes::Bytes::from_static(b"private corrupt source"),
                PutCondition::Any,
            )
            .await
            .unwrap();
        let read = rpc(
            &server,
            "resources/read",
            json!({"uri":"faktory://models/part/project"}),
        )
        .await;
        assert_eq!(read["error"]["code"], -32603);
        assert!(!read.to_string().contains("private corrupt source"));
        let etag = store.get(&key).await.unwrap().etag;
        store.delete(&key, &etag).await.unwrap();
        assert_eq!(
            rpc(
                &server,
                "resources/read",
                json!({"uri":"faktory://models/part/project"})
            )
            .await["error"]["code"],
            -32603
        );
        assert_eq!(rpc(&server,"resources/read", json!({"uri":format!("faktory://models/part/revisions/{}/files/main.py", "0".repeat(64))})).await["error"]["code"],-32602);
    }

    #[tokio::test]
    async fn view_creation_and_guarded_update_are_distinct_actions() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        repository
            .create_model("part", "Part", b"alpha")
            .await
            .unwrap();
        let server = server(&repository);
        let mut view = json!({"name":"Front","target":[0,0,0],"rotation":[0,0,0,1],"projection":"PERSPECTIVE","distance":10,"field_of_view_degrees":45,"orthographic_scale":10});
        let create = rpc(&server,"tools/call",json!({"name":"create","arguments":{"action":"view.create","input":{"model_id":"part","view":view}}})).await;
        let saved = &create["result"]["structuredContent"]["view"];
        let id = saved["id"].as_str().unwrap();
        assert!(!id.is_empty());
        view["id"] = json!(id);
        let create = rpc(&server,"tools/call",json!({"name":"create","arguments":{"action":"view.create","input":{"model_id":"part","view":view}}})).await;
        assert_eq!(create["error"]["code"], -32602);
        let create = rpc(&server,"tools/call",json!({"name":"create","arguments":{"action":"view.create","input":{"model_id":"part","view":view,"expected_etag":null}}})).await;
        assert_eq!(create["error"]["code"], -32602);
        view["name"] = json!("Updated");
        let update = rpc(&server,"tools/call",json!({"name":"execute","arguments":{"action":"view.update","input":{"model_id":"part","view":view,"expected_etag":saved["etag"]}}})).await;
        assert_eq!(
            update["result"]["structuredContent"]["view"]["name"],
            "Updated"
        );
        view["projection"] = json!("UNKNOWN");
        let update = rpc(&server,"tools/call",json!({"name":"execute","arguments":{"action":"view.update","input":{"model_id":"part","view":view,"expected_etag":saved["etag"]}}})).await;
        assert_eq!(
            update["result"]["structuredContent"]["error"]["code"],
            "conflict"
        );
        view["id"] = json!("missing");
        let update = rpc(&server,"tools/call",json!({"name":"execute","arguments":{"action":"view.update","input":{"model_id":"part","view":view,"expected_etag":"stale"}}})).await;
        assert_eq!(update["result"]["isError"], true);
        assert_eq!(repository.list_views("part").await.unwrap().len(), 1);
        for action in ["model.destroy", "model.release.destroy"] {
            assert_eq!(
                rpc(
                    &server,
                    "tools/call",
                    json!({"name":"destroy","arguments":{"action":action,"input":{"model_id":"part"}}})
                )
                .await["error"]["code"],
                -32602
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::literal_string_with_formatting_args)]
    async fn simple_template_expansion_round_trips_whole_nested_reserved_paths() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let path = "nested/a#b:c%.py";
        repository
            .create_project_from_files(
                "part",
                "Part",
                vec![ProjectFile {
                    path: path.to_owned(),
                    content: "body".to_owned(),
                }],
                path.to_owned(),
                vec![],
                "",
            )
            .await
            .unwrap();
        let server = server(&repository);
        let templates = rpc(&server, "resources/templates/list", json!({})).await;
        let template = templates["result"]["resourceTemplates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|template| template["uriTemplate"] == "faktory://models/{model_id}/files/{path}")
            .unwrap();
        // RFC 6570 simple expansion escapes everything except ALPHA / DIGIT / - . _ ~.
        // Use the independent URL form encoder with its three form-specific differences removed.
        let expanded_path = url::form_urlencoded::byte_serialize(path.as_bytes())
            .collect::<String>()
            .replace('+', "%20")
            .replace("%7E", "~")
            .replace('*', "%2A");
        assert_eq!(expanded_path, "nested%2Fa%23b%3Ac%25.py");
        let uri = template["uriTemplate"]
            .as_str()
            .unwrap()
            .replace("{model_id}", "part")
            .replace("{path}", &expanded_path);
        let read = rpc(&server, "resources/read", json!({"uri":uri})).await;
        assert_eq!(read["result"]["contents"][0]["text"], "body");
        assert_eq!(read["result"]["_meta"]["path"], path);
        let files = rpc(
            &server,
            "resources/read",
            json!({"uri":"faktory://models/part/files"}),
        )
        .await;
        let files: Value =
            serde_json::from_str(files["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(files["files"][1]["edit_uri"], uri);
        for alias in [
            "faktory://models/part/files/nested/a%23b%3Ac%25.py",
            "faktory://models/part/files/nested%2fa%23b%3Ac%25.py",
            "faktory://models/part/files/nested%2Fa#b:c%.py",
        ] {
            assert_eq!(
                rpc(&server, "resources/read", json!({"uri":alias})).await["error"]["code"],
                -32602
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn historical_locked_projects_keep_bytes_hashes_readiness_resources_and_release_closure()
    {
        use crate::model::{
            model_key,
            project::{ProjectBundle, project_key},
        };
        // Generated from the exact render_agents literal and canonical field order at
        // 4c5cf0f435f28b97928927a1a84b18b103e9c25b, independently of the current generator.
        let bytes = include_bytes!("legacy-locked-project.json");
        let revision = "251b2f2c5d53eccbb7b4a83b63f6639aac0fc5bf4eff353c6a65808215f9e007";
        let historical: ProjectBundle = serde_json::from_slice(bytes).unwrap();
        assert_eq!(historical.digest().unwrap(), revision);
        assert_eq!(historical.canonical_bytes().unwrap(), bytes);
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let dep = repository
            .create_project_from_files(
                "dep",
                "Dependency",
                historical.caller_files(),
                "main.py".to_owned(),
                vec![],
                "",
            )
            .await
            .unwrap();
        assert_eq!(
            dep.desired_source_revision,
            historical.locks[0].project_revision
        );
        repository
            .complete_render(
                "dep",
                &dep.desired_source_revision,
                rendered_output(valid_projection_png()),
            )
            .await
            .unwrap();
        let release = repository
            .publish_model_release("dep", Version::new(1, 0, 0), &dep.desired_source_revision)
            .await
            .unwrap();
        assert_eq!(release.digest, historical.locks[0].release_sha256);
        let mut model = repository
            .create_project_from_files(
                "legacy",
                "Legacy",
                historical.caller_files(),
                "main.py".to_owned(),
                historical.requirements.clone(),
                "Legacy hints",
            )
            .await
            .unwrap();
        model.desired_source_revision = revision.to_owned();
        let key = project_key("legacy", revision);
        store
            .put(&key, Bytes::from_static(bytes), PutCondition::Absent)
            .await
            .unwrap();
        store
            .put(
                &model_key("legacy"),
                Bytes::from(serde_json::to_vec(&model).unwrap()),
                PutCondition::Any,
            )
            .await
            .unwrap();
        let original = store.get(&key).await.unwrap();
        repository.validate_catalog().await.unwrap();
        assert_eq!(
            repository.get_project("legacy", revision).await.unwrap(),
            historical
        );
        repository
            .complete_render("legacy", revision, rendered_output(valid_projection_png()))
            .await
            .unwrap();
        repository
            .publish_model_release("legacy", Version::new(1, 0, 0), revision)
            .await
            .unwrap();
        let server = server(&repository);
        let uri = format!("faktory://models/legacy/revisions/{revision}/files/AGENTS.md");
        assert_historical_noops_do_not_commit_or_submit(
            &repository,
            store.as_ref(),
            &server,
            &historical,
        )
        .await;
        let read = rpc(&server, "resources/read", json!({"uri":uri})).await;
        assert_eq!(
            read["result"]["contents"][0]["text"],
            historical.agents_md().unwrap()
        );
        let read = rpc(
            &server,
            "resources/read",
            json!({"uri":"faktory://models/legacy/project"}),
        )
        .await;
        let read: Value =
            serde_json::from_str(read["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(read["revision"], revision);
        repository
            .validate_project_closure("legacy", historical.clone())
            .await
            .unwrap();
        for replacement in [
            "spoofed guidance",
            &historical
                .agents_md()
                .unwrap()
                .replace("Legacy hints\n", "Legacy hints\r\n"),
            &historical
                .agents_md()
                .unwrap()
                .replace("# Index\n", "# Index\n\n"),
            &historical.agents_md().unwrap().replace(
                "Inspect exact files with MCP model.release.get(model_id=\"dep\", version=\"1.0.0\").",
                "Inspect exact files with MCP resources/read URI faktory://models/dep/releases/1.0.0.",
            ),
        ] {
            let mut forged = historical.clone();
            forged.files[0].content = replacement.to_owned();
            let digest = forged.digest().unwrap();
            store
                .put(
                    &project_key("legacy", &digest),
                    Bytes::from(forged.canonical_bytes().unwrap()),
                    PutCondition::Absent,
                )
                .await
                .unwrap();
            assert_eq!(
                repository.get_project("legacy", &digest).await.unwrap_err(),
                RepositoryError::Corrupt
            );
        }
        let edited = repository
            .edit_project(
                "legacy",
                revision,
                None,
                Some(
                    &ProjectEdit::new(vec![ProjectOperation::FileTextSet {
                        path: "main.py".to_owned(),
                        content: "result = 2".to_owned(),
                    }])
                    .unwrap(),
                ),
            )
            .await
            .unwrap()
            .record;
        assert_ne!(edited.desired_source_revision, revision);
        let new = repository
            .get_project("legacy", &edited.desired_source_revision)
            .await
            .unwrap();
        assert!(
            new.agents_md()
                .unwrap()
                .contains("MCP resources/read URI faktory://models/dep/releases/1.0.0")
        );
        assert!(!new.agents_md().unwrap().contains("model.read("));
        repository.validate_catalog().await.unwrap();
        let read = rpc(
            &server,
            "resources/read",
            json!({"uri":"faktory://models/legacy/releases/1.0.0"}),
        )
        .await;
        let read: Value =
            serde_json::from_str(read["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(read["release"]["project_revision"], revision);
        assert_eq!(read["closure"].as_array().unwrap().len(), 2);
        let retained = store.get(&key).await.unwrap();
        assert_eq!(retained.bytes, original.bytes);
        assert_eq!(retained.etag, original.etag);
        assert_eq!(
            repository
                .get_project("legacy", revision)
                .await
                .unwrap()
                .digest()
                .unwrap(),
            revision
        );
    }

    #[tokio::test]
    async fn create_never_upserts_and_dispatch_rejects_old_tools_and_wrong_actions() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"alpha")
            .await
            .unwrap();
        let server = server(&repository);
        for arguments in [
            json!({"action":"model.glob","model_id":"part","pattern":"*"}),
            json!({"action":"model.glob","input":null}),
            json!({"action":"model.glob","input":{"model_id":"part","pattern":"*"},"filter":".id"}),
            json!({"action":"model.glob","input":{"model_id":"part","pattern":"*","unknown":true}}),
        ] {
            assert_eq!(
                rpc(
                    &server,
                    "tools/call",
                    json!({"name":"query","arguments":arguments})
                )
                .await["error"]["code"],
                -32602
            );
        }
        let call = rpc(&server,"tools/call",json!({"name":"create","arguments":{"action":"file.create","input":{"model_id":"part","expected_revision":model.desired_source_revision,"path":"source.py","content":"overwrite"}}})).await;
        assert_eq!(call["result"]["isError"], true);
        let project = repository
            .get_project("part", &model.desired_source_revision)
            .await
            .unwrap();
        assert_eq!(project.caller_files()[0].content, "alpha");
        let call = rpc(
            &server,
            "tools/call",
            json!({"name":"query","arguments":{"action":"model.get","input":{"model_id":"part"}}}),
        )
        .await;
        assert_eq!(call["error"]["code"], -32602);
        let call = rpc(
            &server,
            "tools/call",
            json!({"name":"model.read","arguments":{"model_id":"part","path":"source.py"}}),
        )
        .await;
        assert!(call.get("error").is_some());
        for input in [
            json!({"uri":"x","expected_revision":"x","edits":[],"name":"x"}),
            json!({"uri":"x","expected_revision":"x","edits":[{"operation":"file.delete","path":"x"}]}),
        ] {
            assert!(serde_json::from_value::<TextEditInput>(input).is_err());
        }
    }
}
