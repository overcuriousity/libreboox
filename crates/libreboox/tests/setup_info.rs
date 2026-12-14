#![allow(clippy::unwrap_used, clippy::expect_used)]

//! USB setup without Undo: no setup record any more. libreboox keeps per tablet only the companion
//! version setup installed, when setup last reported and when it last finished
//! (`libreboox::setup::info`).

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ID: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const T0: i64 = 1_800_000_000;

struct Env {
    _dir: tempfile::TempDir,
    app: axum::Router,
    code: String,
    store: libreboox::store::Store,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("libreboox.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
            dir.path().join("data")
        ),
    )
    .unwrap();
    let mut st = AppState::open(libreboox::config::load(&cfg_path).unwrap()).await.unwrap();
    st.store = st.store.clone().with_clock(Arc::new(|| T0));
    let store = st.store.clone();
    libreboox::web::ensure_owner(store.pool()).await.unwrap().unwrap();
    let owner: i64 = sqlx::query_scalar("SELECT id FROM oc_users").fetch_one(store.pool()).await.unwrap();
    let code = store.create_setup_session(owner).await.unwrap();
    let app = build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    Env { _dir: dir, app, code, store }
}

impl Env {
    async fn call(&self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, String) {
        let mut r = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, HOST)
            .header(header::AUTHORIZATION, format!("Setup {}", self.code));
        if body.is_some() {
            r = r.header(header::CONTENT_TYPE, "application/json");
        }
        let req = r.body(body.map_or_else(Body::empty, |v| Body::from(v.to_string()))).unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        let s = res.status();
        let b = res.into_body().collect().await.unwrap().to_bytes();
        (s, String::from_utf8_lossy(&b).into_owned())
    }
}

#[tokio::test]
async fn report_answers_no_content_and_notes_the_finish() {
    let e = env().await;
    let (s, body) = e
        .call(Method::POST, "/api/v1/setup/report", Some(json!({"installationId": ID, "step": "finish", "ok": true})))
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    assert!(body.is_empty());
    let info = e.store.setup_info(ID).await.unwrap().unwrap();
    assert_eq!(info.finished_at, Some(T0));
    assert_eq!(info.updated_at, T0);
}

#[tokio::test]
async fn a_failed_step_does_not_count_as_finished() {
    let e = env().await;
    let (s, _) = e
        .call(Method::POST, "/api/v1/setup/report", Some(json!({"installationId": ID, "step": "finish", "ok": false})))
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(e.store.setup_info(ID).await.unwrap().and_then(|i| i.finished_at), None);
}

#[tokio::test]
async fn report_refuses_before_values() {
    let e = env().await;
    let body =
        json!({"installationId": ID, "step": "disable-com.onyx.igetshop", "before": {"pkg:com.onyx.igetshop": "0"}});
    assert_eq!(e.call(Method::POST, "/api/v1/setup/report", Some(body)).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn undo_mode_is_unknown() {
    let e = env().await;
    assert_eq!(e.call(Method::GET, "/api/v1/setup/steps?mode=undo", None).await.0, StatusCode::BAD_REQUEST);
    let (s, body) = e.call(Method::GET, "/api/v1/setup/steps?mode=setup&format=json", None).await;
    // Without a bundled companion setup answers 409; either way nothing names the record.
    assert!(s == StatusCode::OK || s == StatusCode::CONFLICT, "{s}");
    assert!(!body.contains("record"), "{body}");
}

#[tokio::test]
async fn record_route_is_gone() {
    let e = env().await;
    assert_eq!(e.call(Method::GET, &format!("/api/v1/setup/record/{ID}"), None).await.0, StatusCode::NOT_FOUND);
}

/// A record stored by an earlier version keeps its companion version and times; its undo entries go.
#[tokio::test]
async fn migration_keeps_companion_version_and_finish() {
    let dir = tempfile::tempdir().unwrap();
    let pool = oc_kit::db::connect(dir.path(), "libreboox.sqlite").await.unwrap();
    oc_kit::db::migrate_kit(&pool).await.unwrap();
    let mut m = sqlx::migrate!("./migrations");
    m.set_ignore_missing(true);
    m.migrations =
        std::borrow::Cow::Owned(m.migrations.iter().filter(|x| x.version < 20261214000008).cloned().collect());
    m.run(&pool).await.unwrap();
    let record = json!({"version": 1, "installationId": ID, "companion": "0.2.0 (2)", "createdAt": T0, "updatedAt": T0 + 5,
        "entries": [{"key": "pkg:com.onyx.igetshop", "before": "0"}],
        "steps": [{"id": "provision", "ok": true, "at": T0 + 1}, {"id": "finish", "ok": true, "at": T0 + 4}]});
    sqlx::query("INSERT INTO setup_record (installation_id, record, updated_at) VALUES (?, ?, ?)")
        .bind(ID)
        .bind(record.to_string())
        .bind(T0 + 5)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let store = libreboox::store::Store::open(dir.path()).await.unwrap();
    let info = store.setup_info(ID).await.unwrap().unwrap();
    assert_eq!(info.companion.as_deref(), Some("0.2.0 (2)"));
    assert_eq!(info.updated_at, T0 + 5);
    assert_eq!(info.finished_at, Some(T0 + 4));
    let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name = 'setup_record'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(tables, 0);
}
