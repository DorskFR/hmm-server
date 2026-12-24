//! Removes images that no report names: what is left when a put loses its reply, or when a server
//! dies between the upload and the commit.

use std::sync::Arc;
use std::time::Duration;

use anyhow::ensure;
use chrono::Utc;
use object_store::path::Path;
use object_store::{ObjectMeta, ObjectStoreExt};
use sqlx::PgPool;

use crate::AppState;
use crate::config::Sweep;

const EVERY: Duration = Duration::from_hours(24);
pub const MIN_AGE: Duration = Duration::from_hours(24);
const BATCH: usize = 500;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub orphans: usize,
    pub bytes: u64,
    pub deleted: usize,
}

/// Whether a key looks like one ingest wrote. Anything else in the bucket is left alone. The
/// character check also ensures that the key is spelled the same in the store and in the database:
/// the store escapes a project called `..`.
fn is_image_key(key: &str) -> bool {
    let parts: Vec<&str> = key.split('/').collect();
    let plain = |part: &&str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    parts.len() == 3
        && parts.iter().all(plain)
        && key.rsplit_once('.').is_some_and(|(_, ext)| ext == "png")
}

async fn unnamed(db: &PgPool, keys: &[&str]) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT key FROM unnest($1::text[]) AS key \
         WHERE NOT EXISTS (SELECT 1 FROM attachments a WHERE a.object_key = key)",
    )
    .bind(keys)
    .fetch_all(db)
    .await
}

/// Records the keys no report names, after which no report can name them. The lock waits for
/// reports being committed and holds back new ones, so none is missed in between.
async fn condemn(db: &PgPool, keys: &[&str], sizes: &[i64]) -> sqlx::Result<Vec<String>> {
    let mut tx = db.begin().await?;
    sqlx::query("LOCK TABLE attachments IN SHARE MODE").execute(&mut *tx).await?;
    let condemned = sqlx::query_scalar(
        "INSERT INTO swept_objects (object_key, bytes) \
         SELECT key, bytes FROM unnest($1::text[], $2::bigint[]) AS found (key, bytes) \
         WHERE NOT EXISTS (SELECT 1 FROM attachments a WHERE a.object_key = key) \
         ON CONFLICT (object_key) DO UPDATE SET swept_at = now() RETURNING object_key",
    )
    .bind(keys)
    .bind(sizes)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(condemned)
}

async fn settle(
    state: &AppState,
    batch: &[ObjectMeta],
    mode: Sweep,
    swept: &mut Swept,
) -> anyhow::Result<()> {
    let keys: Vec<&str> = batch.iter().map(|object| object.location.as_ref()).collect();
    let orphans = match mode {
        Sweep::Report => unnamed(&state.db, &keys).await?,
        Sweep::Delete => {
            let sizes: Vec<i64> =
                batch.iter().map(|o| i64::try_from(o.size).unwrap_or(i64::MAX)).collect();
            condemn(&state.db, &keys, &sizes).await?
        }
    };
    for object in batch.iter().filter(|o| orphans.iter().any(|key| key == o.location.as_ref())) {
        let (key, bytes, modified) = (&object.location, object.size, object.last_modified);
        swept.orphans += 1;
        swept.bytes += bytes;
        if mode == Sweep::Report {
            tracing::info!(%key, bytes, %modified, "orphaned image found, kept: HMM_SWEEP is report");
            continue;
        }
        match state.blobs.delete(key).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => {
                swept.deleted += 1;
                tracing::info!(%key, bytes, %modified, "orphaned image deleted");
            }
            Err(err) => tracing::error!(error = ?err, %key, "deleting an orphaned image"),
        }
    }
    Ok(())
}

async fn folders(state: &AppState, prefix: Option<&Path>) -> object_store::Result<Vec<Path>> {
    Ok(state.blobs.list_with_delimiter(prefix).await?.common_prefixes)
}

pub async fn sweep(state: &AppState, mode: Sweep, min_age: Duration) -> anyhow::Result<Swept> {
    let before = Utc::now() - min_age;
    let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM attachments)")
        .fetch_one(&state.db)
        .await?;
    ensure!(
        known || mode == Sweep::Report,
        "the database names no image at all; is it the one that belongs to this bucket?"
    );
    let mut swept = Swept::default();
    let mut batch = Vec::new();
    for project in folders(state, None).await? {
        for report in folders(state, Some(&project)).await? {
            let objects = state.blobs.list_with_delimiter(Some(&report)).await?.objects;
            batch.extend(
                objects
                    .into_iter()
                    .filter(|o| o.last_modified < before && is_image_key(o.location.as_ref())),
            );
            if batch.len() >= BATCH {
                settle(state, &batch, mode, &mut swept).await?;
                batch.clear();
            }
        }
    }
    if !batch.is_empty() {
        settle(state, &batch, mode, &mut swept).await?;
    }
    Ok(swept)
}

pub async fn run(state: Arc<AppState>, mode: Sweep) {
    let mut tick = tokio::time::interval(EVERY);
    loop {
        tick.tick().await;
        match sweep(&state, mode, MIN_AGE).await {
            Ok(Swept { orphans, bytes, deleted }) => {
                tracing::info!(?mode, orphans, bytes, deleted, "sweep of orphaned images done");
            }
            Err(err) => tracing::error!(error = ?err, "sweeping orphaned images"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_image_key;

    #[test]
    fn only_keys_that_ingest_writes_are_swept() {
        for key in ["shop/r_1/a1-Ab12Cd34.png", "shop/r_1/a1.png", "a.b/r-1/a_1.png"] {
            assert!(is_image_key(key), "{key}");
        }
        for key in [
            "backup.png",
            "shop/a1.png",
            "shop/r_1/a1.sql",
            "shop/r_1/deep/a1.png",
            "%2E%2E/r_1/a1.png",
            "shop//a1.png",
        ] {
            assert!(!is_image_key(key), "{key}");
        }
    }
}
