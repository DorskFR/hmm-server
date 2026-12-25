//! End-to-end ingest tests. They need a throwaway Postgres behind `DATABASE_URL_TEST` and are
//! skipped without it. Each test uses its own project key, so they share one database.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::TryStreamExt;
use hmm_server::config::Sweep;
use hmm_server::policy::Policy;
use hmm_server::sweep::{self, Swept, sweep};
use hmm_server::{AppState, build_router, migrate};
use http_body_util::BodyExt;
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::throttle::{ThrottleConfig, ThrottledStore};
use object_store::{ObjectStore, ObjectStoreExt};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

struct App {
    router: Router,
    state: Arc<AppState>,
    db: PgPool,
    blobs: Arc<dyn ObjectStore>,
}

async fn app(policy: Option<&str>) -> Option<App> {
    app_on(policy, Arc::new(InMemory::new())).await
}

async fn app_on(policy: Option<&str>, store: Arc<dyn ObjectStore>) -> Option<App> {
    let Ok(url) = std::env::var("DATABASE_URL_TEST") else {
        eprintln!("DATABASE_URL_TEST is not set, skipping");
        return None;
    };
    let db = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    migrate(&db).await.unwrap();
    let mut state = AppState::new(db.clone(), store.clone(), Policy::parse(policy).unwrap());
    state.upload_timeout = Duration::from_secs(3);
    let state = Arc::new(state);
    let router = build_router(state.clone(), 32 * 1024 * 1024);
    Some(App { router, state, db, blobs: store })
}

fn report(project: &str) -> Value {
    let mut report: Value = serde_json::from_str(include_str!("fixtures/sample.json")).unwrap();
    report["project"] = json!(project);
    report["id"] = json!(format!("{project}-{}", std::process::id()));
    report
}

async fn post(
    app: &App,
    key: Option<&str>,
    origin: Option<&str>,
    body: String,
) -> (StatusCode, Value) {
    let mut request = Request::post("/v1/reports").header("content-type", "application/json");
    if let Some(key) = key {
        request = request.header("x-hmm-key", key);
    }
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    let response =
        app.router.clone().oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn send(app: &App, report: &Value) -> (StatusCode, Value) {
    post(app, report["project"].as_str(), None, report.to_string()).await
}

async fn stored(app: &App, report: &Value) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM reports WHERE project = $1 AND id = $2")
        .bind(report["project"].as_str())
        .bind(report["id"].as_str())
        .fetch_one(&app.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_report_is_stored_with_its_images_in_the_object_store() {
    let Some(app) = app(None).await else { return };
    let mut report = report("stores");
    report["comment"] = json!("login fails with token=abcd1234secret");
    let id = report["id"].as_str().unwrap().to_owned();

    let (status, body) = send(&app, &report).await;
    assert_eq!((status, &body["id"]), (StatusCode::ACCEPTED, &json!(id)));

    let (comment, kind, envelope): (String, String, sqlx::types::Json<Value>) = sqlx::query_as(
        "SELECT comment, kind, envelope FROM reports WHERE project = 'stores' AND id = $1",
    )
    .bind(&id)
    .fetch_one(&app.db)
    .await
    .unwrap();
    assert_eq!(comment, "login fails with token=[redacted]");
    assert_eq!(kind, "feedback");
    assert_eq!(envelope["attachments"][0].get("data"), None);
    let key = envelope["attachments"][0]["key"].as_str().unwrap();
    let suffix = key.strip_prefix(&format!("stores/{id}/att-1-")).unwrap();
    assert!(suffix.strip_suffix(".png").is_some_and(|s| s.len() == 8), "{key}");
    assert_eq!(envelope["items"][0]["target"]["selector"], "#buy");

    let rows: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT id, bytes, object_key FROM attachments WHERE project = 'stores' AND report_id = $1 ORDER BY id",
    )
    .bind(&id)
    .fetch_all(&app.db)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    let objects: Vec<_> = app.blobs.list(None).try_collect().await.unwrap();
    assert_eq!(objects.len(), 2);
    let png = app.blobs.get(&Path::from(rows[0].2.as_str())).await.unwrap().bytes().await.unwrap();
    assert!(png.starts_with(b"\x89PNG"));
    assert_eq!(i64::try_from(png.len()).unwrap(), rows[0].1);

    let events: Vec<(String, String, sqlx::types::Json<Value>)> = sqlx::query_as(
        "SELECT actor, type, data FROM report_events WHERE project = 'stores' AND report_id = $1",
    )
    .bind(&id)
    .fetch_all(&app.db)
    .await
    .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].0.as_str(), events[0].1.as_str()), ("system", "received"));
    assert_eq!(events[0].2.0, json!({ "attachments": 2, "bytes": rows[0].1 + rows[1].1 }));
}

