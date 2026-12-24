use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use serde_json::{Value, json};
use sqlx::PgExecutor;
use sqlx::types::Json as Jsonb;

use crate::policy::{Denied, Policy};
use crate::webhook::{self, StorageWarning};
use crate::{AppState, auth, envelope, events, redact};

pub const KEY_HEADER: &str = "x-hmm-key";
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

pub struct Reject {
    status: StatusCode,
    error: &'static str,
    details: Vec<String>,
    retry_after: Option<Duration>,
}

impl Reject {
    const fn new(status: StatusCode, error: &'static str) -> Self {
        Self { status, error, details: Vec::new(), retry_after: None }
    }

    const fn too_many(error: &'static str, wait: Duration) -> Self {
        let mut reject = Self::new(StatusCode::TOO_MANY_REQUESTS, error);
        reject.retry_after = Some(wait);
        reject
    }

    const fn full() -> Self {
        Self::new(StatusCode::INSUFFICIENT_STORAGE, "storage budget reached")
    }
}

impl IntoResponse for Reject {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.error });
        if !self.details.is_empty() {
            body["details"] = json!(self.details);
        }
        let mut response = (self.status, Json(body)).into_response();
        if let Some(wait) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(wait.as_secs().max(1)));
        }
        response
    }
}

/// The database or the object store failed: the report is fine and the sender should try again.
fn unavailable(context: &'static str) -> impl Fn(anyhow::Error) -> Reject {
    move |err| {
        tracing::error!(error = ?err, "{context}");
        Reject::new(StatusCode::SERVICE_UNAVAILABLE, "storage unavailable")
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty())
}

struct Blob {
    id: String,
    width: i64,
    height: i64,
    key: String,
    data: Vec<u8>,
}

fn blobs_of(report: &mut Value, project: &str, id: &str) -> Result<Vec<Blob>, Reject> {
    let mut blobs = Vec::new();
    for attachment in report["attachments"].as_array_mut().into_iter().flatten() {
        let data = attachment["data"].take();
        let data = STANDARD
            .decode(data.as_str().unwrap_or_default())
            .ok()
            .filter(|bytes| bytes.starts_with(PNG_MAGIC))
            .ok_or(Reject::new(StatusCode::BAD_REQUEST, "an attachment is not a PNG image"))?;
        let attachment_id = attachment["id"].as_str().unwrap_or_default().to_owned();
        let key = format!("{project}/{id}/{attachment_id}-{}.png", auth::random_alnum(8));
        let entry = attachment.as_object_mut().expect("validated as an object");
        entry.remove("data");
        entry.insert("bytes".into(), json!(data.len()));
        entry.insert("key".into(), json!(key));
        blobs.push(Blob {
            id: attachment_id,
            width: attachment["width"].as_i64().unwrap_or_default(),
            height: attachment["height"].as_i64().unwrap_or_default(),
            key,
            data,
        });
    }
    Ok(blobs)
}

pub async fn forget(blobs: &dyn ObjectStore, keys: &[Path]) {
    for key in keys {
        match blobs.delete(key).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
            Err(err) => {
                tracing::error!(error = ?err, %key, "removing the image of a report that is not kept");
            }
        }
    }
}

fn bytes_of(blobs: &[Blob]) -> u64 {
    blobs.iter().map(|blob| blob.data.len() as u64).sum()
}

async fn upload(state: &AppState, blobs: &[Blob], keys: &[Path]) -> anyhow::Result<()> {
    let all = async {
        for (key, blob) in keys.iter().zip(blobs) {
            state.blobs.put(key, PutPayload::from(blob.data.clone())).await?;
        }
        Ok(())
    };
    tokio::time::timeout(state.upload_timeout, all).await.context("uploading the attachments")?
}

enum Insert {
    Stored {
        queued: u64,
    },
    Duplicate,
    OverBudget,
    Failed(anyhow::Error),
    /// The connection broke during the commit: the report may or may not be there.
    Unknown(anyhow::Error),
}

enum Stored {
    Kept { queued: u64 },
    Duplicate,
    OverBudget,
}

