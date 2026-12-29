//! Persisted model and named-view records.

pub mod project;
pub mod release;
pub mod rollout;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::storage::{ObjectStore, PutCondition, StorageError};

pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_PARALLEL_LOADS: usize = 16;
const MAX_NAME_BYTES: usize = 200;
const MAX_ERROR_BYTES: usize = 300;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StoredRenderState {
    Pending,
    Rendering,
    Ready,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeometrySizeRecord {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeometryFactsRecord {
    pub volume_cubic_millimeters: f64,
    pub size_millimeters: GeometrySizeRecord,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimestampRecord {
    pub seconds: i64,
    pub nanos: i32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRecord {
    pub id: String,
    pub name: String,
    pub desired_source_revision: String,
    pub current_successful_source_revision: String,
    pub render_state: StoredRenderState,
    pub render_error: String,
    pub default_view_id: String,
    pub current_successful_facts: Option<GeometryFactsRecord>,
    #[serde(default)]
    pub current_successful_outputs: Vec<ModelOutputSummaryRecord>,
    pub updated_at: TimestampRecord,
}

impl ModelRecord {
    #[must_use]
    pub fn effective_outputs(&self) -> Vec<ModelOutputSummaryRecord> {
        self.current_successful_outputs.clone()
    }

    pub fn primary_output(&self) -> Result<ModelOutputSummaryRecord, RepositoryError> {
        self.effective_outputs()
            .into_iter()
            .find(|output| output.primary)
            .ok_or(RepositoryError::NotFound)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputRoleRecord {
    Assembly,
    Part,
    Tool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelOutputSummaryRecord {
    pub output_id: String,
    pub role: OutputRoleRecord,
    pub primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printable: Option<bool>,
    pub facts: GeometryFactsRecord,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drawing: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub instructions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_pages: Option<u8>,
}

impl ModelOutputSummaryRecord {
    pub(crate) fn instruction_count(&self) -> u8 {
        if self.instructions {
            self.instruction_pages.unwrap_or(1)
        } else {
            0
        }
    }

    pub(crate) fn pages(&self) -> impl Iterator<Item = Page> {
        self.drawing
            .then_some(Page::Drawing)
            .into_iter()
            .chain((1..=self.instruction_count()).map(Page::Instructions))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OutputManifest {
    pub format: String,
    pub outputs: Vec<ModelOutputSummaryRecord>,
}

impl OutputManifest {
    pub const FORMAT: &'static str = "faktory-outputs-v1";

    pub fn canonical_bytes(&self) -> Result<Bytes, RepositoryError> {
        let mut bytes = serde_json::to_vec(self).map_err(|_| RepositoryError::Corrupt)?;
        bytes.push(b'\n');
        Ok(Bytes::from(bytes))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedModelOutput {
    pub summary: ModelOutputSummaryRecord,
    pub glb: Bytes,
    pub preview: Bytes,
    pub drawing: Option<(Bytes, Bytes)>,
    pub instructions: Vec<(Bytes, Bytes)>,
    pub projections: TechnicalProjectionImages,
    pub shaded: Option<ShadedProjectionImages>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedOutput {
    pub manifest: Bytes,
    pub outputs: Vec<RenderedModelOutput>,
}

pub type ShadedProjectionImages = TechnicalProjectionImages;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ViewRenderIdentity {
    pub revision: String,
    pub output_id: String,
    pub view_id: String,
    pub view_etag: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TechnicalProjection {
    Isometric,
    Front,
    Back,
    Left,
    Right,
    Top,
    Bottom,
}

impl TechnicalProjection {
    pub const ALL: [Self; 7] = [
        Self::Isometric,
        Self::Front,
        Self::Back,
        Self::Left,
        Self::Right,
        Self::Top,
        Self::Bottom,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Isometric => "isometric",
            Self::Front => "front",
            Self::Back => "back",
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TechnicalProjectionImages {
    pub isometric: Bytes,
    pub front: Bytes,
    pub back: Bytes,
    pub left: Bytes,
    pub right: Bytes,
    pub top: Bytes,
    pub bottom: Bytes,
}

impl TechnicalProjectionImages {
    #[must_use]
    pub fn all(image: Bytes) -> Self {
        Self {
            isometric: image.clone(),
            front: image.clone(),
            back: image.clone(),
            left: image.clone(),
            right: image.clone(),
            top: image.clone(),
            bottom: image,
        }
    }

    #[must_use]
    pub const fn get(&self, projection: TechnicalProjection) -> &Bytes {
        match projection {
            TechnicalProjection::Isometric => &self.isometric,
            TechnicalProjection::Front => &self.front,
            TechnicalProjection::Back => &self.back,
            TechnicalProjection::Left => &self.left,
            TechnicalProjection::Right => &self.right,
            TechnicalProjection::Top => &self.top,
            TechnicalProjection::Bottom => &self.bottom,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Projection {
    Perspective = 1,
    Orthographic = 2,
}

impl TryFrom<i32> for Projection {
    type Error = RepositoryError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Perspective),
            2 => Ok(Self::Orthographic),
            _ => Err(RepositoryError::Corrupt),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ViewDraft {
    pub id: String,
    pub name: String,
    pub target: [f64; 3],
    pub rotation: [f64; 4],
    pub projection: Option<Projection>,
    pub distance: f64,
    pub field_of_view_degrees: f64,
    pub orthographic_scale: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ViewRecord {
    pub id: String,
    pub name: String,
    pub target: [f64; 3],
    pub rotation: [f64; 4],
    pub projection: i32,
    pub distance: f64,
    pub field_of_view_degrees: f64,
    pub orthographic_scale: f64,
    pub etag: String,
}

#[derive(Clone, Copy, Debug, thiserror::Error, Eq, PartialEq)]
pub enum RepositoryError {
    #[error("invalid argument")]
    Invalid,
    #[error("record was not found")]
    NotFound,
    #[error("record changed concurrently")]
    Conflict,
    #[error("persistence is unavailable")]
    Unavailable,
    #[error("persisted record is invalid")]
    Corrupt,
}

impl RepositoryError {
    pub(crate) const fn kind(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Unavailable => "unavailable",
            Self::Corrupt => "corrupt",
        }
    }
}

impl From<StorageError> for RepositoryError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::NotFound => Self::NotFound,
            StorageError::Conflict => Self::Conflict,
            StorageError::Unavailable => Self::Unavailable,
            StorageError::Invalid => Self::Corrupt,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LoadedModel {
    pub record: ModelRecord,
    storage_etag: String,
}

#[derive(Clone, Debug)]
pub struct LoadedView {
    pub record: ViewRecord,
    storage_etag: String,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StoredModel {
    Deleted { deleted_revision: String },
    Active(Box<ModelRecord>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SourcePatch {
    pub old: String,
    pub new: String,
}

#[derive(Clone, Debug)]
pub struct EditedModel {
    pub record: ModelRecord,
    pub source_changed: bool,
}

const MAX_MODEL_REQUESTS: usize = 64;

/// A change someone asked for while looking at a model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ModelRequest {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
}

fn requests_key(model_id: &str) -> String {
    format!("requests/{model_id}.json")
}

#[derive(Clone, Debug)]
pub struct Repository {
    store: Arc<dyn ObjectStore>,
    mutations: Arc<Mutex<()>>,
    degraded: Arc<AtomicBool>,
    changes: crate::changes::Changes,
}

impl Repository {
    #[must_use]
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        Self {
            store,
            mutations: Arc::new(Mutex::new(())),
            degraded: Arc::new(AtomicBool::new(false)),
            changes: crate::changes::Changes::default(),
        }
    }

    pub(crate) const fn changes(&self) -> &crate::changes::Changes {
        &self.changes
    }

    /// Notes from people about a model, kept apart from its immutable project history.
    pub(crate) async fn model_requests(
        &self,
        model_id: &str,
    ) -> Result<Vec<ModelRequest>, RepositoryError> {
        validate_model_id(model_id)?;
        match self
            .load_json::<Vec<ModelRequest>>(&requests_key(model_id))
            .await
        {
            Ok((requests, _)) => Ok(requests),
            Err(RepositoryError::NotFound) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn change_requests<T>(
        &self,
        model_id: &str,
        change: impl FnOnce(&mut Vec<ModelRequest>) -> Result<T, RepositoryError> + Send,
    ) -> Result<T, RepositoryError> {
        validate_model_id(model_id)?;
        let _guard = self.mutations.lock().await;
        let key = requests_key(model_id);
        let (mut requests, condition) = match self.load_json::<Vec<ModelRequest>>(&key).await {
            Ok((requests, etag)) => (requests, PutCondition::Matches(etag)),
            Err(RepositoryError::NotFound) => (Vec::new(), PutCondition::Absent),
            Err(error) => return Err(error),
        };
        let value = change(&mut requests)?;
        while requests.len() > MAX_MODEL_REQUESTS {
            let Some(done) = requests
                .iter()
                .position(|request| request.done_at.is_some())
            else {
                return Err(RepositoryError::Invalid);
            };
            requests.remove(done);
        }
        self.put_json(&key, &requests, condition).await?;
        self.changes
            .push(model_id, serde_json::json!({"kind":"request"}));
        Ok(value)
    }

    pub async fn ready(&self) -> Result<(), RepositoryError> {
        if self.degraded.load(Ordering::SeqCst) {
            return Err(RepositoryError::Unavailable);
        }
        self.store.ready().await?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn validate_catalog(&self) -> Result<(), RepositoryError> {
        for key in self.model_keys().await? {
            let model = self.load_model_key(&key).await?;
            self.validate_graph(&model.record).await?;
        }
        Ok(())
    }

    pub(crate) fn mark_degraded(&self) {
        self.degraded.store(true, Ordering::SeqCst);
    }

    pub async fn list_models(&self) -> Result<Vec<ModelRecord>, RepositoryError> {
        let mut loads = stream::iter(self.model_keys().await?)
            .map(|key| async move { self.load_model_key(&key).await })
            .buffer_unordered(MAX_PARALLEL_LOADS);
        let mut models = Vec::new();
        while let Some(loaded) = loads.next().await {
            match loaded {
                Ok(model) => models.push(model.record),
                Err(RepositoryError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        models.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(models)
    }

    pub async fn get_model(&self, model_id: &str) -> Result<LoadedModel, RepositoryError> {
        validate_model_id(model_id)?;
        self.load_model_key(&model_key(model_id)).await
    }

    pub async fn destroy_model(
        &self,
        model_id: &str,
        expected_revision: &str,
    ) -> Result<(), RepositoryError> {
        validate_model_id(model_id)?;
        validate_revision(expected_revision)?;
        let _guard = self.mutations.lock().await;
        let key = model_key(model_id);
        let (stored, etag) = self.load_json::<StoredModel>(&key).await?;
        match stored {
            StoredModel::Active(record) => {
                validate_model_record(&record, model_id)?;
                validate_post_cutover_model_record(&record)?;
                if record.desired_source_revision != expected_revision
                    || matches!(
                        record.render_state,
                        StoredRenderState::Pending | StoredRenderState::Rendering
                    )
                {
                    return Err(RepositoryError::Conflict);
                }
                self.require_unpublished(model_id).await?;
                self.put_json(
                    &key,
                    &StoredModel::Deleted {
                        deleted_revision: expected_revision.to_owned(),
                    },
                    PutCondition::Matches(etag),
                )
                .await?;
            }
            StoredModel::Deleted { deleted_revision } if deleted_revision == expected_revision => {
                self.require_unpublished(model_id).await?;
            }
            StoredModel::Deleted { .. } => return Err(RepositoryError::Conflict),
        }
        self.changes.push(
            model_id,
            serde_json::json!({"kind":"model","state":"DELETED"}),
        );
        let requests = requests_key(model_id);
        if let Ok(object) = self.store.get(&requests).await {
            match self.store.delete(&requests, &object.etag).await {
                Ok(()) | Err(StorageError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let prefix = format!("models/{model_id}/");
        let releases = format!("{prefix}releases/");
        let children = self.store.list(&prefix).await?;
        if children.iter().any(|child| child.starts_with(&releases)) {
            return Err(RepositoryError::Conflict);
        }
        for child in children {
            if child == key {
                continue;
            }
            match self.store.get(&child).await {
                Ok(object) => match self.store.delete(&child, &object.etag).await {
                    Ok(()) | Err(StorageError::NotFound) => {}
                    Err(error) => return Err(error.into()),
                },
                Err(StorageError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn require_unpublished(&self, model_id: &str) -> Result<(), RepositoryError> {
        if self
            .store
            .list(&format!("models/{model_id}/releases/"))
            .await?
            .is_empty()
        {
            Ok(())
        } else {
            Err(RepositoryError::Conflict)
        }
    }

    pub async fn list_views(&self, model_id: &str) -> Result<Vec<ViewRecord>, RepositoryError> {
        self.get_model(model_id).await?;
        let prefix = format!("models/{model_id}/views/");
        let mut views = Vec::new();
        for key in self.store.list(&prefix).await? {
            let path = std::path::Path::new(&key);
            if path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
            {
                let expected_id = path
                    .file_stem()
                    .and_then(std::ffi::OsStr::to_str)
                    .ok_or(RepositoryError::Corrupt)?;
                let record = self.load_json::<ViewRecord>(&key).await?.0;
                validate_view_record(&record, expected_id)?;
                views.push(record);
            }
        }
        views.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(views)
    }

    pub async fn put_view(
        &self,
        model_id: &str,
        view: ViewDraft,
        expected_etag: Option<&str>,
    ) -> Result<ViewRecord, RepositoryError> {
        let _guard = self.mutations.lock().await;
        self.get_model(model_id).await?;
        let creating = view.id.is_empty() && expected_etag.is_none();
        if !creating && (view.id.is_empty() || expected_etag.is_none()) {
            return Err(RepositoryError::Invalid);
        }
        let id = if creating {
            uuid::Uuid::new_v4().to_string()
        } else {
            view.id.clone()
        };
        validate_id(&id)?;
        let key = view_key(model_id, &id);
        let condition = if creating {
            PutCondition::Absent
        } else {
            let loaded: LoadedView = self.get_view(model_id, &id).await?;
            if Some(loaded.record.etag.as_str()) != expected_etag {
                return Err(RepositoryError::Conflict);
            }
            PutCondition::Matches(loaded.storage_etag)
        };
        let record = validate_view(view, id)?;
        self.put_json(&key, &record, condition).await?;
        Ok(record)
    }

    pub async fn get_view(
        &self,
        model_id: &str,
        view_id: &str,
    ) -> Result<LoadedView, RepositoryError> {
        validate_id(model_id)?;
        validate_id(view_id)?;
        let (record, storage_etag) = self.load_json(&view_key(model_id, view_id)).await?;
        validate_view_record(&record, view_id)?;
        Ok(LoadedView {
            record,
            storage_etag,
        })
    }

    pub async fn delete_view(
        &self,
        model_id: &str,
        view_id: &str,
        expected_etag: &str,
    ) -> Result<(), RepositoryError> {
        let _guard = self.mutations.lock().await;
        let view = self.get_view(model_id, view_id).await?;
        if view.record.etag != expected_etag {
            return Err(RepositoryError::Conflict);
        }
        let model = self.get_model(model_id).await?;
        if model.record.default_view_id == view_id {
            let mut record = model.record;
            record.default_view_id.clear();
            self.save_model(&record, PutCondition::Matches(model.storage_etag))
                .await?;
        }
        self.store
            .delete(&view_key(model_id, view_id), &view.storage_etag)
            .await?;
        Ok(())
    }

    pub async fn set_default_view(
        &self,
        model_id: &str,
        view_id: &str,
    ) -> Result<ModelRecord, RepositoryError> {
        let _guard = self.mutations.lock().await;
        self.get_view(model_id, view_id).await?;
        let model = self.get_model(model_id).await?;
        let mut record = model.record;
        record.default_view_id = view_id.to_owned();
        self.save_model(&record, PutCondition::Matches(model.storage_etag))
            .await?;
        Ok(record)
    }

    pub async fn create_model(
        &self,
        model_id: &str,
        name: &str,
        source: &[u8],
    ) -> Result<ModelRecord, RepositoryError> {
        validate_source(source)?;
        validate_model_id(model_id)?;
        validate_name(name)?;
        match self.get_model(model_id).await {
            Ok(_) => return Err(RepositoryError::Conflict),
            Err(RepositoryError::NotFound) => {}
            Err(error) => return Err(error),
        }
        let project = project::ProjectBundle::single_source(source)?;
        self.create_project(model_id, name, project).await
    }

    pub async fn edit_model(
        &self,
        model_id: &str,
        expected_revision: &str,
        name: Option<&str>,
        patches: Option<&[SourcePatch]>,
    ) -> Result<EditedModel, RepositoryError> {
        if name.is_none() && patches.is_none() || patches.is_some_and(<[SourcePatch]>::is_empty) {
            return Err(RepositoryError::Invalid);
        }
        let project_edit = patches.map(|patches| project::ProjectEdit {
            operations: vec![project::ProjectOperation::FilePatch {
                path: "source.py".to_owned(),
                patches: patches
                    .iter()
                    .map(|patch| project::ExactPatch {
                        old: patch.old.clone(),
                        new: patch.new.clone(),
                    })
                    .collect(),
            }],
            ..project::ProjectEdit::default()
        });
        self.edit_project(model_id, expected_revision, name, project_edit.as_ref())
            .await
    }

    pub async fn retry_render(&self, model_id: &str) -> Result<ModelRecord, RepositoryError> {
        let _guard = self.mutations.lock().await;
        let model = self.get_model(model_id).await?;
        if model.record.render_state != StoredRenderState::Failed {
            return Err(RepositoryError::Invalid);
        }
        let mut record = model.record;
        record.render_state = StoredRenderState::Pending;
        record.render_error.clear();
        self.save_model(&record, PutCondition::Matches(model.storage_etag))
            .await?;
        Ok(record)
    }

    pub async fn set_rendering(
        &self,
        model_id: &str,
        revision: &str,
    ) -> Result<bool, RepositoryError> {
        let _guard = self.mutations.lock().await;
        let loaded = self.get_model(model_id).await?;
        if loaded.record.desired_source_revision != revision
            || loaded.record.render_state != StoredRenderState::Pending
        {
            return Ok(false);
        }
        let mut record = loaded.record;
        record.render_state = StoredRenderState::Rendering;
        self.save_model(&record, PutCondition::Matches(loaded.storage_etag))
            .await?;
        Ok(true)
    }

    #[allow(clippy::too_many_lines)]
    pub async fn complete_render(
        &self,
        model_id: &str,
        revision: &str,
        output: RenderedOutput,
    ) -> Result<(), RepositoryError> {
        let summaries = validate_rendered_output(&output)?;
        let primary = summaries
            .iter()
            .find(|summary| summary.primary)
            .ok_or(RepositoryError::Corrupt)?;
        let _guard = self.mutations.lock().await;
        validate_revision(revision)?;
        let preflight = self.get_model(model_id).await?;
        if !can_complete_render(&preflight.record, revision, &summaries) {
            return Ok(());
        }
        self.put_immutable(
            &outputs_manifest_key(model_id, revision),
            output.manifest.clone(),
        )
        .await?;
        let mut sheets = Vec::new();
        let mut restyled = false;
        for rendered in &output.outputs {
            let output_id = &rendered.summary.output_id;
            let files = rendered.drawing.iter().chain(&rendered.instructions);
            for (page, (svg, png)) in rendered.summary.pages().zip(files) {
                for (is_png, bytes) in [(false, svg), (true, png)] {
                    let key = page.key(model_id, revision, output_id, is_png);
                    match self.put_immutable(&key, bytes.clone()).await {
                        // A design that returns to an earlier revision meets sheets in an older style.
                        Err(RepositoryError::Conflict) => restyled = true,
                        stored => stored?,
                    }
                }
                sheets.push(RedrawnSheet {
                    output_id: output_id.clone(),
                    page,
                    svg: svg.clone(),
                    png: png.clone(),
                });
            }
            self.put_immutable(
                &output_geometry_key(model_id, revision, output_id),
                rendered.glb.clone(),
            )
            .await?;
            self.put_immutable(
                &output_preview_key(model_id, revision, output_id),
                rendered.preview.clone(),
            )
            .await?;
            for projection in TechnicalProjection::ALL {
                self.put_immutable(
                    &output_projection_key(model_id, revision, output_id, projection),
                    rendered.projections.get(projection).clone(),
                )
                .await?;
            }
            if let Some(shaded) = &rendered.shaded {
                for projection in TechnicalProjection::ALL {
                    self.put_immutable(
                        &output_shaded_projection_key(model_id, revision, output_id, projection),
                        shaded.get(projection).clone(),
                    )
                    .await?;
                }
            }
        }
        if !sheets.is_empty()
            && self
                .sheet_marker(model_id, revision, SHEET_STYLE)
                .await?
                .is_none()
        {
            if restyled {
                self.put_redrawn_sheets(model_id, revision, sheets).await?;
            } else {
                self.mark_sheets(model_id, revision, false).await?;
            }
        }
        let loaded = self.get_model(model_id).await?;
        if !can_complete_render(&loaded.record, revision, &summaries) {
            return Ok(());
        }
        if loaded.record.render_state == StoredRenderState::Ready {
            return Ok(());
        }
        let mut record = loaded.record;
        record.render_state = StoredRenderState::Ready;
        record.current_successful_source_revision = revision.to_owned();
        record.current_successful_facts = Some(primary.facts);
        record.current_successful_outputs = summaries;
        record.render_error.clear();
        self.save_model(&record, PutCondition::Matches(loaded.storage_etag))
            .await
    }

    async fn put_immutable(&self, key: &str, candidate: Bytes) -> Result<(), RepositoryError> {
        match self
            .store
            .put(key, candidate.clone(), PutCondition::Absent)
            .await
        {
            Ok(_) => Ok(()),
            Err(StorageError::Conflict) => {
                let stored = self.store.get(key).await?;
                if stored.bytes == candidate {
                    Ok(())
                } else {
                    Err(RepositoryError::Conflict)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    pub async fn fail_render(
        &self,
        model_id: &str,
        revision: &str,
        safe_error: &str,
    ) -> Result<(), RepositoryError> {
        let safe_error = truncate_utf8(safe_error, MAX_ERROR_BYTES);
        self.update_render(
            model_id,
            revision,
            StoredRenderState::Failed,
            None,
            Some(safe_error),
        )
        .await
    }

    pub async fn geometry(&self, model_id: &str, revision: &str) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        let primary = model.primary_output()?;
        self.geometry_output(model_id, revision, &primary.output_id)
            .await
    }

    pub async fn geometry_output(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
    ) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        resolve_output(&model, output_id)?;
        let key = output_geometry_key(model_id, revision, output_id);
        Ok(self.store.get(&key).await?.bytes)
    }

    pub(crate) async fn release_outputs(
        &self,
        model_id: &str,
        version: &semver::Version,
    ) -> Result<(String, Vec<ModelOutputSummaryRecord>), RepositoryError> {
        let revision = self
            .get_model_release(model_id, version)
            .await?
            .project_revision;
        let manifest = self.load_output_manifest(model_id, &revision).await?;
        Ok((revision, manifest.outputs))
    }

    pub(crate) async fn release_geometry_output(
        &self,
        model_id: &str,
        version: &semver::Version,
        output_id: &str,
    ) -> Result<Bytes, RepositoryError> {
        let (revision, outputs) = self.release_outputs(model_id, version).await?;
        if !outputs.iter().any(|output| output.output_id == output_id) {
            return Err(RepositoryError::NotFound);
        }
        let key = output_geometry_key(model_id, &revision, output_id);
        Ok(self.store.get(&key).await?.bytes)
    }

    pub(crate) async fn drawing_output(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
        png: bool,
    ) -> Result<Bytes, RepositoryError> {
        self.page_output(model_id, revision, output_id, (Page::Drawing, png))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn instructions_output(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
        page: u8,
        png: bool,
    ) -> Result<Bytes, RepositoryError> {
        self.page_output(
            model_id,
            revision,
            output_id,
            (Page::Instructions(page), png),
        )
        .await
    }

    pub(crate) async fn instruction_pdf(
        &self,
        id: &str,
        scope: &str,
        key: &str,
        output_id: &str,
    ) -> Result<Bytes, RepositoryError> {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let (revision, outputs) = match scope {
            "revisions" => (
                key.to_owned(),
                self.current_model(id, key).await?.effective_outputs(),
            ),
            "releases" => {
                let version = semver::Version::parse(key).map_err(|_| RepositoryError::Invalid)?;
                self.release_outputs(id, &version).await?
            }
            _ => return Err(RepositoryError::Invalid),
        };
        let count = outputs
            .iter()
            .find(|o| o.output_id == output_id && o.primary && o.instructions)
            .ok_or(RepositoryError::NotFound)?
            .instruction_count();
        let permit = SLOTS
            .acquire()
            .await
            .map_err(|_| RepositoryError::Unavailable)?;
        let mut pages = Vec::new();
        for n in 1..=count {
            let page = (Page::Instructions(n), false);
            let svg = self.sheet(id, &revision, output_id, page).await?;
            if svg.len() > crate::render::MAX_INSTRUCTIONS_SVG_BYTES {
                return Err(RepositoryError::Corrupt);
            }
            pages.push(svg);
        }
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            crate::pdf::instructions(&pages).map_err(|_| RepositoryError::Corrupt)
        })
        .await
        .map_err(|_| RepositoryError::Unavailable)?
    }

    async fn page_output(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
        (page, png): (Page, bool),
    ) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        if !page.declared(&resolve_output(&model, output_id)?) {
            return Err(RepositoryError::NotFound);
        }
        self.sheet(model_id, revision, output_id, (page, png)).await
    }

    /// Reads a sheet in the newest style that is complete for this revision.
    async fn sheet(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
        (page, png): (Page, bool),
    ) -> Result<Bytes, RepositoryError> {
        for style in (FIRST_REDRAWN_STYLE..=SHEET_STYLE).rev() {
            let key = match self.sheet_marker(model_id, revision, style).await? {
                None => continue,
                Some(SheetMarker { redrawn: false }) => break,
                Some(SheetMarker { redrawn: true }) => {
                    page.redrawn_key(model_id, revision, style, (output_id, png))
                }
            };
            return Ok(self.store.get(&key).await?.bytes);
        }
        let key = page.key(model_id, revision, output_id, png);
        Ok(self.store.get(&key).await?.bytes)
    }

    async fn sheet_marker(
        &self,
        model_id: &str,
        revision: &str,
        style: u32,
    ) -> Result<Option<SheetMarker>, RepositoryError> {
        match self
            .store
            .get(&sheet_marker_key(model_id, revision, style))
            .await
        {
            Ok(stored) => serde_json::from_slice(&stored.bytes)
                .map(Some)
                .map_err(|_| RepositoryError::Corrupt),
            Err(StorageError::NotFound) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn mark_sheets(
        &self,
        model_id: &str,
        revision: &str,
        redrawn: bool,
    ) -> Result<(), RepositoryError> {
        let marker =
            serde_json::to_vec(&SheetMarker { redrawn }).map_err(|_| RepositoryError::Corrupt)?;
        self.put_immutable(
            &sheet_marker_key(model_id, revision, SHEET_STYLE),
            marker.into(),
        )
        .await
    }

    /// Lists current and released revisions whose sheets predate the current style.
    pub(crate) async fn outdated_sheets(&self) -> Result<Vec<(String, String)>, RepositoryError> {
        let mut outdated = Vec::new();
        for key in self.model_keys().await? {
            // Startup reconciliation already reports a model that cannot be read.
            let Ok(LoadedModel { record: model, .. }) = self.load_model_key(&key).await else {
                continue;
            };
            let mut revisions = std::collections::BTreeSet::new();
            if !model.current_successful_source_revision.is_empty() {
                revisions.insert(model.current_successful_source_revision.clone());
            }
            match self.list_model_releases(&model.id).await {
                Ok(releases) => {
                    revisions.extend(releases.into_iter().map(|item| item.project_revision));
                }
                Err(error) => tracing::warn!(
                    repository.error.kind = error.kind(),
                    "released sheets skipped by redraw"
                ),
            }
            for revision in revisions {
                let has_sheets = self
                    .load_output_manifest(&model.id, &revision)
                    .await
                    .is_ok_and(|manifest| {
                        manifest
                            .outputs
                            .iter()
                            .any(|output| output.pages().next().is_some())
                    });
                if has_sheets
                    && self
                        .sheet_marker(&model.id, &revision, SHEET_STYLE)
                        .await?
                        .is_none()
                {
                    outdated.push((model.id.clone(), revision));
                }
            }
        }
        Ok(outdated)
    }

    /// Stores one redrawn set beside the original sheets. The marker makes the set visible.
    pub(crate) async fn store_redrawn_sheets(
        &self,
        model_id: &str,
        revision: &str,
        sheets: Vec<RedrawnSheet>,
    ) -> Result<(), RepositoryError> {
        let manifest = self.load_output_manifest(model_id, revision).await?;
        let expected = manifest
            .outputs
            .iter()
            .flat_map(|output| output.pages().map(|page| (output.output_id.as_str(), page)));
        if !expected.eq(sheets
            .iter()
            .map(|sheet| (sheet.output_id.as_str(), sheet.page)))
        {
            return Err(RepositoryError::Conflict);
        }
        self.put_redrawn_sheets(model_id, revision, sheets).await
    }

    async fn put_redrawn_sheets(
        &self,
        model_id: &str,
        revision: &str,
        sheets: Vec<RedrawnSheet>,
    ) -> Result<(), RepositoryError> {
        for sheet in sheets {
            for (png, bytes) in [(false, sheet.svg), (true, sheet.png)] {
                let key = sheet.page.redrawn_key(
                    model_id,
                    revision,
                    SHEET_STYLE,
                    (&sheet.output_id, png),
                );
                // Only the marker is final: an interrupted redraw may have left other bytes here.
                self.store.put(&key, bytes, PutCondition::Any).await?;
            }
        }
        self.mark_sheets(model_id, revision, true).await
    }

    pub(crate) async fn release_drawing_output(
        &self,
        model_id: &str,
        version: &semver::Version,
        output_id: &str,
        png: bool,
    ) -> Result<Bytes, RepositoryError> {
        self.release_page_output(model_id, version, output_id, (Page::Drawing, png))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn release_instructions_output(
        &self,
        model_id: &str,
        version: &semver::Version,
        output_id: &str,
        page: u8,
        png: bool,
    ) -> Result<Bytes, RepositoryError> {
        self.release_page_output(
            model_id,
            version,
            output_id,
            (Page::Instructions(page), png),
        )
        .await
    }

    async fn release_page_output(
        &self,
        model_id: &str,
        version: &semver::Version,
        output_id: &str,
        (page, png): (Page, bool),
    ) -> Result<Bytes, RepositoryError> {
        let (revision, outputs) = self.release_outputs(model_id, version).await?;
        if !outputs
            .iter()
            .any(|output| output.output_id == output_id && page.declared(output))
        {
            return Err(RepositoryError::NotFound);
        }
        self.sheet(model_id, &revision, output_id, (page, png))
            .await
    }

    pub async fn cached_stl(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
    ) -> Result<Option<Bytes>, RepositoryError> {
        let _guard = self.mutations.lock().await;
        let model = self.current_model(model_id, revision).await?;
        resolve_output(&model, output_id)?;
        match self
            .store
            .get(&output_stl_key(model_id, revision, output_id))
            .await
        {
            Ok(object) => Ok(Some(object.bytes)),
            Err(StorageError::NotFound) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn cache_stl(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
        bytes: Bytes,
    ) -> Result<(), RepositoryError> {
        let _guard = self.mutations.lock().await;
        let model = self.current_model(model_id, revision).await?;
        resolve_output(&model, output_id)?;
        self.put_immutable(&output_stl_key(model_id, revision, output_id), bytes)
            .await
    }

    pub async fn preview(&self, model_id: &str, revision: &str) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        let primary = model.primary_output()?;
        self.preview_output(model_id, revision, &primary.output_id)
            .await
    }

    pub async fn preview_output(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
    ) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        resolve_output(&model, output_id)?;
        let key = output_preview_key(model_id, revision, output_id);
        Ok(self.store.get(&key).await?.bytes)
    }

    pub async fn projection_image(
        &self,
        model_id: &str,
        revision: &str,
        projection: TechnicalProjection,
    ) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        let primary = model.primary_output()?;
        self.output_projection_image(model_id, revision, &primary.output_id, projection)
            .await
    }

    pub async fn output_projection_image(
        &self,
        model_id: &str,
        revision: &str,
        output_id: &str,
        projection: TechnicalProjection,
    ) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        resolve_output(&model, output_id)?;
        let key = output_projection_key(model_id, revision, output_id, projection);
        Ok(self.store.get(&key).await?.bytes)
    }

    pub async fn shaded_projection_image(
        &self,
        model_id: &str,
        revision: &str,
        projection: TechnicalProjection,
    ) -> Result<Bytes, RepositoryError> {
        let model = self.current_model(model_id, revision).await?;
        let primary = model.primary_output()?;
        let key = output_shaded_projection_key(model_id, revision, &primary.output_id, projection);
        Ok(self.store.get(&key).await?.bytes)
    }

    pub(crate) async fn current_model(
        &self,
        model_id: &str,
        revision: &str,
    ) -> Result<ModelRecord, RepositoryError> {
        validate_revision(revision)?;
        let model = self.get_model(model_id).await?.record;
        if model.current_successful_source_revision != revision {
            return Err(RepositoryError::NotFound);
        }
        Ok(model)
    }

    pub async fn cached_view_image(
        &self,
        model_id: &str,
        identity: &ViewRenderIdentity,
    ) -> Result<Bytes, RepositoryError> {
        validate_revision(&identity.revision)?;
        validate_model_id(model_id)?;
        validate_model_id(&identity.output_id)?;
        validate_id(&identity.view_id)?;
        validate_id(&identity.view_etag)?;
        let model = self.get_model(model_id).await?.record;
        if model.current_successful_source_revision != identity.revision {
            return Err(RepositoryError::NotFound);
        }
        let primary = model.primary_output()?;
        if primary.output_id != identity.output_id {
            return Err(RepositoryError::NotFound);
        }
        let key = output_view_render_key(
            model_id,
            &identity.revision,
            &identity.output_id,
            &identity.view_id,
            &identity.view_etag,
        );
        Ok(self.store.get(&key).await?.bytes)
    }

    pub async fn complete_view_render(
        &self,
        model_id: &str,
        identity: &ViewRenderIdentity,
        image: Bytes,
    ) -> Result<(), RepositoryError> {
        validate_revision(&identity.revision)?;
        validate_model_id(model_id)?;
        validate_model_id(&identity.output_id)?;
        validate_id(&identity.view_id)?;
        validate_id(&identity.view_etag)?;
        let _guard = self.mutations.lock().await;
        let model = self.get_model(model_id).await?.record;
        if model.current_successful_source_revision != identity.revision {
            return Err(RepositoryError::Conflict);
        }
        let primary = model.primary_output()?;
        if primary.output_id != identity.output_id {
            return Err(RepositoryError::Conflict);
        }
        let view = self.get_view(model_id, &identity.view_id).await?.record;
        if view.etag != identity.view_etag {
            return Err(RepositoryError::Conflict);
        }
        let key = output_view_render_key(
            model_id,
            &identity.revision,
            &identity.output_id,
            &identity.view_id,
            &identity.view_etag,
        );
        self.put_immutable(&key, image).await
    }

    pub async fn reconcile(&self) -> Result<Vec<(String, String)>, RepositoryError> {
        let _guard = self.mutations.lock().await;
        let mut jobs = Vec::new();
        for key in self.model_keys().await? {
            let loaded = match self.load_model_key(&key).await {
                Ok(model) => model,
                Err(
                    RepositoryError::Invalid | RepositoryError::Corrupt | RepositoryError::NotFound,
                ) => {
                    tracing::warn!("model excluded from startup reconciliation: invalid metadata");
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Err(error) = self.validate_graph(&loaded.record).await {
                match error {
                    RepositoryError::Invalid
                    | RepositoryError::Corrupt
                    | RepositoryError::NotFound => {
                        tracing::warn!(
                            "model excluded from startup reconciliation: invalid object graph"
                        );
                        continue;
                    }
                    error => return Err(error),
                }
            }
            let mut model = loaded.record;
            match model.render_state {
                StoredRenderState::Pending => {
                    jobs.push((model.id, model.desired_source_revision));
                }
                StoredRenderState::Rendering => {
                    model.render_state = StoredRenderState::Pending;
                    self.save_model(&model, PutCondition::Matches(loaded.storage_etag))
                        .await?;
                    jobs.push((model.id, model.desired_source_revision));
                }
                StoredRenderState::Ready | StoredRenderState::Failed => {}
            }
        }
        Ok(jobs)
    }

    async fn model_keys(&self) -> Result<Vec<String>, RepositoryError> {
        Ok(self
            .store
            .list("models/")
            .await?
            .into_iter()
            .filter(|key| key.ends_with("/model.json"))
            .collect())
    }

    async fn load_model_key(&self, key: &str) -> Result<LoadedModel, RepositoryError> {
        let model_id = key
            .strip_prefix("models/")
            .and_then(|key| key.strip_suffix("/model.json"))
            .filter(|model_id| !model_id.contains('/'))
            .ok_or(RepositoryError::Corrupt)?;
        let (stored, storage_etag) = self.load_json::<StoredModel>(key).await?;
        let StoredModel::Active(record) = stored else {
            return Err(RepositoryError::NotFound);
        };
        validate_model_record(&record, model_id)?;
        validate_post_cutover_model_record(&record)?;
        Ok(LoadedModel {
            record: *record,
            storage_etag,
        })
    }

    async fn validate_graph(&self, model: &ModelRecord) -> Result<(), RepositoryError> {
        self.get_project(&model.id, &model.desired_source_revision)
            .await?;
        if !model.current_successful_source_revision.is_empty() {
            if model.current_successful_source_revision != model.desired_source_revision {
                self.get_project(&model.id, &model.current_successful_source_revision)
                    .await?;
            }
            self.validate_multipart_graph(model).await?;
        }
        if !model.default_view_id.is_empty() {
            self.get_view(&model.id, &model.default_view_id).await?;
        }
        Ok(())
    }

    async fn validate_multipart_graph(&self, model: &ModelRecord) -> Result<(), RepositoryError> {
        let revision = &model.current_successful_source_revision;
        let manifest = self.load_output_manifest(&model.id, revision).await?;
        if manifest.outputs != model.current_successful_outputs {
            return Err(RepositoryError::Corrupt);
        }
        for output in &manifest.outputs {
            let output_id = &output.output_id;
            self.store
                .get(&output_geometry_key(&model.id, revision, output_id))
                .await?;
            self.store
                .get(&output_preview_key(&model.id, revision, output_id))
                .await?;
            for page in output.pages() {
                for png in [false, true] {
                    self.store
                        .get(&page.key(&model.id, revision, output_id, png))
                        .await?;
                }
            }
            for projection in TechnicalProjection::ALL {
                self.store
                    .get(&output_projection_key(
                        &model.id, revision, output_id, projection,
                    ))
                    .await?;
                if output.primary {
                    self.store
                        .get(&output_shaded_projection_key(
                            &model.id, revision, output_id, projection,
                        ))
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn load_output_manifest(
        &self,
        model_id: &str,
        revision: &str,
    ) -> Result<OutputManifest, RepositoryError> {
        let stored = self
            .store
            .get(&outputs_manifest_key(model_id, revision))
            .await?;
        let manifest: OutputManifest =
            serde_json::from_slice(&stored.bytes).map_err(|_| RepositoryError::Corrupt)?;
        if manifest.format != OutputManifest::FORMAT || manifest.canonical_bytes()? != stored.bytes
        {
            return Err(RepositoryError::Corrupt);
        }
        validate_output_summaries(&manifest.outputs)?;
        Ok(manifest)
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_render(
        &self,
        model_id: &str,
        revision: &str,
        state: StoredRenderState,
        successful_revision: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), RepositoryError> {
        let _guard = self.mutations.lock().await;
        let loaded = self.get_model(model_id).await?;
        if loaded.record.desired_source_revision != revision {
            return Ok(());
        }
        let mut record = loaded.record;
        record.render_state = state;
        if let Some(revision) = successful_revision {
            record.current_successful_source_revision = revision.to_owned();
        }
        if let Some(error) = error {
            record.render_error = error.to_owned();
        }
        self.save_model(&record, PutCondition::Matches(loaded.storage_etag))
            .await
    }

    async fn save_model(
        &self,
        record: &ModelRecord,
        condition: PutCondition,
    ) -> Result<(), RepositoryError> {
        self.put_json(&model_key(&record.id), record, condition)
            .await?;
        self.changes.push(
            &record.id,
            serde_json::json!({
                "kind":"model","state":record.render_state,"revision":record.desired_source_revision
            }),
        );
        Ok(())
    }

    async fn load_json<T: for<'de> Deserialize<'de>>(
        &self,
        key: &str,
    ) -> Result<(T, String), RepositoryError> {
        let object = self.store.get(key).await?;
        let value = serde_json::from_slice(&object.bytes).map_err(|_| RepositoryError::Corrupt)?;
        Ok((value, object.etag))
    }

    async fn put_json<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        condition: PutCondition,
    ) -> Result<String, RepositoryError> {
        let bytes = serde_json::to_vec(value).map_err(|_| RepositoryError::Corrupt)?;
        self.store
            .put(key, Bytes::from(bytes), condition)
            .await
            .map_err(Into::into)
    }
}

pub(crate) fn validate_model_record(
    record: &ModelRecord,
    expected_id: &str,
) -> Result<(), RepositoryError> {
    let invalid_fields = validate_model_id(expected_id).is_err()
        || validate_model_id(&record.id).is_err()
        || validate_name(&record.name).is_err()
        || validate_revision(&record.desired_source_revision).is_err()
        || (!record.current_successful_source_revision.is_empty()
            && validate_revision(&record.current_successful_source_revision).is_err())
        || (!record.default_view_id.is_empty() && validate_id(&record.default_view_id).is_err());
    if invalid_fields
        || record.id != expected_id
        || record.render_error.len() > MAX_ERROR_BYTES
        || record.render_error.chars().any(char::is_control)
        || validate_timestamp(record.updated_at).is_err()
        || record
            .current_successful_facts
            .is_some_and(|facts| validate_geometry_facts(facts).is_err())
        || validate_output_summaries(&record.current_successful_outputs).is_err()
        || (record.current_successful_source_revision.is_empty()
            && record.current_successful_facts.is_some())
        || (!record.current_successful_source_revision.is_empty()
            && record.current_successful_facts.is_none())
        || (!record.current_successful_outputs.is_empty()
            && record.current_successful_facts
                != record
                    .current_successful_outputs
                    .iter()
                    .find(|output| output.primary)
                    .map(|output| output.facts))
        || (record.render_state != StoredRenderState::Failed && !record.render_error.is_empty())
        || (record.render_state == StoredRenderState::Failed && record.render_error.is_empty())
        || (record.render_state == StoredRenderState::Ready
            && record.current_successful_source_revision != record.desired_source_revision)
    {
        return Err(RepositoryError::Corrupt);
    }
    Ok(())
}

const fn validate_post_cutover_model_record(record: &ModelRecord) -> Result<(), RepositoryError> {
    if !record.current_successful_source_revision.is_empty()
        && record.current_successful_outputs.is_empty()
    {
        return Err(RepositoryError::Corrupt);
    }
    Ok(())
}

pub(crate) fn validate_geometry_facts(facts: GeometryFactsRecord) -> Result<(), RepositoryError> {
    let values = [
        facts.volume_cubic_millimeters,
        facts.size_millimeters.x,
        facts.size_millimeters.y,
        facts.size_millimeters.z,
    ];
    if values
        .iter()
        .all(|value| value.is_finite() && *value >= 0.0)
    {
        Ok(())
    } else {
        Err(RepositoryError::Corrupt)
    }
}

fn can_complete_render(
    record: &ModelRecord,
    revision: &str,
    outputs: &[ModelOutputSummaryRecord],
) -> bool {
    if record.desired_source_revision != revision {
        return false;
    }
    match record.render_state {
        StoredRenderState::Pending | StoredRenderState::Rendering => true,
        StoredRenderState::Ready => {
            record.current_successful_source_revision == revision
                && record.current_successful_outputs == outputs
        }
        StoredRenderState::Failed => false,
    }
}

pub(crate) fn validate_output_summaries(
    outputs: &[ModelOutputSummaryRecord],
) -> Result<(), RepositoryError> {
    if outputs.is_empty() {
        return Ok(());
    }
    if outputs.len() > 64 || outputs.iter().filter(|output| output.primary).count() != 1 {
        return Err(RepositoryError::Corrupt);
    }
    let mut ids = std::collections::HashSet::with_capacity(outputs.len());
    for output in outputs {
        validate_model_id(&output.output_id).map_err(|_| RepositoryError::Corrupt)?;
        validate_geometry_facts(output.facts)?;
        if (output.instructions && !output.primary)
            || output
                .instruction_pages
                .is_some_and(|count| !output.instructions || !(2..=8).contains(&count))
            || !ids.insert(&output.output_id)
        {
            return Err(RepositoryError::Corrupt);
        }
    }
    Ok(())
}

fn validate_rendered_output(
    output: &RenderedOutput,
) -> Result<Vec<ModelOutputSummaryRecord>, RepositoryError> {
    if output.outputs.is_empty() || output.outputs.len() > 64 {
        return Err(RepositoryError::Corrupt);
    }
    let summaries = output
        .outputs
        .iter()
        .map(|output| output.summary.clone())
        .collect::<Vec<_>>();
    validate_output_summaries(&summaries)?;
    for output in &output.outputs {
        if output.summary.primary != output.shaded.is_some()
            || output.summary.drawing != output.drawing.is_some()
            || usize::from(output.summary.instruction_count()) != output.instructions.len()
        {
            return Err(RepositoryError::Corrupt);
        }
    }
    let manifest = OutputManifest {
        format: OutputManifest::FORMAT.to_owned(),
        outputs: summaries.clone(),
    };
    if manifest.canonical_bytes()? != output.manifest {
        return Err(RepositoryError::Corrupt);
    }
    Ok(summaries)
}

fn resolve_output(
    model: &ModelRecord,
    output_id: &str,
) -> Result<ModelOutputSummaryRecord, RepositoryError> {
    validate_model_id(output_id)?;
    model
        .effective_outputs()
        .into_iter()
        .find(|output| output.output_id == output_id)
        .ok_or(RepositoryError::NotFound)
}

const MIN_TIMESTAMP_SECONDS: i64 = -62_135_596_800;
const MAX_TIMESTAMP_SECONDS: i64 = 253_402_300_799;

fn validate_timestamp(timestamp: TimestampRecord) -> Result<(), RepositoryError> {
    if (MIN_TIMESTAMP_SECONDS..=MAX_TIMESTAMP_SECONDS).contains(&timestamp.seconds)
        && (0..1_000_000_000).contains(&timestamp.nanos)
    {
        Ok(())
    } else {
        Err(RepositoryError::Corrupt)
    }
}

fn mutation_timestamp(
    previous: Option<TimestampRecord>,
) -> Result<TimestampRecord, RepositoryError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| RepositoryError::Unavailable)?;
    let seconds = i64::try_from(duration.as_secs()).map_err(|_| RepositoryError::Unavailable)?;
    let nanos = i32::try_from(duration.subsec_nanos()).expect("nanoseconds fit in i32");
    let mut timestamp = TimestampRecord { seconds, nanos };
    if previous.is_some_and(|previous| timestamp <= previous) {
        let previous = previous.expect("checked as present");
        timestamp = if previous.nanos < 999_999_999 {
            TimestampRecord {
                seconds: previous.seconds,
                nanos: previous.nanos + 1,
            }
        } else {
            TimestampRecord {
                seconds: previous
                    .seconds
                    .checked_add(1)
                    .ok_or(RepositoryError::Unavailable)?,
                nanos: 0,
            }
        };
    }
    validate_timestamp(timestamp).map_err(|_| RepositoryError::Unavailable)?;
    Ok(timestamp)
}

pub(crate) fn validate_view_record(
    record: &ViewRecord,
    expected_id: &str,
) -> Result<(), RepositoryError> {
    let invalid_fields = validate_id(expected_id).is_err()
        || validate_id(&record.id).is_err()
        || validate_name(&record.name).is_err()
        || validate_id(&record.etag).is_err();
    let projection =
        Projection::try_from(record.projection).map_err(|_| RepositoryError::Corrupt)?;
    let finite = record
        .target
        .iter()
        .chain(&record.rotation)
        .all(|value| value.is_finite())
        && record.distance.is_finite()
        && record.field_of_view_degrees.is_finite()
        && record.orthographic_scale.is_finite();
    let rotation_magnitude = record
        .rotation
        .iter()
        .map(|value| value * value)
        .sum::<f64>()
        .sqrt();
    if invalid_fields
        || record.id != expected_id
        || !finite
        || record.distance <= 0.0
        || !rotation_magnitude.is_finite()
        || rotation_magnitude <= f64::EPSILON
        || matches!(
            projection,
            Projection::Perspective
                if record.field_of_view_degrees <= 0.0
                    || record.field_of_view_degrees >= 180.0
        )
        || matches!(projection, Projection::Orthographic if record.orthographic_scale <= 0.0)
    {
        return Err(RepositoryError::Corrupt);
    }
    Ok(())
}

fn validate_view(view: ViewDraft, id: String) -> Result<ViewRecord, RepositoryError> {
    validate_name(&view.name)?;
    let [qx, qy, qz, qw] = view.rotation;
    if view
        .target
        .iter()
        .chain(&view.rotation)
        .any(|value| !value.is_finite())
        || !view.distance.is_finite()
        || view.distance <= 0.0
    {
        return Err(RepositoryError::Invalid);
    }
    let magnitude = qx
        .mul_add(qx, qy.mul_add(qy, qz.mul_add(qz, qw * qw)))
        .sqrt();
    if !magnitude.is_finite() || magnitude <= f64::EPSILON {
        return Err(RepositoryError::Invalid);
    }
    let projection = view.projection.ok_or(RepositoryError::Invalid)?;
    match projection {
        Projection::Perspective
            if !view.field_of_view_degrees.is_finite()
                || view.field_of_view_degrees <= 0.0
                || view.field_of_view_degrees >= 180.0 =>
        {
            return Err(RepositoryError::Invalid);
        }
        Projection::Orthographic
            if !view.orthographic_scale.is_finite() || view.orthographic_scale <= 0.0 =>
        {
            return Err(RepositoryError::Invalid);
        }
        _ => {}
    }
    Ok(ViewRecord {
        id,
        name: view.name,
        target: view.target,
        rotation: view.rotation.map(|component| component / magnitude),
        projection: projection as i32,
        distance: view.distance,
        field_of_view_degrees: view.field_of_view_degrees,
        orthographic_scale: view.orthographic_scale,
        etag: uuid::Uuid::new_v4().to_string(),
    })
}

pub fn validate_id(id: &str) -> Result<(), RepositoryError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Err(RepositoryError::Invalid)
    } else {
        Ok(())
    }
}

pub fn validate_model_id(id: &str) -> Result<(), RepositoryError> {
    if id.is_empty()
        || id.len() > 64
        || id.starts_with('-')
        || id.ends_with('-')
        || id.as_bytes().windows(2).any(|pair| pair == b"--")
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        Err(RepositoryError::Invalid)
    } else {
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), RepositoryError> {
    if name.trim().is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
        Err(RepositoryError::Invalid)
    } else {
        Ok(())
    }
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    let mut end = value.len().min(max_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

const fn validate_source(source: &[u8]) -> Result<(), RepositoryError> {
    if source.is_empty() || source.len() > MAX_SOURCE_BYTES || std::str::from_utf8(source).is_err()
    {
        Err(RepositoryError::Invalid)
    } else {
        Ok(())
    }
}

#[cfg(test)]
fn source_revision(source: &[u8]) -> String {
    project::ProjectBundle::single_source(source)
        .expect("validated source")
        .digest()
        .expect("canonical bundle")
}

fn validate_revision(revision: &str) -> Result<(), RepositoryError> {
    if revision.len() == 64
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(RepositoryError::Invalid)
    }
}

#[must_use]
pub fn model_key(model_id: &str) -> String {
    format!("models/{model_id}/model.json")
}
#[must_use]
pub fn source_key(model_id: &str, revision: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/source.py")
}
#[must_use]
pub fn geometry_key(model_id: &str, revision: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/model.glb")
}
#[must_use]
pub fn preview_key(model_id: &str, revision: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/preview.svg")
}
#[must_use]
pub fn outputs_manifest_key(model_id: &str, revision: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/outputs.json")
}
#[must_use]
pub fn output_geometry_key(model_id: &str, revision: &str, output_id: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/outputs/{output_id}/model.glb")
}

/// Raise this when `renderer/sheet.py`, `drawing.py` or `page.py` changes how sheets look.
/// Finished models then get new sheets at the next start.
pub(crate) const SHEET_STYLE: u32 = 2;
const FIRST_REDRAWN_STYLE: u32 = 2;

/// Says that a revision has a complete set of sheets in one style.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SheetMarker {
    /// False when the revision's own render already used the style.
    redrawn: bool,
}

pub(crate) struct RedrawnSheet {
    pub output_id: String,
    pub page: Page,
    pub svg: Bytes,
    pub png: Bytes,
}

fn sheet_marker_key(model_id: &str, revision: &str, style: u32) -> String {
    format!("models/{model_id}/revisions/{revision}/sheets/{style}/complete.json")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Page {
    Drawing,
    Instructions(u8),
}

impl Page {
    fn declared(self, output: &ModelOutputSummaryRecord) -> bool {
        output.pages().any(|page| page == self)
    }

    pub(crate) fn filename(self, png: bool) -> String {
        let extension = if png { "png" } else { "svg" };
        match self {
            Self::Drawing => format!("drawing.{extension}"),
            Self::Instructions(1) => format!("instructions.{extension}"),
            Self::Instructions(page) => format!("instructions-{page}.{extension}"),
        }
    }

    fn key(self, model_id: &str, revision: &str, output_id: &str, png: bool) -> String {
        let file = self.filename(png);
        format!("models/{model_id}/revisions/{revision}/outputs/{output_id}/{file}")
    }

    fn redrawn_key(
        self,
        model_id: &str,
        revision: &str,
        style: u32,
        (output_id, png): (&str, bool),
    ) -> String {
        let file = self.filename(png);
        format!("models/{model_id}/revisions/{revision}/sheets/{style}/{output_id}/{file}")
    }
}
#[must_use]
pub fn output_stl_key(model_id: &str, revision: &str, output_id: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/outputs/{output_id}/exports/stl-v1/model.stl")
}
#[must_use]
pub fn output_preview_key(model_id: &str, revision: &str, output_id: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/outputs/{output_id}/preview.svg")
}
#[must_use]
pub fn output_projection_key(
    model_id: &str,
    revision: &str,
    output_id: &str,
    projection: TechnicalProjection,
) -> String {
    format!(
        "models/{model_id}/revisions/{revision}/outputs/{output_id}/projections/{}.png",
        projection.as_str()
    )
}
#[must_use]
pub fn output_shaded_projection_key(
    model_id: &str,
    revision: &str,
    output_id: &str,
    projection: TechnicalProjection,
) -> String {
    format!(
        "models/{model_id}/revisions/{revision}/outputs/{output_id}/renders/three-v2/canonical/{}.png",
        projection.as_str()
    )
}
#[must_use]
pub fn output_view_render_key(
    model_id: &str,
    revision: &str,
    output_id: &str,
    view_id: &str,
    etag: &str,
) -> String {
    format!(
        "models/{model_id}/revisions/{revision}/outputs/{output_id}/renders/three-v2/views/{view_id}/{etag}.png"
    )
}
#[must_use]
pub fn projection_key(model_id: &str, revision: &str, projection: TechnicalProjection) -> String {
    format!(
        "models/{model_id}/revisions/{revision}/projections/{}.png",
        projection.as_str()
    )
}
#[must_use]
pub fn shaded_projection_key(
    model_id: &str,
    revision: &str,
    projection: TechnicalProjection,
) -> String {
    format!(
        "models/{model_id}/revisions/{revision}/renders/three-v2/canonical/{}.png",
        projection.as_str()
    )
}
#[must_use]
pub fn view_render_key(model_id: &str, revision: &str, view_id: &str, etag: &str) -> String {
    format!("models/{model_id}/revisions/{revision}/renders/three-v2/views/{view_id}/{etag}.png")
}
#[must_use]
pub fn view_key(model_id: &str, view_id: &str) -> String {
    format!("models/{model_id}/views/{view_id}.json")
}

#[allow(dead_code)]
const DEFAULT_RENDER_TIMEOUT: Duration = Duration::from_mins(2);

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use async_trait::async_trait;

    use super::*;
    use crate::storage::{InMemoryObjectStore, StoredObject};

    #[derive(Debug, Default)]
    struct FailingStore {
        inner: InMemoryObjectStore,
        reject_reads: AtomicBool,
        fail_ready: AtomicBool,
        fail_model_put: AtomicBool,
        fail_projection_put: AtomicBool,
        fail_shaded_put: AtomicBool,
        fail_delete: AtomicBool,
        fail_exact_put: Mutex<Option<String>>,
        exact_put_failures: Mutex<Vec<String>>,
    }

    impl FailingStore {
        fn fail_next_put_for(&self, key: String) {
            *self.fail_exact_put.lock().expect("exact failure lock") = Some(key);
        }

        fn exact_put_failures(&self) -> Vec<String> {
            self.exact_put_failures
                .lock()
                .expect("failure record lock")
                .clone()
        }
    }

    #[async_trait]
    impl ObjectStore for FailingStore {
        async fn get(&self, key: &str) -> Result<StoredObject, StorageError> {
            assert!(!self.reject_reads.load(Ordering::SeqCst));
            self.inner.get(key).await
        }

        async fn list(&self, prefix: &str) -> Result<Vec<String>, StorageError> {
            assert!(!self.reject_reads.load(Ordering::SeqCst));
            self.inner.list(prefix).await
        }

        async fn put(
            &self,
            key: &str,
            bytes: Bytes,
            condition: PutCondition,
        ) -> Result<String, StorageError> {
            let fail_exact = {
                let mut target = self.fail_exact_put.lock().expect("exact failure lock");
                if target.as_deref() == Some(key) {
                    target.take();
                    true
                } else {
                    false
                }
            };
            if fail_exact {
                self.exact_put_failures
                    .lock()
                    .expect("failure record lock")
                    .push(key.to_owned());
                return Err(StorageError::Unavailable);
            }
            if key.ends_with("/model.json") && self.fail_model_put.swap(false, Ordering::SeqCst) {
                return Err(StorageError::Unavailable);
            }
            if key.contains("/projections/")
                && self.fail_projection_put.swap(false, Ordering::SeqCst)
            {
                return Err(StorageError::Unavailable);
            }
            if key.contains("/renders/three-v2/canonical/")
                && self.fail_shaded_put.swap(false, Ordering::SeqCst)
            {
                return Err(StorageError::Unavailable);
            }
            self.inner.put(key, bytes, condition).await
        }

        async fn delete(&self, key: &str, expected_etag: &str) -> Result<(), StorageError> {
            if self.fail_delete.swap(false, Ordering::SeqCst) {
                return Err(StorageError::Unavailable);
            }
            self.inner.delete(key, expected_etag).await
        }

        async fn ready(&self) -> Result<(), StorageError> {
            if self.fail_ready.load(Ordering::SeqCst) {
                return Err(StorageError::Unavailable);
            }
            self.inner.ready().await
        }
    }

    fn repository() -> Repository {
        Repository::new(Arc::new(InMemoryObjectStore::default()))
    }

    fn rendered(glb: &'static [u8]) -> RenderedOutput {
        let summary = ModelOutputSummaryRecord {
            drawing: false,
            instructions: false,
            instruction_pages: None,
            printable: None,
            output_id: "primary".to_owned(),
            role: OutputRoleRecord::Assembly,
            primary: true,
            facts: GeometryFactsRecord {
                volume_cubic_millimeters: 24.0,
                size_millimeters: GeometrySizeRecord {
                    x: 2.0,
                    y: 3.0,
                    z: 4.0,
                },
            },
        };
        let manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: vec![summary.clone()],
        }
        .canonical_bytes()
        .expect("manifest");
        RenderedOutput {
            manifest,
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

    fn multipart_rendered() -> RenderedOutput {
        let mut primary = rendered(b"assembly").outputs.remove(0);
        primary.summary.output_id = "assembly".to_owned();
        let secondary = RenderedModelOutput {
            drawing: None,
            instructions: Vec::new(),
            summary: ModelOutputSummaryRecord {
                drawing: false,
                instructions: false,
                instruction_pages: None,
                printable: None,
                output_id: "fastener".to_owned(),
                role: OutputRoleRecord::Part,
                primary: false,
                facts: GeometryFactsRecord {
                    volume_cubic_millimeters: 1.0,
                    size_millimeters: GeometrySizeRecord {
                        x: 1.0,
                        y: 1.0,
                        z: 1.0,
                    },
                },
            },
            glb: Bytes::from_static(b"fastener"),
            preview: Bytes::from_static(b"<svg id=\"fastener\"></svg>"),
            projections: TechnicalProjectionImages::all(Bytes::from_static(b"fastener-png")),
            shaded: None,
        };
        let outputs = vec![secondary, primary];
        let manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: outputs
                .iter()
                .map(|output| output.summary.clone())
                .collect(),
        }
        .canonical_bytes()
        .expect("manifest");
        RenderedOutput { manifest, outputs }
    }

    fn replacement_multipart_rendered() -> RenderedOutput {
        let mut rendered = multipart_rendered();
        for (index, output) in rendered.outputs.iter_mut().enumerate() {
            output.summary.facts.volume_cubic_millimeters += 100.0;
            output.glb = Bytes::from(format!("replacement-glb-{index}"));
            output.preview = Bytes::from(format!("<svg id=\"replacement-{index}\"></svg>"));
            output.projections = TechnicalProjectionImages::all(Bytes::from(format!(
                "replacement-technical-{index}"
            )));
            if output.summary.primary {
                output.shaded = Some(ShadedProjectionImages::all(Bytes::from(format!(
                    "replacement-shaded-{index}"
                ))));
            }
        }
        rendered.manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: rendered
                .outputs
                .iter()
                .map(|output| output.summary.clone())
                .collect(),
        }
        .canonical_bytes()
        .expect("replacement manifest");
        rendered
    }

    #[test]
    fn output_manifest_rejects_unknown_members() {
        let top_level = br#"{"format":"faktory-outputs-v1","outputs":[],"extra":true}"#;
        assert!(serde_json::from_slice::<OutputManifest>(top_level).is_err());

        let summary = br#"{"format":"faktory-outputs-v1","outputs":[{"output_id":"primary","role":"assembly","primary":true,"facts":{"volume_cubic_millimeters":1.0,"size_millimeters":{"x":1.0,"y":1.0,"z":1.0}},"extra":true}]}"#;
        assert!(serde_json::from_slice::<OutputManifest>(summary).is_err());
    }

    fn assert_python_cad_manifest_roundtrip(
        bytes: &'static [u8],
        facts_bytes: &[u8],
        expected: [f64; 4],
    ) {
        let manifest: OutputManifest = serde_json::from_slice(bytes).expect("Python manifest");
        let facts = manifest.outputs[0].facts;
        for (actual, expected) in [
            facts.volume_cubic_millimeters,
            facts.size_millimeters.x,
            facts.size_millimeters.y,
            facts.size_millimeters.z,
        ]
        .into_iter()
        .zip(expected)
        {
            assert_eq!(actual.to_bits(), expected.to_bits());
        }
        let worker_facts: GeometryFactsRecord =
            serde_json::from_slice(facts_bytes).expect("Python facts");
        assert_eq!(worker_facts, facts);
        validate_output_summaries(&manifest.outputs).expect("valid Python summaries");
        let canonical = manifest.canonical_bytes().expect("canonical manifest");
        assert_eq!(canonical.as_ref(), bytes);
        assert_eq!(canonical.last(), Some(&b'\n'));
        let reparsed: OutputManifest =
            serde_json::from_slice(&canonical).expect("reparsed manifest");
        assert_eq!(reparsed, manifest);
        assert_eq!(
            reparsed.canonical_bytes().expect("recanonicalized"),
            canonical
        );

        let mut output = rendered(b"geometry");
        output.manifest = canonical;
        output.outputs[0].summary = manifest.outputs[0].clone();
        assert_eq!(
            validate_rendered_output(&output).expect("admitted Python manifest"),
            manifest.outputs
        );
    }

    #[test]
    fn python_cad_deflector_manifest_roundtrips_exactly() {
        let manifest = concat!(
            r#"{"format":"faktory-outputs-v1","outputs":[{"output_id":"primary","role":"part","primary":true,"facts":{"volume_cubic_millimeters":160932.54998422693,"size_millimeters":{"x":203.20000019999998,"y":247.43453372739452,"z":49.2672879381576}}}]}"#,
            "\n"
        );
        let facts = br#"{"volume_cubic_millimeters":160932.54998422693,"size_millimeters":{"x":203.20000019999998,"y":247.43453372739452,"z":49.2672879381576}}"#;
        assert_python_cad_manifest_roundtrip(
            manifest.as_bytes(),
            facts,
            [
                160_932.549_984_226_93,
                203.200_000_199_999_98,
                247.434_533_727_394_52,
                49.267_287_938_157_6,
            ],
        );
    }

    #[test]
    fn python_cad_cylinder_manifest_roundtrips_exactly() {
        let manifest = concat!(
            r#"{"format":"faktory-outputs-v1","outputs":[{"output_id":"primary","role":"part","primary":true,"facts":{"volume_cubic_millimeters":127234.50247038661,"size_millimeters":{"x":90.0,"y":90.0,"z":20.0}}}]}"#,
            "\n"
        );
        let facts = br#"{"volume_cubic_millimeters":127234.50247038661,"size_millimeters":{"x":90.0,"y":90.0,"z":20.0}}"#;
        assert_python_cad_manifest_roundtrip(
            manifest.as_bytes(),
            facts,
            [127_234.502_470_386_61, 90.0, 90.0, 20.0],
        );
    }

    fn view(id: String) -> ViewDraft {
        ViewDraft {
            id,
            name: "Front".to_owned(),
            target: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            projection: Some(Projection::Perspective),
            distance: 10.0,
            field_of_view_degrees: 45.0,
            orthographic_scale: 1.0,
        }
    }

    #[test]
    fn model_ids_are_strict_lowercase_ascii_kebab_case() {
        for valid in [
            "part",
            "part-2",
            "123",
            "550e8400-e29b-41d4-a716-446655440000",
        ] {
            validate_model_id(valid).expect("valid model ID");
        }
        for invalid in [
            "",
            "Part",
            "part_name",
            "-part",
            "part-",
            "part--name",
            "caf\u{e9}",
        ] {
            assert_eq!(validate_model_id(invalid), Err(RepositoryError::Invalid));
        }
        assert_eq!(
            validate_model_id(&"a".repeat(65)),
            Err(RepositoryError::Invalid)
        );
    }

    #[tokio::test]
    async fn duplicate_create_does_not_mutate_model_or_write_source() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let created = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("create model");
        let rejected_revision = source_revision(b"second");

        assert_eq!(
            repository.create_model("part", "Changed", b"second").await,
            Err(RepositoryError::Conflict)
        );
        assert_eq!(
            repository
                .get_model("part")
                .await
                .expect("existing model")
                .record,
            created
        );
        assert_eq!(
            store.get(&source_key("part", &rejected_revision)).await,
            Err(StorageError::NotFound)
        );
    }

    #[tokio::test]
    async fn create_ignores_legacy_orphaned_source_objects() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let source = b"source";
        let revision = source_revision(source);
        store
            .put(
                &source_key("matching", &revision),
                Bytes::copy_from_slice(source),
                PutCondition::Absent,
            )
            .await
            .expect("store matching orphan");
        repository
            .create_model("matching", "Matching", source)
            .await
            .expect("accept matching orphan");

        store
            .put(
                &source_key("corrupt", &revision),
                Bytes::from_static(b"different"),
                PutCondition::Absent,
            )
            .await
            .expect("store corrupt orphan");
        repository
            .create_model("corrupt", "Corrupt", source)
            .await
            .expect("legacy source object is not active");
    }

    #[tokio::test]
    async fn edit_ignores_legacy_orphaned_source_objects() {
        for matching in [true, false] {
            let store = Arc::new(InMemoryObjectStore::default());
            let repository = Repository::new(store.clone());
            let model = repository
                .create_model("part", "Part", b"first")
                .await
                .expect("create model");
            let revision = source_revision(b"second");
            store
                .put(
                    &source_key(&model.id, &revision),
                    if matching {
                        Bytes::from_static(b"second")
                    } else {
                        Bytes::from_static(b"different")
                    },
                    PutCondition::Absent,
                )
                .await
                .expect("store orphaned revision");
            let result = repository
                .edit_model(
                    &model.id,
                    &model.desired_source_revision,
                    None,
                    Some(&[SourcePatch {
                        old: "first".to_owned(),
                        new: "second".to_owned(),
                    }]),
                )
                .await;
            let edited = result.expect("legacy source object is not active").record;
            assert_ne!(
                edited.desired_source_revision,
                model.desired_source_revision
            );
        }
    }

    #[tokio::test]
    async fn timestamps_change_only_for_accepted_model_mutations() {
        let repository = repository();
        let created = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        validate_timestamp(created.updated_at).expect("valid timestamp");
        assert_eq!(
            repository
                .edit_model(
                    &created.id,
                    &created.desired_source_revision,
                    Some("Part"),
                    None,
                )
                .await
                .map(|edited| edited.record),
            Err(RepositoryError::Invalid)
        );
        repository
            .set_rendering(&created.id, &created.desired_source_revision)
            .await
            .expect("set rendering");
        repository
            .fail_render(&created.id, &created.desired_source_revision, "failure")
            .await
            .expect("fail render");
        let after_render = repository
            .get_model(&created.id)
            .await
            .expect("model")
            .record;
        assert_eq!(after_render.updated_at, created.updated_at);

        let edited = repository
            .edit_model(
                &created.id,
                &created.desired_source_revision,
                Some("Renamed"),
                None,
            )
            .await
            .expect("rename")
            .record;
        assert!(edited.updated_at > created.updated_at);

        let view = repository
            .put_view(&created.id, view(String::new()), None)
            .await
            .expect("create view");
        repository
            .set_default_view(&created.id, &view.id)
            .await
            .expect("set default view");
        assert_eq!(
            repository
                .get_model(&created.id)
                .await
                .expect("model")
                .record
                .updated_at,
            edited.updated_at
        );
    }

    #[tokio::test]
    async fn persisted_timestamps_require_valid_ranges() {
        let repository = repository();
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        let loaded = repository.get_model(&model.id).await.expect("model");
        let mut invalid = loaded.record;
        invalid.updated_at.nanos = 1_000_000_000;
        repository
            .save_model(&invalid, PutCondition::Matches(loaded.storage_etag))
            .await
            .expect("store invalid fixture");
        assert!(matches!(
            repository.get_model(&model.id).await,
            Err(RepositoryError::Corrupt)
        ));
    }

    #[tokio::test]
    async fn render_errors_are_truncated_to_the_utf8_byte_limit() {
        let repository = repository();
        let created = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");

        repository
            .fail_render(
                &created.id,
                &created.desired_source_revision,
                &"é".repeat(MAX_ERROR_BYTES),
            )
            .await
            .expect("fail render");

        let failed = repository
            .get_model(&created.id)
            .await
            .expect("failed model")
            .record;
        assert_eq!(failed.render_error.len(), MAX_ERROR_BYTES);
        assert_eq!(failed.render_error, "é".repeat(MAX_ERROR_BYTES / 2));
    }

    #[tokio::test]
    async fn source_edit_applies_sequential_patches_and_preserves_last_good_revision() {
        let repository = repository();
        let created = repository
            .create_model("part", "Part", b"alpha beta")
            .await
            .expect("create model");
        assert!(created.current_successful_facts.is_none());
        repository
            .complete_render(
                &created.id,
                &created.desired_source_revision,
                rendered(b"glb"),
            )
            .await
            .expect("complete render");
        let successful = repository
            .get_model(&created.id)
            .await
            .expect("successful model")
            .record;
        assert_eq!(
            successful.current_successful_facts,
            Some(rendered(b"").outputs[0].summary.facts)
        );

        let edited = repository
            .edit_model(
                "part",
                &created.desired_source_revision,
                Some("Edited Part"),
                Some(&[
                    SourcePatch {
                        old: "alpha".to_owned(),
                        new: "gamma".to_owned(),
                    },
                    SourcePatch {
                        old: "gamma beta".to_owned(),
                        new: "final".to_owned(),
                    },
                ]),
            )
            .await
            .expect("edit model");

        assert!(edited.source_changed);
        assert!(edited.record.updated_at > successful.updated_at);
        assert_eq!(edited.record.name, "Edited Part");
        assert_eq!(edited.record.render_state, StoredRenderState::Pending);
        assert!(edited.record.render_error.is_empty());
        assert_eq!(
            edited.record.current_successful_source_revision,
            created.desired_source_revision
        );
        let project = repository
            .get_project("part", &edited.record.desired_source_revision)
            .await
            .expect("edited project");
        assert_eq!(
            project
                .files
                .iter()
                .find(|file| file.path == "source.py")
                .expect("source file")
                .content,
            "final"
        );
        assert!(
            matches!(
                repository
                    .store
                    .get(&source_key("part", &edited.record.desired_source_revision))
                    .await,
                Err(StorageError::NotFound)
            ),
            "v2 edits must not write legacy source objects"
        );
    }

    #[tokio::test]
    async fn source_edit_rejects_stale_ambiguous_absent_and_overall_noop_patches() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let created = repository
            .create_model("part", "Part", b"aaa same same")
            .await
            .expect("create model");
        let stale = "0".repeat(64);
        let cases = [
            (
                stale.as_str(),
                vec![SourcePatch {
                    old: "same".to_owned(),
                    new: "other".to_owned(),
                }],
                RepositoryError::Conflict,
            ),
            (
                created.desired_source_revision.as_str(),
                vec![SourcePatch {
                    old: "same".to_owned(),
                    new: "other".to_owned(),
                }],
                RepositoryError::Invalid,
            ),
            (
                created.desired_source_revision.as_str(),
                vec![SourcePatch {
                    old: "aa".to_owned(),
                    new: "other".to_owned(),
                }],
                RepositoryError::Invalid,
            ),
            (
                created.desired_source_revision.as_str(),
                vec![SourcePatch {
                    old: "missing".to_owned(),
                    new: "other".to_owned(),
                }],
                RepositoryError::Invalid,
            ),
            (
                created.desired_source_revision.as_str(),
                vec![
                    SourcePatch {
                        old: "aaa same same".to_owned(),
                        new: "changed".to_owned(),
                    },
                    SourcePatch {
                        old: "changed".to_owned(),
                        new: "aaa same same".to_owned(),
                    },
                ],
                RepositoryError::Invalid,
            ),
        ];
        for (revision, patches, expected) in cases {
            assert_eq!(
                repository
                    .edit_model("part", revision, None, Some(&patches))
                    .await
                    .map(|edited| edited.record),
                Err(expected)
            );
        }

        assert_eq!(
            repository
                .get_model("part")
                .await
                .expect("unchanged model")
                .record,
            created
        );
        assert_eq!(
            store
                .list("models/part/revisions/")
                .await
                .expect("revisions")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn name_only_edit_preserves_render_state_and_revisions() {
        let repository = repository();
        let created = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        repository
            .fail_render(
                &created.id,
                &created.desired_source_revision,
                "safe failure",
            )
            .await
            .expect("fail render");
        let before = repository
            .get_model("part")
            .await
            .expect("failed model")
            .record;

        let edited = repository
            .edit_model(
                "part",
                &before.desired_source_revision,
                Some("Renamed"),
                None,
            )
            .await
            .expect("rename model");

        assert!(!edited.source_changed);
        assert_eq!(edited.record.name, "Renamed");
        assert_eq!(edited.record.render_state, before.render_state);
        assert_eq!(edited.record.render_error, before.render_error);
        assert_eq!(
            edited.record.desired_source_revision,
            before.desired_source_revision
        );
        assert_eq!(
            edited.record.current_successful_source_revision,
            before.current_successful_source_revision
        );
    }

    #[tokio::test]
    async fn failed_replacement_preserves_last_good_geometry() {
        let repository = repository();
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("accept first source");
        repository
            .complete_render(&first.id, &first.desired_source_revision, rendered(b"old"))
            .await
            .expect("complete first render");
        let second = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("accept replacement source")
            .record;
        repository
            .fail_render(&second.id, &second.desired_source_revision, "safe failure")
            .await
            .expect("fail replacement render");

        let geometry = repository
            .geometry(&first.id, &first.desired_source_revision)
            .await
            .expect("last good GLB");
        assert_eq!(geometry, Bytes::from_static(b"old"));
        assert_eq!(
            repository
                .projection_image(
                    &first.id,
                    &first.desired_source_revision,
                    TechnicalProjection::Top,
                )
                .await
                .expect("last good projection"),
            Bytes::from_static(b"png")
        );
        let model = repository
            .get_model(&first.id)
            .await
            .expect("stored model")
            .record;
        assert_eq!(model.render_state, StoredRenderState::Failed);
        assert_eq!(model.render_error, "safe failure");
        assert_eq!(
            model.current_successful_facts,
            Some(rendered(b"").outputs[0].summary.facts)
        );
        assert_eq!(
            repository
                .preview(&first.id, &first.desired_source_revision)
                .await
                .expect("last good preview"),
            Bytes::from_static(b"<svg></svg>")
        );
    }

    #[test]
    fn instructions_are_primary_only() {
        let mut manifest: OutputManifest =
            serde_json::from_slice(&multipart_rendered().manifest).unwrap();
        manifest.outputs[0].instructions = true;
        assert_eq!(
            validate_output_summaries(&manifest.outputs),
            Err(RepositoryError::Corrupt)
        );
    }

    #[test]
    fn instruction_counts_are_canonical_and_bounded() {
        let mut manifest: OutputManifest = serde_json::from_slice(&rendered(b"").manifest).unwrap();
        manifest.outputs[0].instruction_pages = Some(2);
        assert_eq!(
            validate_output_summaries(&manifest.outputs),
            Err(RepositoryError::Corrupt)
        );
        manifest.outputs[0].instructions = true;
        manifest.outputs[0].instruction_pages = None;
        let legacy = manifest.canonical_bytes().unwrap();
        assert!(legacy.ends_with(b"\"instructions\":true}]}\n"));
        assert_eq!(manifest.outputs[0].instruction_count(), 1);
        for count in [0, 1, 9, 255] {
            manifest.outputs[0].instruction_pages = Some(count);
            assert_eq!(
                validate_output_summaries(&manifest.outputs),
                Err(RepositoryError::Corrupt)
            );
        }
        for count in 2..=8 {
            manifest.outputs[0].instruction_pages = Some(count);
            validate_output_summaries(&manifest.outputs).unwrap();
            assert_eq!(manifest.outputs[0].pages().count(), usize::from(count));
        }
        assert!(
            manifest
                .canonical_bytes()
                .unwrap()
                .ends_with(b"\"instructions\":true,\"instruction_pages\":8}]}\n")
        );
    }

    async fn render_publishable_drawing(repository: &Repository) -> String {
        let model = repository
            .create_project_from_files(
                "part",
                "Part",
                vec![
                    project::ProjectFile {
                        path: "source.py".to_owned(),
                        content: "first".to_owned(),
                    },
                    project::ProjectFile {
                        path: "faktory_model/__init__.py".to_owned(),
                        content: "VALUE = 1".to_owned(),
                    },
                ],
                "source.py".to_owned(),
                vec![],
                "",
            )
            .await
            .expect("create");
        let revision = &model.desired_source_revision;
        let mut output = multipart_rendered();
        output.outputs[0].summary.drawing = true;
        output.outputs[1].summary.instructions = true;
        output.outputs[1].summary.instruction_pages = Some(2);
        output.manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: output
                .outputs
                .iter()
                .map(|item| item.summary.clone())
                .collect(),
        }
        .canonical_bytes()
        .expect("manifest");
        assert_eq!(
            repository
                .complete_render("part", revision, output.clone())
                .await,
            Err(RepositoryError::Corrupt)
        );
        let svg = Bytes::from_static(b"svg");
        let png = Bytes::from_static(b"png");
        output.outputs[0].drawing = Some((svg, png));
        assert_eq!(
            repository
                .complete_render("part", revision, output.clone())
                .await,
            Err(RepositoryError::Corrupt)
        );
        output.outputs[1].instructions.push((
            Bytes::from_static(b"sheet-svg"),
            Bytes::from_static(b"sheet-png"),
        ));
        assert_eq!(
            validate_rendered_output(&output),
            Err(RepositoryError::Corrupt)
        );
        output.outputs[1].instructions.push((
            Bytes::from_static(b"second-svg"),
            Bytes::from_static(b"second-png"),
        ));
        repository
            .complete_render("part", revision, output)
            .await
            .expect("complete");
        model.desired_source_revision
    }

    #[tokio::test]
    async fn destroy_model_hides_unpublished_model_and_retries_cleanup() {
        let store = Arc::new(FailingStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .unwrap();
        let revision = &model.desired_source_revision;
        assert_eq!(
            repository.destroy_model("part", revision).await,
            Err(RepositoryError::Conflict)
        );
        repository
            .complete_render("part", revision, rendered(b"glb"))
            .await
            .unwrap();
        assert_eq!(
            repository.destroy_model("part", &"0".repeat(64)).await,
            Err(RepositoryError::Conflict)
        );
        store.fail_delete.store(true, Ordering::SeqCst);
        assert_eq!(
            repository.destroy_model("part", revision).await,
            Err(RepositoryError::Unavailable)
        );
        assert!(repository.list_models().await.unwrap().is_empty());
        assert!(matches!(
            repository.get_model("part").await,
            Err(RepositoryError::NotFound)
        ));
        assert!(matches!(
            repository.create_model("part", "Part", b"new").await,
            Err(RepositoryError::Conflict)
        ));
        store.fail_delete.store(false, Ordering::SeqCst);
        repository.destroy_model("part", revision).await.unwrap();
        repository.destroy_model("part", revision).await.unwrap();
        assert_eq!(
            store.list("models/part/").await.unwrap(),
            vec![model_key("part")]
        );
    }

    #[tokio::test]
    async fn destroy_model_refuses_published_model() {
        let repository = repository();
        let revision = render_publishable_drawing(&repository).await;
        let version = semver::Version::new(1, 0, 0);
        repository
            .publish_model_release("part", version, &revision)
            .await
            .unwrap();
        assert_eq!(
            repository.destroy_model("part", &revision).await,
            Err(RepositoryError::Conflict)
        );
        assert!(repository.get_model("part").await.is_ok());
        assert_eq!(
            repository.list_model_releases("part").await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn readiness_checks_storage_without_listing_or_reading_objects() {
        let store = Arc::new(FailingStore::default());
        let repository = Repository::new(store.clone());
        store.reject_reads.store(true, Ordering::SeqCst);
        repository.ready().await.unwrap();
        store.fail_ready.store(true, Ordering::SeqCst);
        assert_eq!(repository.ready().await, Err(RepositoryError::Unavailable));
    }

    #[tokio::test]
    async fn validation_requires_declared_drawing_and_instructions_files() {
        for (id, filename) in [
            ("fastener", "drawing.svg"),
            ("fastener", "drawing.png"),
            ("assembly", "instructions.svg"),
            ("assembly", "instructions.png"),
            ("assembly", "instructions-2.svg"),
            ("assembly", "instructions-2.png"),
        ] {
            let repository = repository();
            let revision = render_publishable_drawing(&repository).await;
            repository
                .validate_catalog()
                .await
                .expect("complete drawing");
            let key = format!("models/part/revisions/{revision}/outputs/{id}/{filename}");
            let stored = repository.store.get(&key).await.unwrap();
            repository.store.delete(&key, &stored.etag).await.unwrap();
            assert_eq!(
                repository.validate_catalog().await,
                Err(RepositoryError::NotFound)
            );
        }
    }

    #[tokio::test]
    async fn drawings_and_instructions_require_declaration_on_requested_output() {
        let repository = repository();
        let revision = &render_publishable_drawing(&repository).await;
        assert_eq!(
            repository
                .instructions_output("part", revision, "fastener", 1, true)
                .await,
            Err(RepositoryError::NotFound)
        );
        assert_eq!(
            repository
                .instructions_output("part", revision, "assembly", 1, false)
                .await,
            Ok(Bytes::from_static(b"sheet-svg"))
        );
        assert_eq!(
            repository
                .instructions_output("part", revision, "assembly", 2, false)
                .await,
            Ok(Bytes::from_static(b"second-svg"))
        );
        for page in [0, 3, 9] {
            assert_eq!(
                repository
                    .instructions_output("part", revision, "assembly", page, true)
                    .await,
                Err(RepositoryError::NotFound)
            );
        }
        let svg = Bytes::from_static(b"svg");
        assert_eq!(
            repository
                .drawing_output("part", revision, "fastener", false)
                .await,
            Ok(svg)
        );
        assert_eq!(
            repository
                .drawing_output("part", revision, "assembly", true)
                .await,
            Err(RepositoryError::NotFound)
        );
    }

    #[tokio::test]
    async fn redrawn_sheets_replace_old_ones_only_when_complete() {
        let repository = repository();
        let revision = &render_publishable_drawing(&repository).await;
        assert_eq!(repository.outdated_sheets().await, Ok(vec![]));
        let marker = sheet_marker_key("part", revision, SHEET_STYLE);
        let stored = repository.store.get(&marker).await.unwrap();
        repository
            .store
            .delete(&marker, &stored.etag)
            .await
            .unwrap();
        let version = semver::Version::new(1, 0, 0);
        repository
            .publish_model_release("part", version.clone(), revision)
            .await
            .unwrap();
        assert_eq!(
            repository.outdated_sheets().await,
            Ok(vec![("part".to_owned(), revision.clone())])
        );

        let sheet = |output_id: &str, page| RedrawnSheet {
            output_id: output_id.to_owned(),
            page,
            svg: Bytes::from_static(b"new-svg"),
            png: Bytes::from_static(b"new-png"),
        };
        let mut sheets = vec![
            sheet("fastener", Page::Drawing),
            sheet("assembly", Page::Instructions(1)),
        ];
        assert_eq!(
            repository
                .store_redrawn_sheets("part", revision, sheets)
                .await,
            Err(RepositoryError::Conflict)
        );
        let read = || repository.instructions_output("part", revision, "assembly", 1, false);
        assert_eq!(read().await, Ok(Bytes::from_static(b"sheet-svg")));

        sheets = vec![
            sheet("fastener", Page::Drawing),
            sheet("assembly", Page::Instructions(1)),
            sheet("assembly", Page::Instructions(2)),
        ];
        repository
            .store_redrawn_sheets("part", revision, sheets)
            .await
            .unwrap();
        assert_eq!(read().await, Ok(Bytes::from_static(b"new-svg")));
        assert_eq!(
            repository
                .release_drawing_output("part", &version, "fastener", true)
                .await,
            Ok(Bytes::from_static(b"new-png"))
        );
        assert_eq!(repository.outdated_sheets().await, Ok(vec![]));
        repository.validate_catalog().await.expect("originals stay");
    }

    #[tokio::test]
    async fn returning_to_an_earlier_design_restyles_its_sheets() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"first")
            .await
            .unwrap();
        let first = &model.desired_source_revision;
        let mut output = rendered(b"glb");
        output.outputs[0].summary.instructions = true;
        output.manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: vec![output.outputs[0].summary.clone()],
        }
        .canonical_bytes()
        .unwrap();
        for style in ["old", "new"] {
            if style == "new" {
                let marker = sheet_marker_key("part", first, SHEET_STYLE);
                let stored = store.get(&marker).await.unwrap();
                store.delete(&marker, &stored.etag).await.unwrap();
                let edit = |old: &str, new: &str| {
                    [SourcePatch {
                        old: old.to_owned(),
                        new: new.to_owned(),
                    }]
                };
                let second = repository
                    .edit_model("part", first, None, Some(&edit("first", "second")))
                    .await
                    .unwrap()
                    .record
                    .desired_source_revision;
                repository
                    .fail_render("part", &second, "failed")
                    .await
                    .unwrap();
                repository
                    .edit_model("part", &second, None, Some(&edit("second", "first")))
                    .await
                    .unwrap();
            }
            let sheet = Bytes::from(style);
            output.outputs[0].instructions = vec![(sheet.clone(), sheet.clone())];
            repository
                .complete_render("part", first, output.clone())
                .await
                .unwrap();
            assert_eq!(
                repository
                    .instructions_output(
                        "part",
                        first,
                        &output.outputs[0].summary.output_id,
                        1,
                        false
                    )
                    .await,
                Ok(sheet)
            );
        }
    }

    #[tokio::test]
    async fn drawings_and_instructions_follow_current_success_and_exact_published_release() {
        let repository = repository();
        let revision = &render_publishable_drawing(&repository).await;
        let png = Bytes::from_static(b"png");
        let version = semver::Version::new(1, 0, 0);
        repository
            .publish_model_release("part", version.clone(), revision)
            .await
            .expect("publish");
        let next = repository
            .edit_model(
                "part",
                revision,
                None,
                Some(&[SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("edit")
            .record;
        assert_eq!(
            repository
                .drawing_output("part", revision, "fastener", true)
                .await,
            Ok(png.clone())
        );
        repository
            .complete_render("part", &next.desired_source_revision, rendered(b"new"))
            .await
            .expect("advance");
        assert_eq!(
            repository
                .instructions_output("part", revision, "assembly", 2, true)
                .await,
            Err(RepositoryError::NotFound)
        );
        assert_eq!(
            repository
                .release_instructions_output("part", &version, "assembly", 2, true)
                .await,
            Ok(Bytes::from_static(b"second-png"))
        );
        assert_eq!(
            repository
                .release_instructions_output("part", &version, "fastener", 1, true)
                .await,
            Err(RepositoryError::NotFound)
        );
        assert_eq!(
            repository
                .drawing_output("part", revision, "fastener", true)
                .await,
            Err(RepositoryError::NotFound)
        );
        assert_eq!(
            repository
                .release_drawing_output("part", &version, "fastener", true)
                .await,
            Ok(png)
        );
        assert_eq!(
            repository
                .release_drawing_output("part", &version, "assembly", false)
                .await,
            Err(RepositoryError::NotFound)
        );
    }

    #[tokio::test]
    async fn successful_replacement_advances_artifacts_and_facts_once() {
        let repository = repository();
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("create");
        repository
            .complete_render(&first.id, &first.desired_source_revision, rendered(b"old"))
            .await
            .expect("first render");
        let second = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("edit")
            .record;
        let mut replacement = rendered(b"new");
        replacement.outputs[0].preview = Bytes::from_static(b"<svg><path/></svg>");
        replacement.outputs[0].projections =
            TechnicalProjectionImages::all(Bytes::from_static(b"new-png"));
        replacement.outputs[0]
            .summary
            .facts
            .volume_cubic_millimeters = 48.0;
        replacement.manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: replacement
                .outputs
                .iter()
                .map(|output| output.summary.clone())
                .collect(),
        }
        .canonical_bytes()
        .expect("manifest");
        repository
            .complete_render(
                &second.id,
                &second.desired_source_revision,
                replacement.clone(),
            )
            .await
            .expect("replacement render");

        let stored = repository
            .get_model(&second.id)
            .await
            .expect("model")
            .record;
        assert_eq!(
            stored.current_successful_source_revision,
            second.desired_source_revision
        );
        assert_eq!(
            stored.current_successful_facts,
            Some(replacement.outputs[0].summary.facts)
        );
        assert_eq!(
            repository
                .preview(&second.id, &second.desired_source_revision)
                .await
                .expect("preview"),
            replacement.outputs[0].preview
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn multipart_completion_preserves_order_and_serves_each_output() {
        let repository = repository();
        let model = repository
            .create_model("multipart", "Multipart", b"source")
            .await
            .expect("create");
        let rendered = multipart_rendered();
        let expected_manifest = rendered.manifest.clone();
        repository
            .complete_render(&model.id, &model.desired_source_revision, rendered)
            .await
            .expect("complete multipart render");

        let stored = repository
            .get_model(&model.id)
            .await
            .expect("stored model")
            .record;
        assert_eq!(
            stored
                .current_successful_outputs
                .iter()
                .map(|output| output.output_id.as_str())
                .collect::<Vec<_>>(),
            vec!["fastener", "assembly"]
        );
        assert_eq!(
            stored.current_successful_facts,
            Some(stored.current_successful_outputs[1].facts)
        );
        assert_eq!(
            repository
                .geometry_output(&model.id, &model.desired_source_revision, "fastener")
                .await
                .expect("secondary geometry"),
            Bytes::from_static(b"fastener")
        );
        assert_eq!(
            repository
                .preview_output(&model.id, &model.desired_source_revision, "assembly")
                .await
                .expect("primary preview"),
            Bytes::from_static(b"<svg></svg>")
        );
        assert_eq!(
            repository
                .output_projection_image(
                    &model.id,
                    &model.desired_source_revision,
                    "fastener",
                    TechnicalProjection::Top,
                )
                .await
                .expect("secondary projection"),
            Bytes::from_static(b"fastener-png")
        );
        assert_eq!(
            repository
                .geometry(&model.id, &model.desired_source_revision)
                .await
                .expect("primary alias"),
            Bytes::from_static(b"assembly")
        );
        assert_eq!(
            repository
                .store
                .get(&outputs_manifest_key(
                    &model.id,
                    &model.desired_source_revision,
                ))
                .await
                .expect("stored manifest")
                .bytes,
            expected_manifest
        );
        assert_eq!(
            repository
                .store
                .get(&geometry_key(&model.id, &model.desired_source_revision))
                .await
                .expect_err("new revision has no legacy geometry"),
            StorageError::NotFound
        );
    }

    #[tokio::test]
    async fn completion_accepts_sixty_four_outputs() {
        let repository = repository();
        let model = repository
            .create_model("maximum-bundle", "Maximum bundle", b"source")
            .await
            .expect("create");
        let outputs = (0..64)
            .map(|index| {
                let primary = index == 63;
                RenderedModelOutput {
                    drawing: None,
                    instructions: Vec::new(),
                    summary: ModelOutputSummaryRecord {
                        drawing: false,
                        instructions: false,
                        instruction_pages: None,
                        printable: None,
                        output_id: format!("output-{index}"),
                        role: match index % 3 {
                            0 => OutputRoleRecord::Assembly,
                            1 => OutputRoleRecord::Part,
                            _ => OutputRoleRecord::Tool,
                        },
                        primary,
                        facts: rendered(b"unused").outputs[0].summary.facts,
                    },
                    glb: Bytes::from_static(b"glb"),
                    preview: Bytes::from_static(b"<svg></svg>"),
                    projections: TechnicalProjectionImages::all(Bytes::from_static(b"png")),
                    shaded: primary
                        .then(|| ShadedProjectionImages::all(Bytes::from_static(b"shaded"))),
                }
            })
            .collect::<Vec<_>>();
        let manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: outputs
                .iter()
                .map(|output| output.summary.clone())
                .collect(),
        }
        .canonical_bytes()
        .expect("manifest");

        repository
            .complete_render(
                &model.id,
                &model.desired_source_revision,
                RenderedOutput { manifest, outputs },
            )
            .await
            .expect("complete maximum bundle");

        let stored = repository
            .get_model(&model.id)
            .await
            .expect("stored model")
            .record;
        assert_eq!(stored.current_successful_outputs.len(), 64);
        assert_eq!(
            stored.primary_output().expect("primary").output_id,
            "output-63"
        );
        repository
            .validate_graph(&stored)
            .await
            .expect("complete maximum graph");
    }

    #[tokio::test]
    async fn manifestless_metadata_and_fixed_artifact_keys_are_rejected() {
        let repository = repository();
        let created = repository
            .create_model("legacy", "Legacy", b"source")
            .await
            .expect("create");
        let loaded = repository.get_model(&created.id).await.expect("model");
        let facts = rendered(b"unused").outputs[0].summary.facts;
        let mut legacy = loaded.record;
        legacy.render_state = StoredRenderState::Ready;
        legacy.current_successful_source_revision = created.desired_source_revision.clone();
        legacy.current_successful_facts = Some(facts);
        legacy.current_successful_outputs.clear();
        repository
            .store
            .put(
                &geometry_key(&created.id, &created.desired_source_revision),
                Bytes::from_static(b"legacy-glb"),
                PutCondition::Absent,
            )
            .await
            .expect("legacy geometry");
        repository
            .store
            .put(
                &preview_key(&created.id, &created.desired_source_revision),
                Bytes::from_static(b"legacy-preview"),
                PutCondition::Absent,
            )
            .await
            .expect("legacy preview");
        repository
            .save_model(&legacy, PutCondition::Matches(loaded.storage_etag))
            .await
            .expect("legacy metadata");

        assert!(matches!(
            repository.get_model(&created.id).await,
            Err(RepositoryError::Corrupt)
        ));
        assert_eq!(
            repository
                .geometry_output(&created.id, &created.desired_source_revision, "primary")
                .await
                .expect_err("legacy geometry is inactive"),
            RepositoryError::Corrupt
        );
        assert_eq!(
            repository
                .preview(&created.id, &created.desired_source_revision)
                .await
                .expect_err("legacy preview is inactive"),
            RepositoryError::Corrupt
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn projections_are_complete_immutable_and_current_success_gated() {
        let repository = repository();
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("create");
        repository
            .complete_render(&first.id, &first.desired_source_revision, rendered(b"old"))
            .await
            .expect("first render");
        let second = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("edit")
            .record;
        let mut replacement = rendered(b"new");
        replacement.outputs[0].projections =
            TechnicalProjectionImages::all(Bytes::from_static(b"new-png"));
        replacement.outputs[0].shaded = Some(ShadedProjectionImages::all(Bytes::from_static(
            b"new-shaded",
        )));
        repository
            .complete_render(&second.id, &second.desired_source_revision, replacement)
            .await
            .expect("replacement render");

        for projection in TechnicalProjection::ALL {
            assert_eq!(
                repository
                    .projection_image(&second.id, &second.desired_source_revision, projection)
                    .await
                    .expect("current projection"),
                Bytes::from_static(b"new-png")
            );
            assert_eq!(
                repository
                    .store
                    .get(&output_projection_key(
                        &first.id,
                        &first.desired_source_revision,
                        "primary",
                        projection,
                    ))
                    .await
                    .expect("immutable old projection")
                    .bytes,
                Bytes::from_static(b"png")
            );
            assert_eq!(
                repository
                    .shaded_projection_image(
                        &second.id,
                        &second.desired_source_revision,
                        projection,
                    )
                    .await
                    .expect("current shaded projection"),
                Bytes::from_static(b"new-shaded")
            );
            assert_eq!(
                repository
                    .store
                    .get(&output_shaded_projection_key(
                        &first.id,
                        &first.desired_source_revision,
                        "primary",
                        projection,
                    ))
                    .await
                    .expect("immutable old shaded projection")
                    .bytes,
                Bytes::from_static(b"shaded-png")
            );
        }
        assert_eq!(
            repository
                .projection_image(
                    &first.id,
                    &first.desired_source_revision,
                    TechnicalProjection::Front,
                )
                .await,
            Err(RepositoryError::NotFound)
        );
        assert_eq!(
            repository
                .shaded_projection_image(
                    &first.id,
                    &first.desired_source_revision,
                    TechnicalProjection::Front,
                )
                .await,
            Err(RepositoryError::NotFound)
        );
    }

    #[tokio::test]
    async fn matching_immutable_conflicts_can_complete() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        let output = rendered(b"glb");
        store
            .put(
                &output_geometry_key(&model.id, &model.desired_source_revision, "primary"),
                output.outputs[0].glb.clone(),
                PutCondition::Absent,
            )
            .await
            .expect("store matching GLB");
        store
            .put(
                &output_preview_key(&model.id, &model.desired_source_revision, "primary"),
                output.outputs[0].preview.clone(),
                PutCondition::Absent,
            )
            .await
            .expect("store matching preview");

        repository
            .complete_render(&model.id, &model.desired_source_revision, output.clone())
            .await
            .expect("complete matching retry");
        let completed = repository.get_model(&model.id).await.expect("model").record;
        assert_eq!(completed.render_state, StoredRenderState::Ready);
        assert_eq!(
            completed.current_successful_facts,
            Some(output.outputs[0].summary.facts)
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn every_multipart_write_failure_preserves_the_previous_bundle() {
        const BOUNDARY_COUNT: usize = 27;

        for boundary_index in 0..BOUNDARY_COUNT {
            let store = Arc::new(FailingStore::default());
            let repository = Repository::new(store.clone());
            let initial = repository
                .create_model("part", "Part", b"first")
                .await
                .expect("create model");
            let previous = multipart_rendered();
            repository
                .complete_render(
                    &initial.id,
                    &initial.desired_source_revision,
                    previous.clone(),
                )
                .await
                .expect("complete previous bundle");
            let replacement_model = repository
                .edit_model(
                    &initial.id,
                    &initial.desired_source_revision,
                    None,
                    Some(&[SourcePatch {
                        old: "first".to_owned(),
                        new: "second".to_owned(),
                    }]),
                )
                .await
                .expect("create replacement revision")
                .record;
            let replacement = replacement_multipart_rendered();
            let mut boundaries = vec![outputs_manifest_key(
                &initial.id,
                &replacement_model.desired_source_revision,
            )];
            for output in &replacement.outputs {
                let output_id = &output.summary.output_id;
                boundaries.push(output_geometry_key(
                    &initial.id,
                    &replacement_model.desired_source_revision,
                    output_id,
                ));
                boundaries.push(output_preview_key(
                    &initial.id,
                    &replacement_model.desired_source_revision,
                    output_id,
                ));
                for projection in TechnicalProjection::ALL {
                    boundaries.push(output_projection_key(
                        &initial.id,
                        &replacement_model.desired_source_revision,
                        output_id,
                        projection,
                    ));
                }
                if output.summary.primary {
                    for projection in TechnicalProjection::ALL {
                        boundaries.push(output_shaded_projection_key(
                            &initial.id,
                            &replacement_model.desired_source_revision,
                            output_id,
                            projection,
                        ));
                    }
                }
            }
            boundaries.push(model_key(&initial.id));
            assert_eq!(boundaries.len(), BOUNDARY_COUNT);
            assert_eq!(
                boundaries
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                BOUNDARY_COUNT
            );
            assert_eq!(
                boundaries
                    .iter()
                    .filter(|key| key.ends_with("/outputs.json"))
                    .count(),
                1
            );
            assert_eq!(
                boundaries
                    .iter()
                    .filter(|key| key.ends_with("/model.glb"))
                    .count(),
                2
            );
            assert_eq!(
                boundaries
                    .iter()
                    .filter(|key| key.ends_with("/preview.svg"))
                    .count(),
                2
            );
            assert_eq!(
                boundaries
                    .iter()
                    .filter(|key| key.contains("/projections/"))
                    .count(),
                14
            );
            assert_eq!(
                boundaries
                    .iter()
                    .filter(|key| key.contains("/renders/three-v2/canonical/"))
                    .count(),
                7
            );
            assert_eq!(
                boundaries
                    .iter()
                    .filter(|key| key.ends_with("/model.json"))
                    .count(),
                1
            );

            let target = boundaries[boundary_index].clone();
            store.fail_next_put_for(target.clone());
            assert_eq!(
                repository
                    .complete_render(
                        &initial.id,
                        &replacement_model.desired_source_revision,
                        replacement,
                    )
                    .await,
                Err(RepositoryError::Unavailable),
                "boundary {target}"
            );
            assert_eq!(store.exact_put_failures(), vec![target.clone()]);

            let current = repository
                .get_model(&initial.id)
                .await
                .expect("current model")
                .record;
            let previous_summaries = previous
                .outputs
                .iter()
                .map(|output| output.summary.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                current.current_successful_source_revision, initial.desired_source_revision,
                "boundary {target}"
            );
            assert_eq!(current.current_successful_outputs, previous_summaries);
            assert_eq!(
                current.current_successful_facts,
                Some(previous.outputs[1].summary.facts)
            );
            assert_eq!(
                store
                    .get(&outputs_manifest_key(
                        &initial.id,
                        &initial.desired_source_revision,
                    ))
                    .await
                    .expect("previous manifest")
                    .bytes,
                previous.manifest
            );

            for output in &previous.outputs {
                let output_id = &output.summary.output_id;
                assert_eq!(
                    repository
                        .geometry_output(&initial.id, &initial.desired_source_revision, output_id)
                        .await
                        .expect("previous geometry"),
                    output.glb
                );
                assert_eq!(
                    repository
                        .preview_output(&initial.id, &initial.desired_source_revision, output_id)
                        .await
                        .expect("previous preview"),
                    output.preview
                );
                assert_eq!(
                    repository
                        .geometry_output(
                            &initial.id,
                            &replacement_model.desired_source_revision,
                            output_id,
                        )
                        .await,
                    Err(RepositoryError::NotFound)
                );
                assert_eq!(
                    repository
                        .preview_output(
                            &initial.id,
                            &replacement_model.desired_source_revision,
                            output_id,
                        )
                        .await,
                    Err(RepositoryError::NotFound)
                );
                for projection in TechnicalProjection::ALL {
                    assert_eq!(
                        repository
                            .output_projection_image(
                                &initial.id,
                                &initial.desired_source_revision,
                                output_id,
                                projection,
                            )
                            .await
                            .expect("previous technical projection"),
                        output.projections.get(projection).clone()
                    );
                    assert_eq!(
                        repository
                            .output_projection_image(
                                &initial.id,
                                &replacement_model.desired_source_revision,
                                output_id,
                                projection,
                            )
                            .await,
                        Err(RepositoryError::NotFound)
                    );
                    if let Some(shaded) = &output.shaded {
                        assert_eq!(
                            repository
                                .shaded_projection_image(
                                    &initial.id,
                                    &initial.desired_source_revision,
                                    projection,
                                )
                                .await
                                .expect("previous shaded projection"),
                            shaded.get(projection).clone()
                        );
                        assert_eq!(
                            repository
                                .shaded_projection_image(
                                    &initial.id,
                                    &replacement_model.desired_source_revision,
                                    projection,
                                )
                                .await,
                            Err(RepositoryError::NotFound)
                        );
                    }
                }
            }
            assert_eq!(
                repository
                    .geometry(&initial.id, &initial.desired_source_revision)
                    .await
                    .expect("previous primary geometry"),
                previous.outputs[1].glb
            );
            assert_eq!(
                repository
                    .preview(&initial.id, &initial.desired_source_revision)
                    .await
                    .expect("previous primary preview"),
                previous.outputs[1].preview
            );
        }
    }

    #[tokio::test]
    async fn projection_storage_failure_cannot_advance_current_success() {
        let store = Arc::new(FailingStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        store.fail_projection_put.store(true, Ordering::SeqCst);

        assert_eq!(
            repository
                .complete_render(&model.id, &model.desired_source_revision, rendered(b"glb"),)
                .await,
            Err(RepositoryError::Unavailable)
        );
        let unchanged = repository.get_model(&model.id).await.expect("model").record;
        assert_eq!(unchanged.render_state, StoredRenderState::Pending);
        assert!(unchanged.current_successful_source_revision.is_empty());
    }

    #[tokio::test]
    async fn shaded_storage_failure_and_immutable_conflict_cannot_advance_current_success() {
        let store = Arc::new(FailingStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        store.fail_shaded_put.store(true, Ordering::SeqCst);
        assert_eq!(
            repository
                .complete_render(&model.id, &model.desired_source_revision, rendered(b"glb"))
                .await,
            Err(RepositoryError::Unavailable)
        );
        assert!(
            repository
                .get_model("part")
                .await
                .expect("model")
                .record
                .current_successful_source_revision
                .is_empty()
        );

        let output = rendered(b"glb");
        store
            .inner
            .put(
                &output_shaded_projection_key(
                    &model.id,
                    &model.desired_source_revision,
                    "primary",
                    TechnicalProjection::Isometric,
                ),
                Bytes::from_static(b"different-shaded"),
                PutCondition::Absent,
            )
            .await
            .expect("store conflicting shaded image");
        assert_eq!(
            repository
                .complete_render(&model.id, &model.desired_source_revision, output)
                .await,
            Err(RepositoryError::Conflict)
        );
        assert!(
            repository
                .get_model("part")
                .await
                .expect("model")
                .record
                .current_successful_source_revision
                .is_empty()
        );
    }

    #[tokio::test]
    async fn mismatched_immutable_conflicts_cannot_advance_metadata() {
        for mismatch_preview in [false, true] {
            let store = Arc::new(InMemoryObjectStore::default());
            let repository = Repository::new(store.clone());
            let model = repository
                .create_model("part", "Part", b"source")
                .await
                .expect("create model");
            let output = rendered(b"candidate-glb");
            if mismatch_preview {
                store
                    .put(
                        &output_geometry_key(&model.id, &model.desired_source_revision, "primary"),
                        output.outputs[0].glb.clone(),
                        PutCondition::Absent,
                    )
                    .await
                    .expect("store matching GLB");
                store
                    .put(
                        &output_preview_key(&model.id, &model.desired_source_revision, "primary"),
                        Bytes::from_static(b"<svg><path/></svg>"),
                        PutCondition::Absent,
                    )
                    .await
                    .expect("store mismatched preview");
            } else {
                store
                    .put(
                        &output_geometry_key(&model.id, &model.desired_source_revision, "primary"),
                        Bytes::from_static(b"different-glb"),
                        PutCondition::Absent,
                    )
                    .await
                    .expect("store mismatched GLB");
            }

            assert_eq!(
                repository
                    .complete_render(&model.id, &model.desired_source_revision, output)
                    .await,
                Err(RepositoryError::Conflict)
            );
            let unchanged = repository.get_model(&model.id).await.expect("model").record;
            assert_eq!(unchanged.render_state, StoredRenderState::Pending);
            assert!(unchanged.current_successful_source_revision.is_empty());
            assert!(unchanged.current_successful_facts.is_none());
        }
    }

    #[tokio::test]
    async fn stale_completion_does_not_replace_current_facts() {
        let repository = repository();
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("create");
        let second = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("edit")
            .record;
        repository
            .complete_render(
                &first.id,
                &first.desired_source_revision,
                rendered(b"stale"),
            )
            .await
            .expect("ignore stale completion");

        let stored = repository.get_model(&first.id).await.expect("model").record;
        assert_eq!(
            stored.desired_source_revision,
            second.desired_source_revision
        );
        assert!(stored.current_successful_source_revision.is_empty());
        assert!(stored.current_successful_facts.is_none());
        assert_eq!(stored.render_state, StoredRenderState::Pending);
        assert_eq!(
            repository
                .store
                .get(&geometry_key(&first.id, &first.desired_source_revision))
                .await,
            Err(StorageError::NotFound)
        );
    }

    #[tokio::test]
    async fn orphaned_stale_artifacts_cannot_attach_unrelated_facts() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let first = repository
            .create_model("part", "Part", b"first")
            .await
            .expect("create model");
        let second = repository
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[SourcePatch {
                    old: "first".to_owned(),
                    new: "second".to_owned(),
                }]),
            )
            .await
            .expect("edit to second source")
            .record;
        store
            .put(
                &output_geometry_key(&first.id, &first.desired_source_revision, "primary"),
                Bytes::from_static(b"stale-glb"),
                PutCondition::Absent,
            )
            .await
            .expect("store orphaned GLB");
        store
            .put(
                &output_preview_key(&first.id, &first.desired_source_revision, "primary"),
                Bytes::from_static(b"<svg></svg>"),
                PutCondition::Absent,
            )
            .await
            .expect("store orphaned preview");
        let returned = repository
            .edit_model(
                &second.id,
                &second.desired_source_revision,
                None,
                Some(&[SourcePatch {
                    old: "second".to_owned(),
                    new: "first".to_owned(),
                }]),
            )
            .await
            .expect("return to first source")
            .record;
        let mut unrelated = rendered(b"new-glb");
        unrelated.outputs[0].summary.facts.volume_cubic_millimeters = 999.0;
        unrelated.manifest = OutputManifest {
            format: OutputManifest::FORMAT.to_owned(),
            outputs: unrelated
                .outputs
                .iter()
                .map(|output| output.summary.clone())
                .collect(),
        }
        .canonical_bytes()
        .expect("manifest");

        assert_eq!(
            repository
                .complete_render(&returned.id, &returned.desired_source_revision, unrelated)
                .await,
            Err(RepositoryError::Conflict)
        );
        let unchanged = repository
            .get_model(&returned.id)
            .await
            .expect("model")
            .record;
        assert_eq!(unchanged.render_state, StoredRenderState::Pending);
        assert!(unchanged.current_successful_facts.is_none());
    }

    #[tokio::test]
    async fn first_render_failure_exposes_state_without_geometry() {
        let repository = repository();
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        repository
            .fail_render(&model.id, &model.desired_source_revision, "safe failure")
            .await
            .expect("fail first render");

        assert_eq!(
            repository
                .geometry(&model.id, &model.desired_source_revision)
                .await,
            Err(RepositoryError::NotFound)
        );
        let model = repository
            .get_model(&model.id)
            .await
            .expect("stored model")
            .record;
        assert_eq!(model.render_state, StoredRenderState::Failed);
        assert_eq!(model.render_error, "safe failure");
        assert!(model.current_successful_source_revision.is_empty());
    }

    #[tokio::test]
    async fn view_updates_and_deletes_require_expected_logical_etag() {
        let repository = repository();
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        let created = repository
            .put_view(&model.id, view(String::new()), None)
            .await
            .expect("create view");
        assert_eq!(
            repository
                .put_view(&model.id, view(created.id.clone()), Some("stale"))
                .await,
            Err(RepositoryError::Conflict)
        );
        assert_eq!(
            repository
                .delete_view(&model.id, &created.id, "stale")
                .await,
            Err(RepositoryError::Conflict)
        );
        repository
            .delete_view(&model.id, &created.id, &created.etag)
            .await
            .expect("delete with expected etag");
    }

    #[tokio::test]
    async fn list_views_rejects_a_corrupt_non_default_view() {
        let repository = repository();
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        let valid = repository
            .put_view(&model.id, view(String::new()), None)
            .await
            .expect("create view");
        let mut corrupt = valid;
        corrupt.id = "different-id".to_owned();
        repository
            .put_json(
                &view_key(&model.id, "corrupt-id"),
                &corrupt,
                PutCondition::Absent,
            )
            .await
            .expect("store corrupt view");

        assert_eq!(
            repository.list_views(&model.id).await,
            Err(RepositoryError::Corrupt)
        );
        assert!(
            repository
                .get_model(&model.id)
                .await
                .expect("model")
                .record
                .default_view_id
                .is_empty()
        );
    }

    #[tokio::test]
    async fn delete_view_keeps_default_reference_when_clearing_it_fails() {
        let store = Arc::new(FailingStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        let created = repository
            .put_view(&model.id, view(String::new()), None)
            .await
            .expect("create view");
        repository
            .set_default_view(&model.id, &created.id)
            .await
            .expect("set default");
        store.fail_model_put.store(true, Ordering::SeqCst);

        assert_eq!(
            repository
                .delete_view(&model.id, &created.id, &created.etag)
                .await,
            Err(RepositoryError::Unavailable)
        );
        assert_eq!(
            repository
                .get_model(&model.id)
                .await
                .expect("model")
                .record
                .default_view_id,
            created.id
        );
        repository
            .get_view(&model.id, &created.id)
            .await
            .expect("referenced view remains");
    }

    #[tokio::test]
    async fn delete_view_failure_leaves_an_unreferenced_retryable_view() {
        let store = Arc::new(FailingStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        let created = repository
            .put_view(&model.id, view(String::new()), None)
            .await
            .expect("create view");
        repository
            .set_default_view(&model.id, &created.id)
            .await
            .expect("set default");
        store.fail_delete.store(true, Ordering::SeqCst);

        assert_eq!(
            repository
                .delete_view(&model.id, &created.id, &created.etag)
                .await,
            Err(RepositoryError::Unavailable)
        );
        assert!(
            repository
                .get_model(&model.id)
                .await
                .expect("model")
                .record
                .default_view_id
                .is_empty()
        );
        repository
            .get_view(&model.id, &created.id)
            .await
            .expect("unreferenced view remains");
        repository
            .delete_view(&model.id, &created.id, &created.etag)
            .await
            .expect("retry deletion");
    }

    #[tokio::test]
    async fn reconciliation_requeues_interrupted_desired_revision() {
        let repository = repository();
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        repository
            .set_rendering(&model.id, &model.desired_source_revision)
            .await
            .expect("mark rendering");
        assert_eq!(
            repository.reconcile().await.expect("reconcile"),
            vec![(model.id.clone(), model.desired_source_revision.clone())]
        );
        assert_eq!(
            repository
                .get_model(&model.id)
                .await
                .expect("model")
                .record
                .render_state,
            StoredRenderState::Pending
        );
    }

    #[tokio::test]
    async fn reconciliation_requeues_pending_model_without_rewriting_it() {
        let store = Arc::new(FailingStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        store.fail_model_put.store(true, Ordering::SeqCst);

        assert_eq!(
            repository.reconcile().await.expect("reconcile"),
            vec![(model.id, model.desired_source_revision)]
        );
        assert!(store.fail_model_put.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn reconciliation_isolates_invalid_models_and_requeues_desired_revision() {
        let store = Arc::new(InMemoryObjectStore::default());
        let repository = Repository::new(store.clone());
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        repository
            .complete_render(&model.id, &model.desired_source_revision, rendered(b"glb"))
            .await
            .expect("complete render");
        let pending = repository
            .edit_model(
                &model.id,
                &model.desired_source_revision,
                None,
                Some(&[SourcePatch {
                    old: "source".to_owned(),
                    new: "updated source".to_owned(),
                }]),
            )
            .await
            .expect("edit source")
            .record;
        store
            .put(
                "models/corrupt/model.json",
                Bytes::from_static(b"not json"),
                PutCondition::Absent,
            )
            .await
            .expect("corrupt fixture");
        let missing_revision = "0".repeat(64);
        let missing = ModelRecord {
            id: "missing".to_owned(),
            name: "Missing".to_owned(),
            desired_source_revision: missing_revision,
            current_successful_source_revision: String::new(),
            render_state: StoredRenderState::Pending,
            render_error: String::new(),
            default_view_id: String::new(),
            current_successful_facts: None,
            current_successful_outputs: Vec::new(),
            updated_at: model.updated_at,
        };
        store
            .put(
                &model_key(&missing.id),
                Bytes::from(serde_json::to_vec(&missing).expect("serialize fixture")),
                PutCondition::Absent,
            )
            .await
            .expect("missing source fixture");

        assert_eq!(
            repository
                .reconcile()
                .await
                .expect("reconcile valid models"),
            vec![(pending.id, pending.desired_source_revision)]
        );
        assert_eq!(
            repository.validate_catalog().await,
            Err(RepositoryError::Corrupt)
        );
        repository
            .ready()
            .await
            .expect("invalid models do not block service");
    }

    #[tokio::test]
    async fn validation_rejects_a_successful_record_without_output_manifest() {
        let repository = Repository::new(Arc::new(InMemoryObjectStore::default()));
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        let loaded = repository.get_model(&model.id).await.expect("model");
        let mut invalid = loaded.record;
        invalid.current_successful_source_revision = invalid.desired_source_revision.clone();
        invalid.current_successful_facts = Some(rendered(b"").outputs[0].summary.facts);
        invalid.render_state = StoredRenderState::Ready;
        repository
            .save_model(&invalid, PutCondition::Matches(loaded.storage_etag))
            .await
            .expect("store fixture");

        assert_eq!(
            repository.validate_catalog().await,
            Err(RepositoryError::Corrupt)
        );
    }

    #[tokio::test]
    async fn validation_rejects_incomplete_multipart_artifacts() {
        let repository = repository();
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("accept source");
        repository
            .complete_render(&model.id, &model.desired_source_revision, rendered(b"glb"))
            .await
            .expect("complete render");
        repository
            .validate_catalog()
            .await
            .expect("complete multipart graph");

        let key = output_projection_key(
            &model.id,
            &model.desired_source_revision,
            "primary",
            TechnicalProjection::Bottom,
        );
        let stored = repository.store.get(&key).await.expect("stored projection");
        repository
            .store
            .delete(&key, &stored.etag)
            .await
            .expect("remove projection");

        assert_eq!(
            repository.validate_catalog().await,
            Err(RepositoryError::NotFound)
        );
    }

    #[tokio::test]
    async fn validation_rejects_successful_metadata_without_facts() {
        let repository = repository();
        let model = repository
            .create_model("part", "Part", b"source")
            .await
            .expect("create model");
        repository
            .complete_render(&model.id, &model.desired_source_revision, rendered(b"glb"))
            .await
            .expect("complete render");
        let loaded = repository.get_model(&model.id).await.expect("model");
        let mut invalid = loaded.record;
        invalid.current_successful_facts = None;
        repository
            .save_model(&invalid, PutCondition::Matches(loaded.storage_etag))
            .await
            .expect("store invalid fixture");

        assert_eq!(
            repository.validate_catalog().await,
            Err(RepositoryError::Corrupt)
        );
    }
}
