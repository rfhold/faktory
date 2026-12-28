//! Process-local bearer links for exact, current printable exports.

use std::{
    io::{Cursor, Write as _},
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    extract::{RawQuery, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use bytes::Bytes;
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use zip::{ZipWriter, write::SimpleFileOptions};

use crate::{
    model::{Repository, RepositoryError},
    render::{StlCoordinator, StlError},
};

const TTL: i64 = 300;
const MAX_SET_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct PrintLinks {
    origin: String,
    key: hmac::Key,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    model: String,
    revision: String,
    output: Option<String>,
    expires: i64,
}

impl Grant {
    async fn select(&self, repository: &Repository) -> Result<Vec<String>, RepositoryError> {
        let record = repository
            .current_model(&self.model, &self.revision)
            .await?;
        let selected: Vec<_> = record
            .current_successful_outputs
            .into_iter()
            .filter(|o| {
                o.printable == Some(true)
                    && self.output.as_ref().is_none_or(|id| id == &o.output_id)
            })
            .map(|o| o.output_id)
            .collect();
        if selected.is_empty() {
            return Err(RepositoryError::NotFound);
        }
        Ok(selected)
    }

    fn filename(&self) -> String {
        self.output.as_ref().map_or_else(
            || format!("{}-print-set.zip", self.model),
            |id| format!("{}-{id}.stl", self.model),
        )
    }
}

impl PrintLinks {
    pub(crate) fn new(base: &str) -> Result<Self, String> {
        let invalid = || "invalid public base URL".to_owned();
        let url = url::Url::parse(base).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let key = hmac::Key::generate(hmac::HMAC_SHA256, &ring::rand::SystemRandom::new())
            .map_err(|_| "print link key unavailable".to_owned())?;
        Ok(Self {
            origin: url.origin().ascii_serialization(),
            key,
        })
    }

    pub(crate) async fn issue(
        &self,
        repository: &Repository,
        model: &str,
        revision: &str,
        output: Option<&str>,
    ) -> Result<Value, RepositoryError> {
        let grant = Grant {
            model: model.to_owned(),
            revision: revision.to_owned(),
            output: output.map(str::to_owned),
            expires: chrono::Utc::now().timestamp() + TTL,
        };
        grant.select(repository).await?;
        let token = self.sign(&grant);
        Ok(json!({"url":format!("{}/print?token={token}",self.origin),"filename":grant.filename()}))
    }

    fn sign(&self, grant: &Grant) -> String {
        let payload = BASE64.encode(serde_json::to_vec(grant).expect("serializable grant"));
        let tag = hmac::sign(&self.key, payload.as_bytes());
        format!("{payload}.{}", BASE64.encode(tag))
    }

    fn verify(&self, query: &str) -> Option<Grant> {
        if query.len() > 1024 {
            return None;
        }
        let (payload, tag) = query.strip_prefix("token=")?.split_once('.')?;
        hmac::verify(&self.key, payload.as_bytes(), &BASE64.decode(tag).ok()?).ok()?;
        let grant: Grant = serde_json::from_slice(&BASE64.decode(payload).ok()?).ok()?;
        (grant.expires > chrono::Utc::now().timestamp()).then_some(grant)
    }

    pub(crate) fn router(&self, repository: Repository, stl: StlCoordinator) -> Router {
        Router::new()
            .route("/print", get(download))
            .route("/print/save", get(save_page))
            .with_state(Downloads {
                links: self.clone(),
                repository,
                stl,
                slots: Arc::new(Semaphore::new(2)),
            })
    }
}

#[derive(Clone)]
struct Downloads {
    links: PrintLinks,
    repository: Repository,
    stl: StlCoordinator,
    slots: Arc<Semaphore>,
}

struct DownloadBody {
    bytes: Bytes,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

impl AsRef<[u8]> for DownloadBody {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

async fn save_page(
    State(state): State<Downloads>,
    RawQuery(query): RawQuery,
) -> Result<Response, StatusCode> {
    let query = query.as_deref().unwrap_or_default();
    let grant = state.links.verify(query).ok_or(StatusCode::FORBIDDEN)?;
    let filename = grant.filename();
    // Verified query consists only of the token prefix and base64url components.
    let page = format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="refresh" content="0;url=/print?{query}">
<title>Faktory download</title>
<style>body{{background:#000;color:#f1f3f7;font:1rem/1.6 system-ui,sans-serif;margin:8vw;overflow-wrap:anywhere}}a{{color:#b3c7e6}}</style>
<h1>Preparing your download</h1><p>{filename}</p>
<p>If the download does not start, <a href="/print?{query}">try again</a>.</p></html>"#
    );
    Ok(([
        (header::CACHE_CONTROL, "private, no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'"),
    ], axum::response::Html(page)).into_response())
}

async fn download(
    State(state): State<Downloads>,
    RawQuery(query): RawQuery,
) -> Result<Response, StatusCode> {
    let grant = state
        .links
        .verify(query.as_deref().unwrap_or_default())
        .ok_or(StatusCode::FORBIDDEN)?;
    tokio::time::timeout(Duration::from_mins(5), state.export(grant))
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
}

impl Downloads {
    async fn export(&self, grant: Grant) -> Result<Response, StatusCode> {
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let select = || async {
            grant
                .select(&self.repository)
                .await
                .map_err(|err| match err {
                    RepositoryError::NotFound | RepositoryError::Invalid => StatusCode::NOT_FOUND,
                    _ => StatusCode::SERVICE_UNAVAILABLE,
                })
        };
        let ids = select().await?;
        let mut files = Vec::new();
        let mut total = 0;
        for id in &ids {
            let bytes = self
                .stl
                .get(grant.model.clone(), grant.revision.clone(), id.clone())
                .await
                .map_err(|error| match error {
                    StlError::NotFound => StatusCode::NOT_FOUND,
                    StlError::InvalidGeometry => StatusCode::UNPROCESSABLE_ENTITY,
                    StlError::Timeout => StatusCode::GATEWAY_TIMEOUT,
                    StlError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                })?;
            total += bytes.len();
            if total > MAX_SET_BYTES {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            files.push((format!("{}-{id}.stl", grant.model), bytes));
        }
        let (mime, body) = if grant.output.is_some() {
            ("model/stl", files.pop().ok_or(StatusCode::NOT_FOUND)?.1)
        } else {
            let archive = tokio::task::spawn_blocking(move || archive(files, total))
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            ("application/zip", archive)
        };
        if ids != select().await? {
            return Err(StatusCode::NOT_FOUND);
        }
        let disposition = format!("attachment; filename=\"{}\"", grant.filename());
        Ok((
            [
                (header::CONTENT_TYPE, mime),
                (header::CONTENT_DISPOSITION, &disposition),
                (header::CACHE_CONTROL, "private, no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::REFERRER_POLICY, "no-referrer"),
            ],
            Bytes::from_owner(DownloadBody {
                bytes: body,
                _slot: slot,
            }),
        )
            .into_response())
    }
}

fn archive(files: Vec<(String, Bytes)>, total: usize) -> zip::result::ZipResult<Bytes> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::with_capacity(total + 32 * 1024)));
    for (name, bytes) in files {
        zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        zip.write_all(&bytes)?;
    }
    Ok(Bytes::from(zip.finish()?.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_grants_bind_scope_origin_key_and_expiry() {
        let links = PrintLinks::new("https://example.org").unwrap();
        let mut grant = Grant {
            model: "model".into(),
            revision: "a".repeat(64),
            output: Some("part".into()),
            expires: chrono::Utc::now().timestamp() + TTL,
        };
        let token = links.sign(&grant);
        let query = format!("token={token}");
        assert!(links.verify(&query).is_some());
        let other = PrintLinks::new("https://example.org").unwrap();
        assert!(other.verify(&query).is_none());
        assert!(links.verify(&format!("{query}&token={token}")).is_none());
        grant.output = None;
        let (_, signature) = token.split_once('.').unwrap();
        let payload = BASE64.encode(serde_json::to_vec(&grant).unwrap());
        assert!(
            links
                .verify(&format!("token={payload}.{signature}"))
                .is_none()
        );
        grant.expires = chrono::Utc::now().timestamp();
        assert!(
            links
                .verify(&format!("token={}", links.sign(&grant)))
                .is_none()
        );
        for base in [
            "https://example.org/path",
            "https://user@example.org",
            "file:///tmp",
        ] {
            assert!(PrintLinks::new(base).is_err());
        }
    }
}