/// Uploads before the transaction, so that a slow object store never holds a database connection
/// and `received_at` is never much older than the moment the report can be read. The keys are new
/// for every attempt; they are removed again unless the rows that name them were committed.
async fn store(
    state: &AppState,
    report: &Value,
    blobs: &[Blob],
    origin: Option<&str>,
) -> anyhow::Result<Stored> {
    let keys: Vec<Path> = blobs.iter().map(|blob| Path::from(blob.key.as_str())).collect();
    let store = state.blobs.as_ref();
    if let Err(err) = upload(state, blobs, &keys).await {
        forget(store, &keys).await;
        return Err(err);
    }
    match insert(state, report, blobs, origin).await {
        Insert::Stored { queued } => Ok(Stored::Kept { queued }),
        Insert::Duplicate => {
            forget(store, &keys).await;
            Ok(Stored::Duplicate)
        }
        Insert::OverBudget => {
            forget(store, &keys).await;
            Ok(Stored::OverBudget)
        }
        Insert::Failed(err) => {
            forget(store, &keys).await;
            Err(err)
        }
        Insert::Unknown(err) => {
            let names: Vec<&str> = blobs.iter().map(|blob| blob.key.as_str()).collect();
            let kept: sqlx::Result<i64> =
                sqlx::query_scalar("SELECT count(*) FROM attachments WHERE object_key = ANY($1)")
                    .bind(&names)
                    .fetch_one(&state.db)
                    .await;
            match kept {
                Ok(0) => forget(store, &keys).await,
                Ok(_) => {}
                Err(lookup) => {
                    tracing::error!(error = ?lookup, ?names, "attachments kept: the report may exist");
                }
            }
            Err(err)
        }
    }
}

async fn insert(state: &AppState, report: &Value, blobs: &[Blob], origin: Option<&str>) -> Insert {
    let (tx, queued, warnings) = match insert_rows(state, report, blobs, origin).await {
        Ok(Rows::Written { tx, queued, warnings }) => (tx, queued, warnings),
        Ok(Rows::Duplicate) => return Insert::Duplicate,
        Ok(Rows::OverBudget) => return Insert::OverBudget,
        Err(err) => return Insert::Failed(err),
    };
    match tx.commit().await {
        Ok(()) => {
            for StorageWarning { project, used_bytes, budget_bytes } in warnings {
                let project = project.as_deref().unwrap_or("all");
                tracing::warn!(project, used_bytes, budget_bytes, "storage budget half used");
            }
            Insert::Stored { queued }
        }
        Err(err) => Insert::Unknown(err.into()),
    }
}

enum Rows {
    Written {
        tx: sqlx::Transaction<'static, sqlx::Postgres>,
        queued: u64,
        warnings: Vec<StorageWarning>,
    },
    Duplicate,
    OverBudget,
}

async fn insert_rows(
    state: &AppState,
    report: &Value,
    blobs: &[Blob],
    origin: Option<&str>,
) -> anyhow::Result<Rows> {
    let project = report["project"].as_str().unwrap_or_default();
    let id = report["id"].as_str().unwrap_or_default();
    let mut tx = state.db.begin().await?;
    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO reports (project, id, kind, category, fingerprint, comment, page_url, \
         client_name, client_version, created_at, origin, envelope) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10::timestamptz, $11, $12) \
         ON CONFLICT DO NOTHING RETURNING octet_length(envelope::text)::bigint",
    )
    .bind(project)
    .bind(id)
    .bind(report["kind"].as_str())
    .bind(report["category"].as_str())
    .bind(report["fingerprint"].as_str())
    .bind(report["comment"].as_str())
    .bind(report["page"]["url"].as_str())
    .bind(report["client"]["name"].as_str())
    .bind(report["client"]["version"].as_str())
    .bind(report["createdAt"].as_str())
    .bind(origin)
    .bind(Jsonb(report))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(envelope_bytes) = inserted else { return Ok(Rows::Duplicate) };
    for blob in blobs {
        sqlx::query(
            "INSERT INTO attachments (project, report_id, id, mime, width, height, bytes, object_key) \
             VALUES ($1, $2, $3, 'image/png', $4, $5, $6, $7)",
        )
        .bind(project)
        .bind(id)
        .bind(&blob.id)
        .bind(i32::try_from(blob.width).unwrap_or(i32::MAX))
        .bind(i32::try_from(blob.height).unwrap_or(i32::MAX))
        .bind(i64::try_from(blob.data.len()).unwrap_or(i64::MAX))
        .bind(&blob.key)
        .execute(&mut *tx)
        .await?;
    }
    let bytes = bytes_of(blobs);
    let added = bytes.saturating_add(u64::try_from(envelope_bytes).unwrap_or(0));
    let usage = Usage::read(&mut *tx, project).await?;
    if usage.over(&state.policy, project) {
        return Ok(Rows::OverBudget);
    }
    let received = json!({ "attachments": blobs.len(), "bytes": bytes });
    events::record(&mut *tx, project, id, events::SYSTEM, "received", received).await?;
    let mut queued = webhook::enqueue(&mut tx, project, id, webhook::CREATED, json!({})).await?;
    let warnings = usage.half_reached(added, &state.policy, project);
    for warning in &warnings {
        queued += webhook::enqueue_storage(&mut tx, warning).await?;
    }
    Ok(Rows::Written { tx, queued, warnings })
}

#[derive(Clone, Copy)]
struct Usage {
    total: u64,
    project: u64,
}