#[tokio::test]
async fn a_report_with_a_text_cut_inside_an_emoji_is_stored() {
    let Some(app) = app(None).await else { return };
    let mut report = report("half-emoji");
    report["items"][0]["target"]["text"] = json!("Add HALF");
    let body = report.to_string().replace("HALF", r"\ud83d…");

    let (status, _) = post(&app, Some("half-emoji"), None, body).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let text: String = sqlx::query_scalar(
        "SELECT envelope #>> '{items,0,target,text}' FROM reports WHERE project = $1 AND id = $2",
    )
    .bind(report["project"].as_str())
    .bind(report["id"].as_str())
    .fetch_one(&app.db)
    .await
    .unwrap();
    assert_eq!(text, "Add \u{fffd}…");
}

#[tokio::test]
async fn a_repeated_report_is_acknowledged_and_stored_once() {
    let Some(app) = app(None).await else { return };
    let report = report("repeats");
    assert_eq!(send(&app, &report).await.0, StatusCode::ACCEPTED);
    let (status, body) = send(&app, &report).await;
    assert_eq!((status, &body["duplicate"]), (StatusCode::OK, &json!(true)));
    assert_eq!(stored(&app, &report).await, 1);
}

#[tokio::test]
async fn bad_requests_are_refused_and_nothing_is_stored() {
    let Some(app) = app(None).await else { return };
    let report = report("refuses");

    let (status, _) = post(&app, None, None, report.to_string()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = post(&app, Some("another"), None, report.to_string()).await;
    assert_eq!((status, &body["error"]), (StatusCode::BAD_REQUEST, &json!("project key mismatch")));
    let (status, _) = post(&app, Some("refuses"), None, "{not json".into()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut invalid = report.clone();
    invalid["kind"] = json!("spam");
    let (status, body) = send(&app, &invalid).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["details"][0].as_str().unwrap().contains("envelope/kind"), "{body}");

    let mut not_png = report.clone();
    not_png["attachments"][0]["data"] = json!("aGVsbG8gd29ybGQ=");
    let (status, body) = send(&app, &not_png).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("an attachment is not a PNG image"))
    );

    assert_eq!(stored(&app, &report).await, 0);
    assert_eq!(app.blobs.list(None).try_collect::<Vec<_>>().await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_browser_preflight_is_answered() {
    let Some(app) = app(None).await else { return };
    let request = Request::options("/v1/reports")
        .header("origin", "https://shop.example")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "content-type,x-hmm-key")
        .body(Body::empty())
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
    let allowed =
        response.headers()["access-control-allow-headers"].to_str().unwrap().to_lowercase();
    assert!(allowed.contains("x-hmm-key") && allowed.contains("content-type"), "{allowed}");
}

