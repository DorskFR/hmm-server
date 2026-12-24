//! The additive migrations on a database that holds the data of the previous release. Needs
//! `DATABASE_URL_TEST`, and is skipped without it; it makes and drops a database of its own.

use std::str::FromStr;

use hmm_server::{MIGRATOR, migrate};
use sqlx::PgPool;
use sqlx::postgres::PgConnectOptions;

/// What the previous release runs when it stores a report.
async fn store(db: &PgPool, project: &str, id: &str, images: &[i64]) {
    let mut tx = db.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO reports (project, id, kind, comment, client_name, client_version, \
         created_at, envelope) \
         VALUES ($1, $2, 'feedback', 'x', 'c', '1', now(), \
         jsonb_build_object('id', $2, 'text', repeat('long ', 4000)))",
    )
    .bind(project)
    .bind(id)
    .execute(&mut *tx)
    .await
    .unwrap();
    for (n, bytes) in images.iter().enumerate() {
        sqlx::query(
            "INSERT INTO attachments \
             (project, report_id, id, mime, width, height, bytes, object_key) \
             VALUES ($1, $2, $3, 'image/png', 1, 1, $4, $1 || '/' || $2 || '/' || $3)",
        )
        .bind(project)
        .bind(id)
        .bind(format!("a{n}"))
        .bind(bytes)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

async fn counters(db: &PgPool) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT project, bytes FROM storage_usage WHERE bytes <> 0 ORDER BY project")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn measured(db: &PgPool) -> Vec<(String, i64)> {
    sqlx::query_as(
        "WITH kept AS (SELECT project, octet_length(envelope::text)::bigint AS n FROM reports \
         UNION ALL SELECT project, bytes FROM attachments) \
         SELECT '', sum(n)::bigint FROM kept HAVING count(*) > 0 UNION ALL \
         SELECT project, sum(n)::bigint FROM kept GROUP BY project ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

async fn check(db: &PgPool) {
    MIGRATOR.run(db).await.unwrap();
    store(db, "shop", "r1", &[1000, 200]).await;
    store(db, "shop", "r2", &[]).await;
    store(db, "docs", "r1", &[30]).await;
    sqlx::query(
        "INSERT INTO api_keys (name, prefix, hash, projects, scopes) \
         VALUES ('old', 'p', 'h', '{*}', '{admin}')",
    )
    .execute(db)
    .await
    .unwrap();

    migrate(db).await.unwrap();
    let backfilled = counters(db).await;
    assert_eq!(backfilled.len(), 3);
    assert_eq!(backfilled, measured(db).await);
    let versions: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(versions, 3, "the previous release refuses a version it does not know");
    MIGRATOR.run(db).await.unwrap();
    migrate(db).await.unwrap();

    store(db, "shop", "r3", &[5]).await;
    store(db, "new", "r1", &[7, 8]).await;
    assert_eq!(counters(db).await, measured(db).await, "kept while the previous release writes");
    sqlx::query("DELETE FROM reports WHERE project = 'shop'").execute(db).await.unwrap();
    sqlx::query("UPDATE reports SET envelope = '{}' WHERE project = 'docs'")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(counters(db).await, measured(db).await);
    sqlx::query("DELETE FROM reports").execute(db).await.unwrap();
    assert!(counters(db).await.is_empty(), "back to zero exactly");
}

#[tokio::test]
async fn the_previous_release_and_its_rows_survive_the_additive_migrations() {
    let Ok(url) = std::env::var("DATABASE_URL_TEST") else {
        eprintln!("DATABASE_URL_TEST is not set, skipping");
        return;
    };
    let admin = PgPool::connect(&url).await.unwrap();
    let name = format!("hmm_migration_{}", std::process::id());
    let run = |statement: String| sqlx::query(sqlx::AssertSqlSafe(statement)).execute(&admin);
    run(format!("CREATE DATABASE {name}")).await.unwrap();
    let options = PgConnectOptions::from_str(&url).unwrap().database(&name);
    let db = PgPool::connect_with(options).await.unwrap();
    let outcome = tokio::spawn({
        let db = db.clone();
        async move { check(&db).await }
    })
    .await;
    db.close().await;
    run(format!("DROP DATABASE {name} WITH (FORCE)")).await.unwrap();
    outcome.unwrap();
}