impl Usage {
    /// Bytes kept, attachments plus the stored envelopes, as counted by the database. Once the
    /// transaction of `executor` has written a report, no other can change these until it ends.
    async fn read<'e>(executor: impl PgExecutor<'e>, project: &str) -> sqlx::Result<Self> {
        let (total, mine): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(max(bytes) FILTER (WHERE project = ''), 0), \
             COALESCE(max(bytes) FILTER (WHERE project = $1), 0) \
             FROM storage_usage WHERE project IN ('', $1)",
        )
        .bind(project)
        .fetch_one(executor)
        .await?;
        let bytes = |n: i64| u64::try_from(n).unwrap_or(0);
        Ok(Self { total: bytes(total), project: bytes(mine) })
    }

    fn plus(self, bytes: u64) -> Self {
        Self {
            total: self.total.saturating_add(bytes),
            project: self.project.saturating_add(bytes),
        }
    }

    fn over(self, policy: &Policy, project: &str) -> bool {
        self.total > policy.storage_budget_bytes || self.project > policy.project_budget(project)
    }

    /// The budgets this usage has brought to half, coming from `added` bytes less.
    fn half_reached(self, added: u64, policy: &Policy, project: &str) -> Vec<StorageWarning> {
        [
            (None, self.total, policy.storage_budget_bytes),
            (Some(project), self.project, policy.project_budget(project)),
        ]
        .into_iter()
        .filter(|(_, used, budget)| {
            let half = budget / 2;
            *used >= half && used.saturating_sub(added) < half
        })
        .map(|(project, used_bytes, budget_bytes)| StorageWarning {
            project: project.map(str::to_owned),
            used_bytes,
            budget_bytes,
        })
        .collect()
    }
}

pub async fn receive(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Reject> {
    let key = header_str(&headers, KEY_HEADER)
        .ok_or(Reject::new(StatusCode::UNAUTHORIZED, "missing x-hmm-key"))?;
    let mut report: Value = serde_json::from_slice(&body)
        .map_err(|_| Reject::new(StatusCode::BAD_REQUEST, "invalid body"))?;
    envelope::validate(&report).map_err(|details| Reject {
        status: StatusCode::BAD_REQUEST,
        error: "invalid envelope",
        details,
        retry_after: None,
    })?;
    let project = report["project"].as_str().unwrap_or_default().to_owned();
    let id = report["id"].as_str().unwrap_or_default().to_owned();
    if project != key {
        return Err(Reject::new(StatusCode::BAD_REQUEST, "project key mismatch"));
    }

    let origin = header_str(&headers, header::ORIGIN.as_str());
    let address = header_str(&headers, "x-forwarded-for")
        .and_then(|list| list.rsplit(',').next())
        .map_or("-", str::trim)
        .to_owned();
    state.policy.admit(&project, origin).map_err(|denied| {
        Reject::new(
            StatusCode::FORBIDDEN,
            match denied {
                Denied::UnknownProject => "unknown project",
                Denied::Origin => "origin not allowed",
            },
        )
    })?;
    state
        .limiter
        .take(state.policy.rate_per_minute.map(u64::from), &project, &address, 1)
        .map_err(|wait| Reject::too_many("too many reports", wait))?;

    let known: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM reports WHERE project = $1 AND id = $2")
            .bind(&project)
            .bind(&id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| unavailable("looking up the report")(e.into()))?;
    if known.is_some() {
        return Ok((StatusCode::OK, Json(json!({ "id": id, "duplicate": true }))).into_response());
    }

    redact::envelope(&mut report);
    let blobs = blobs_of(&mut report, &project, &id)?;
    let incoming = bytes_of(&blobs).saturating_add(report.to_string().len() as u64);
    // Only spares the upload: what counts is the check made when the rows are written.
    let used = Usage::read(&state.db, &project)
        .await
        .map_err(|e| unavailable("measuring storage")(e.into()))?;
    if used.plus(incoming).over(&state.policy, &project) {
        return Err(Reject::full());
    }
    state
        .daily_bytes
        .take(Some(state.policy.daily_bytes_per_address), &project, &address, incoming)
        .map_err(|wait| Reject::too_many("daily allowance reached", wait))?;
    let attachments = blobs.len();
    let origin = origin.map(str::to_owned);
    // A sender that disconnects drops this handler; the task still finishes or cleans up.
    let task = {
        let (state, project) = (state.clone(), project.clone());
        tokio::spawn(async move {
            let stored = store(&state, &report, &blobs, origin.as_deref()).await;
            if !matches!(stored, Ok(Stored::Kept { .. })) {
                state.daily_bytes.give_back(&project, &address, incoming);
            }
            stored
        })
    };
    let stored = task
        .await
        .map_err(anyhow::Error::from)
        .and_then(|stored| stored)
        .map_err(unavailable("storing the report"))?;
    let queued = match stored {
        Stored::Kept { queued } => queued,
        Stored::Duplicate => 0,
        Stored::OverBudget => return Err(Reject::full()),
    };
    if queued > 0 {
        state.wake.notify_one();
    }

    tracing::info!(%project, %id, attachments, "report stored");
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": id }))).into_response())
}