#[tokio::test]
async fn a_policy_limits_projects_origins_rate_and_storage() {
    let policy = r#"{"projects":{"gated":{"origins":["https://shop.example"]},"paced":{}},"rate_per_minute":1}"#;
    let Some(app) = app(Some(policy)).await else { return };

    let unknown = report("ungated");
    assert_eq!(
        send(&app, &unknown).await,
        (StatusCode::FORBIDDEN, json!({"error": "unknown project"}))
    );

    let gated = report("gated");
    let (status, body) =
        post(&app, Some("gated"), Some("https://evil.example"), gated.to_string()).await;
    assert_eq!((status, &body["error"]), (StatusCode::FORBIDDEN, &json!("origin not allowed")));
    let (status, _) =
        post(&app, Some("gated"), Some("https://shop.example"), gated.to_string()).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let mut paced = report("paced");
    assert_eq!(send(&app, &paced).await.0, StatusCode::ACCEPTED);
    paced["id"] = json!("paced-second");
    assert_eq!(send(&app, &paced).await.0, StatusCode::TOO_MANY_REQUESTS);

    let Some(full) = self::app(Some(r#"{"storage_budget_bytes":0}"#)).await else { return };
    let (status, body) = send(&full, &report("budgeted")).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::INSUFFICIENT_STORAGE, &json!("storage budget reached"))
    );
}

async fn stored_bytes(app: &App, project: &str) -> u64 {
    let bytes: i64 = sqlx::query_scalar(
        "SELECT (SELECT COALESCE(SUM(bytes), 0)::bigint FROM attachments WHERE project = $1) \
         + (SELECT COALESCE(SUM(pg_column_size(envelope)), 0)::bigint FROM reports WHERE project = $1)",
    )
    .bind(project)
    .fetch_one(&app.db)
    .await
    .unwrap();
    u64::try_from(bytes).unwrap()
}

#[tokio::test]
async fn each_project_has_a_storage_budget() {
    let full = (StatusCode::INSUFFICIENT_STORAGE, json!({"error": "storage budget reached"}));
    let Some(tight) = app(Some(r#"{"project_budget_bytes":1}"#)).await else { return };
    assert_eq!(send(&tight, &report("quota-tight")).await, full);
    assert_eq!(stored(&tight, &report("quota-tight")).await, 0);
    assert_eq!(tight.blobs.list(None).try_collect::<Vec<_>>().await.unwrap().len(), 0);

    let roomy = r#"{"projects":{"quota-roomy":{"storage_budget_bytes":100000000},"quota-cramped":{"storage_budget_bytes":1}}}"#;
    let Some(app) = app(Some(roomy)).await else { return };
    assert_eq!(send(&app, &report("quota-cramped")).await, full);
    let first = report("quota-roomy");
    assert_eq!(send(&app, &first).await.0, StatusCode::ACCEPTED);

    let used = stored_bytes(&app, "quota-roomy").await;
    assert!(used > 0);
    let nearly =
        format!(r#"{{"projects":{{"quota-roomy":{{"storage_budget_bytes":{}}}}}}}"#, used + 10);
    let Some(nearly) = self::app(Some(&nearly)).await else { return };
    let mut second = report("quota-roomy");
    second["id"] = json!("quota-roomy-second");
    assert_eq!(send(&nearly, &second).await, full);
    second["attachments"] = json!([]);
    second["items"] = json!([second["items"][0].clone()]);
    second["items"][0].as_object_mut().unwrap().remove("attachment");
    assert_eq!(send(&nearly, &second).await, full, "the envelope counts too");
}

#[tokio::test]
async fn a_report_with_a_script_url_is_refused() {
    let Some(app) = app(None).await else { return };
    let mut report = report("scripted");
    report["page"]["url"] = json!("javascript:fetch('/v1/admin/keys')");
    let (status, body) = send(&app, &report).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["details"][0].as_str().unwrap().contains("envelope/page/url"), "{body}");
    assert_eq!(stored(&app, &report).await, 0);

    let mut native = self::report("native-shell");
    native["page"]["url"] = json!("capacitor://localhost/settings");
    assert_eq!(send(&app, &native).await.0, StatusCode::ACCEPTED);
    let page_url: String = sqlx::query_scalar("SELECT page_url FROM reports WHERE project = $1")
        .bind("native-shell")
        .fetch_one(&app.db)
        .await
        .unwrap();
    assert_eq!(page_url, "capacitor://localhost/settings");
}

#[tokio::test]
async fn a_failed_upload_stores_nothing_and_a_retry_succeeds() {
    let dir = std::env::temp_dir().join(format!("hmm-server-blobs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("unwritable"), "a file where the project directory goes").unwrap();
    let store = Arc::new(LocalFileSystem::new_with_prefix(&dir).unwrap());
    let Some(app) = app_on(None, store).await else {
        std::fs::remove_dir_all(&dir).unwrap();
        return;
    };
    let report = report("unwritable");
    let id = report["id"].as_str().unwrap().to_owned();
    assert_eq!(send(&app, &report).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(stored(&app, &report).await, 0);
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM attachments WHERE project = 'unwritable' AND report_id = $1) \
         + (SELECT count(*) FROM report_events WHERE project = 'unwritable' AND report_id = $1)",
    )
    .bind(&id)
    .fetch_one(&app.db)
    .await
    .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(stored_bytes(&app, "unwritable").await, 0, "the budget sees nothing either");

    std::fs::remove_file(dir.join("unwritable")).unwrap();
    assert_eq!(send(&app, &report).await.0, StatusCode::ACCEPTED);
    assert_eq!(app.blobs.list(None).try_collect::<Vec<_>>().await.unwrap().len(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn reports_postgres_would_refuse_are_rejected_before_any_upload() {
    let Some(app) = app(None).await else { return };
    for change in [
        |r: &mut Value| r["createdAt"] = json!("2026-02-30T00:00:00Z"),
        |r: &mut Value| r["comment"] = json!("nul \u{0} inside"),
    ] {
        let mut report = report("unstorable");
        change(&mut report);
        assert_eq!(send(&app, &report).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(stored(&app, &report).await, 0);
    }
    assert_eq!(app.blobs.list(None).try_collect::<Vec<_>>().await.unwrap().len(), 0);
}

fn slow_store(per_put: Duration) -> Arc<dyn ObjectStore> {
    let config = ThrottleConfig { wait_put_per_call: per_put, ..ThrottleConfig::default() };
    Arc::new(ThrottledStore::new(InMemory::new(), config))
}

async fn objects(app: &App) -> usize {
    app.blobs.list(None).try_collect::<Vec<_>>().await.unwrap().len()
}

#[tokio::test]
async fn a_sender_that_disconnects_mid_upload_leaves_a_whole_report() {
    let Some(app) = app_on(None, slow_store(Duration::from_millis(1000))).await else { return };
    let report = report("disconnects");

    let gone = tokio::time::timeout(Duration::from_millis(700), send(&app, &report));
    assert!(gone.await.is_err(), "the sender left before the upload ended");
    assert_eq!(stored(&app, &report).await, 0, "and before the report was stored");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while stored(&app, &report).await == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(stored(&app, &report).await, 1);
    assert_eq!(objects(&app).await, 2);
}

#[tokio::test]
async fn an_upload_that_times_out_leaves_no_object_behind() {
    let Some(app) = app_on(None, slow_store(Duration::from_millis(1800))).await else { return };
    let report = report("times-out");
    assert_eq!(send(&app, &report).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(stored(&app, &report).await, 0);
    assert_eq!(objects(&app).await, 0, "the first image had been written");
}

#[tokio::test]
async fn slow_uploads_leave_the_database_to_others() {
    let Some(app) = app_on(None, slow_store(Duration::from_millis(400))).await else { return };
    let reports: Vec<Value> = (0..4).map(|n| report(&format!("slow-{n}"))).collect();
    let all = futures_util::future::join_all(reports.iter().map(|r| send(&app, r)));
    let other = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let query = sqlx::query("SELECT 1").execute(&app.db);
        tokio::time::timeout(Duration::from_millis(200), query).await
    };
    let (sent, other) = tokio::join!(all, other);
    assert!(other.is_ok(), "a query waited for an upload");
    assert!(sent.iter().all(|(status, _)| *status == StatusCode::ACCEPTED));
}

#[tokio::test]
async fn the_same_report_sent_twice_at_once_keeps_one_set_of_images() {
    let Some(app) = app_on(None, slow_store(Duration::from_millis(100))).await else { return };
    let report = report("races");
    let ((first, _), (second, _)) = tokio::join!(send(&app, &report), send(&app, &report));
    assert!(first.is_success() && second.is_success());
    assert_eq!(stored(&app, &report).await, 1);
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT object_key FROM attachments WHERE project = $1 AND report_id = $2",
    )
    .bind("races")
    .bind(report["id"].as_str())
    .fetch_all(&app.db)
    .await
    .unwrap();
    assert_eq!(objects(&app).await, keys.len());
    for key in keys {
        app.blobs.head(&Path::from(key)).await.unwrap();
    }
}

async fn counted(app: &App, project: &str) -> i64 {
    sqlx::query_scalar("SELECT COALESCE((SELECT bytes FROM storage_usage WHERE project = $1), 0)")
        .bind(project)
        .fetch_one(&app.db)
        .await
        .unwrap()
}

fn numbered(project: &str, n: usize) -> Value {
    let mut report = report(project);
    report["id"] = json!(format!("{project}-{}-{n}", std::process::id()));
    report
}

#[tokio::test]
async fn reports_sent_at_once_cannot_pass_the_budget_together() {
    let Some(probe) = app(None).await else { return };
    let project = &format!("together-{}", std::process::id());
    assert_eq!(send(&probe, &numbered(project, 0)).await.0, StatusCode::ACCEPTED);
    let one = counted(&probe, project).await;

    let policy =
        json!({ "projects": { project.as_str(): { "storage_budget_bytes": 2 * one + one / 2 } } });
    let Some(app) = app_on(Some(&policy.to_string()), slow_store(Duration::from_millis(100))).await
    else {
        return;
    };
    let reports: Vec<Value> = (1..6).map(|n| numbered(project, n)).collect();
    let sent = futures_util::future::join_all(reports.iter().map(|r| send(&app, r))).await;
    let count = |wanted| sent.iter().filter(|(status, _)| *status == wanted).count();
    assert_eq!(
        (count(StatusCode::ACCEPTED), count(StatusCode::INSUFFICIENT_STORAGE)),
        (1, 4),
        "{sent:?}"
    );
    assert_eq!(objects(&app).await, 2, "the refused ones left no image");
    let kept = counted(&app, project).await;
    assert!(kept > one && kept <= 2 * one + one / 2, "{kept}");
}

#[tokio::test]
async fn an_address_has_a_daily_allowance_per_project() {
    let Some(probe) = app(None).await else { return };
    let probed = &format!("allowance-probe-{}", std::process::id());
    assert_eq!(send(&probe, &report(probed)).await.0, StatusCode::ACCEPTED);
    let one = counted(&probe, probed).await;
    let policy = json!({ "daily_bytes_per_address": one + one / 2 }).to_string();
    let Some(app) = app(Some(&policy)).await else { return };
    let from = |address: &'static str, report: Value| {
        let app = &app;
        async move {
            let request = Request::post("/v1/reports")
                .header("content-type", "application/json")
                .header("origin", "https://shop.example")
                .header("x-hmm-key", report["project"].as_str().unwrap())
                .header("x-forwarded-for", format!("198.51.100.1, {address}"))
                .body(Body::from(report.to_string()))
                .unwrap();
            app.router.clone().oneshot(request).await.unwrap()
        }
    };
    let first = numbered("allowance", 1);
    assert_eq!(from("203.0.113.4", first.clone()).await.status(), StatusCode::ACCEPTED);
    assert_eq!(from("203.0.113.4", first).await.status(), StatusCode::OK, "a retry costs nothing");
    let refused = from("203.0.113.4", numbered("allowance", 2)).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = refused.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((86_000..=86_400).contains(&wait), "{wait}");
    assert_eq!(refused.headers()["access-control-expose-headers"], "retry-after");
    let other = from("203.0.113.5", numbered("allowance", 2)).await;
    assert_eq!(other.status(), StatusCode::ACCEPTED);
    let elsewhere = from("203.0.113.4", numbered("allowance-other", 1)).await;
    assert_eq!(elsewhere.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_report_that_is_not_kept_does_not_use_the_allowance() {
    let dir = std::env::temp_dir().join(format!("hmm-server-allowance-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("allowance-failed"), "in the way").unwrap();
    let store = Arc::new(LocalFileSystem::new_with_prefix(&dir).unwrap());
    let policy = r#"{"daily_bytes_per_address":4000}"#;
    let Some(app) = app_on(Some(policy), store).await else {
        std::fs::remove_dir_all(&dir).unwrap();
        return;
    };
    let report = report("allowance-failed");
    for _ in 0..5 {
        assert_eq!(send(&app, &report).await.0, StatusCode::SERVICE_UNAVAILABLE);
    }
    std::fs::remove_file(dir.join("allowance-failed")).unwrap();
    assert_eq!(send(&app, &report).await.0, StatusCode::ACCEPTED);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn passing_half_a_budget_queues_one_warning() {
    let Some(probe) = app(None).await else { return };
    let project = &format!("half-full-{}", std::process::id());
    let other = &format!("{project}-other");
    assert_eq!(send(&probe, &numbered(project, 0)).await.0, StatusCode::ACCEPTED);
    let one = counted(&probe, project).await;
    for (name, of) in [("mine", project), ("theirs", other)] {
        sqlx::query(
            "INSERT INTO webhooks (name, project, url, events, secret) \
             VALUES ($1, $2, 'https://192.0.2.1/', '{storage.warning}', 's')",
        )
        .bind(name)
        .bind(of)
        .execute(&probe.db)
        .await
        .unwrap();
    }
    let policy = json!({ "projects": { project.as_str(): { "storage_budget_bytes": 5 * one } } });
    let Some(app) = app(Some(&policy.to_string())).await else { return };
    let mut queued = Vec::new();
    for n in 1..4 {
        assert_eq!(send(&app, &numbered(project, n)).await.0, StatusCode::ACCEPTED);
        let payloads: Vec<sqlx::types::Json<Value>> = sqlx::query_scalar(
            "SELECT payload FROM webhook_deliveries WHERE project = ANY($1) \
             AND event = 'storage.warning'",
        )
        .bind(vec![project.clone(), other.clone()])
        .fetch_all(&app.db)
        .await
        .unwrap();
        queued.push(payloads);
    }
    assert_eq!(queued.iter().map(Vec::len).collect::<Vec<_>>(), [0, 1, 1]);
    let payload = &queued[1][0];
    assert_eq!(payload["project"], json!(project));
    assert_eq!(payload["storage"]["scope"], "project");
    assert_eq!(payload["storage"]["budget_bytes"], json!(5 * one));
    assert!(payload["storage"]["used_bytes"].as_i64().unwrap() * 2 >= 5 * one);
}

async fn put(app: &App, key: &str) {
    app.blobs.put(&Path::from(key), b"png".to_vec().into()).await.unwrap();
}

async fn has(app: &App, key: &str) -> bool {
    app.blobs.head(&Path::from(key)).await.is_ok()
}

#[tokio::test]
async fn the_sweep_deletes_only_old_images_that_no_report_names() {
    let Some(app) = app(None).await else { return };
    let report = report("swept");
    assert_eq!(send(&app, &report).await.0, StatusCode::ACCEPTED);
    let orphan = format!("swept/gone-{}/a1-Ab12Cd34.png", std::process::id());
    put(&app, &orphan).await;
    put(&app, "swept/notes.txt").await;
    put(&app, "backup/2026/dump.sql").await;
    let nothing = Swept::default();

    let fresh = sweep(&app.state, Sweep::Delete, sweep::MIN_AGE).await.unwrap();
    assert_eq!(fresh, nothing, "younger than a day");
    let found = Swept { orphans: 1, bytes: 3, deleted: 0 };
    assert_eq!(sweep(&app.state, Sweep::Report, Duration::ZERO).await.unwrap(), found);
    assert!(has(&app, &orphan).await, "report only");
    let done = Swept { deleted: 1, ..found };
    assert_eq!(sweep(&app.state, Sweep::Delete, Duration::ZERO).await.unwrap(), done);
    assert!(!has(&app, &orphan).await);
    assert!(has(&app, "swept/notes.txt").await && has(&app, "backup/2026/dump.sql").await);
    assert_eq!(objects(&app).await, 4);
    assert_eq!(sweep(&app.state, Sweep::Delete, Duration::ZERO).await.unwrap(), nothing);
}

async fn name_object(
    tx: &mut sqlx::PgConnection,
    project: &str,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO reports (project, id, kind, comment, client_name, client_version, \
         created_at, envelope) VALUES ($1, $2, 'feedback', '', 'c', '1', now(), '{}')",
    )
    .bind(project)
    .bind(key)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO attachments (project, report_id, id, mime, width, height, bytes, object_key) \
         VALUES ($1, $2, 'a1', 'image/png', 1, 1, 3, $2)",
    )
    .bind(project)
    .bind(key)
    .execute(tx)
    .await?;
    Ok(())
}

#[tokio::test]
async fn the_sweep_waits_for_a_report_being_committed() {
    let Some(app) = app(None).await else { return };
    assert_eq!(send(&app, &report("late")).await.0, StatusCode::ACCEPTED);
    let key = format!("late/r-{}/a1-Ab12Cd34.png", std::process::id());
    put(&app, &key).await;
    let mut tx = app.db.begin().await.unwrap();
    name_object(&mut tx, "late", &key).await.unwrap();
    let state = app.state.clone();
    let sweeping =
        tokio::spawn(async move { sweep(&state, Sweep::Delete, Duration::ZERO).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    tx.commit().await.unwrap();
    assert_eq!(sweeping.await.unwrap(), Swept::default());
    assert!(has(&app, &key).await);
}

#[tokio::test]
async fn a_report_cannot_name_an_image_that_was_swept() {
    let Some(app) = app(None).await else { return };
    assert_eq!(send(&app, &report("too-late")).await.0, StatusCode::ACCEPTED);
    let key = format!("too-late/r-{}/a1-Ab12Cd34.png", std::process::id());
    put(&app, &key).await;
    assert_eq!(sweep(&app.state, Sweep::Delete, Duration::ZERO).await.unwrap().deleted, 1);
    let mut tx = app.db.begin().await.unwrap();
    let refused = name_object(&mut tx, "too-late", &key).await.unwrap_err();
    assert!(refused.to_string().contains("was swept"), "{refused}");
}

#[tokio::test]
async fn reports_uploading_during_sweeps_never_lose_an_image() {
    let Some(app) = app_on(None, slow_store(Duration::from_millis(40))).await else { return };
    assert_eq!(send(&app, &numbered("sweeping", 0)).await.0, StatusCode::ACCEPTED);
    let state = app.state.clone();
    let sweeps = tokio::spawn(async move {
        loop {
            sweep(&state, Sweep::Delete, Duration::ZERO).await.unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    let reports: Vec<Value> = (1..30).map(|n| numbered("sweeping", n)).collect();
    for some in reports.chunks(5) {
        futures_util::future::join_all(some.iter().map(|r| send(&app, r))).await;
    }
    sweeps.abort();
    let _ = sweeps.await;
    let named: Vec<String> =
        sqlx::query_scalar("SELECT object_key FROM attachments WHERE project = 'sweeping'")
            .fetch_all(&app.db)
            .await
            .unwrap();
    assert_ne!(named.len(), 0);
    for key in named {
        assert!(has(&app, &key).await, "{key} is named by a report and gone");
    }
}
