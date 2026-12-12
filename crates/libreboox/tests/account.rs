#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::store::Store;
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const DAY: i64 = 24 * 3600;

struct Harness {
    app: axum::Router,
    store: Store,
    now: Arc<AtomicI64>,
    account: String,
    login: String,
    companion: String,
}

async fn harness(dir: &std::path::Path) -> Harness {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg = libreboox::config::load(&path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let now = Arc::new(AtomicI64::new(1_800_000_000));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let store = st.store.clone();
    let app = build(st).await.unwrap();
    let mut h = Harness { app, store, now, account: String::new(), login: String::new(), companion: String::new() };
    let code = h.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": code, "installationId": INSTALL, "nativeDeviceId": "s", "model": "Go 10.3"});
    let r = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/companion/enroll")
        .header(header::HOST, HOST)
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = h.app.clone().oneshot(r).await.unwrap();
    let p: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    h.account = p["account"]["account"].as_str().unwrap().to_owned();
    h.login = p["account"]["code"].as_str().unwrap().to_owned();
    h.companion = p["companionToken"].as_str().unwrap().to_owned();
    h
}

struct Call<'a> {
    method: Method,
    uri: &'a str,
    auth: Option<String>,
    device: Option<&'a str>,
    body: Option<(&'a str, String)>,
}

fn get<'a>(uri: &'a str) -> Call<'a> {
    Call { method: Method::GET, uri, auth: None, device: Some("AA:BB"), body: None }
}

impl<'a> Call<'a> {
    fn bearer(mut self, t: &str) -> Self {
        self.auth = Some(format!("Bearer {t}"));
        self
    }
    fn raw_auth(mut self, t: &str) -> Self {
        self.auth = Some(t.to_owned());
        self
    }
    fn post(mut self) -> Self {
        self.method = Method::POST;
        self
    }
    fn device(mut self, d: Option<&'a str>) -> Self {
        self.device = d;
        self
    }
    fn form(mut self, f: String) -> Self {
        self.body = Some(("application/x-www-form-urlencoded", f));
        self
    }
    fn json(mut self, v: &Value) -> Self {
        self.body = Some(("application/json", v.to_string()));
        self
    }
}

async fn send(h: &Harness, c: Call<'_>) -> (StatusCode, Value) {
    let mut r = Request::builder().method(c.method).uri(c.uri).header(header::HOST, HOST);
    if let Some(a) = c.auth {
        r = r.header(header::AUTHORIZATION, a);
    }
    if let Some(d) = c.device {
        r = r.header("DeviceUniqueId", d);
    }
    let body = match c.body {
        Some((ct, b)) => {
            r = r.header(header::CONTENT_TYPE, ct);
            Body::from(b)
        }
        None => Body::empty(),
    };
    let res = h.app.clone().oneshot(r.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn signin_form(h: &Harness, code: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", &h.account)
        .append_pair("code", code)
        .finish()
}

async fn signin(h: &Harness, device: Option<&str>) -> (StatusCode, Value) {
    send(h, get("/api/1/users/signin").post().device(device).form(signin_form(h, &h.login))).await
}

async fn token_of(h: &Harness) -> String {
    let (s, b) = signin(h, Some("AA:BB")).await;
    assert_eq!(s, StatusCode::OK);
    b["data"]["token"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn signin_issues_bearer_and_binds_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let (s, b) = signin(&h, Some("  aa:BB ")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((b["code"].clone(), b["result_code"].clone()), (json!(0), json!(0)));
    let token = b["data"]["token"].as_str().unwrap();
    assert_eq!(token.len(), 43);
    let exp = 1_800_000_000 + 180 * DAY;
    assert_eq!(b["data"]["tokenExpiredAt"], exp);
    assert_eq!(b["tokenExpiredAt"], exp);
    // The fingerprint is bound (hashed, lowercased, trimmed); the bearer works.
    let fp: Option<String> =
        sqlx::query_scalar("SELECT fingerprint FROM device").fetch_one(h.store.pool()).await.unwrap();
    // Keyed by the installation's own secret, so a stolen database does not give the MAC away.
    let fp = fp.unwrap();
    assert_eq!(fp, h.store.device_hash("aa:bb"));
    assert_ne!(fp, libreboox::store::token_hash("aa:bb"));
    assert_eq!(send(&h, get("/api/1/users/me").bearer(token)).await.0, StatusCode::OK);
    // The same fingerprint may sign in again; the Mac header is the fallback.
    let (s, _) = send(&h, get("/api/1/users/signin").post().device(None).form(signin_form(&h, &h.login))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let r = Request::builder()
        .method(Method::POST)
        .uri("/api/1/users/signin")
        .header(header::HOST, HOST)
        .header("Mac", "AA:bb")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(signin_form(&h, &h.login)))
        .unwrap();
    assert_eq!(h.app.clone().oneshot(r).await.unwrap().status(), StatusCode::OK);
    // A wrong code fails.
    let (s, b) = send(&h, get("/api/1/users/signin").post().form(signin_form(&h, "nope"))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(b, json!({"code": -1, "result_code": -1, "error": "Unauthorized"}));
}

#[tokio::test]
async fn signin_from_other_fingerprint_fails() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let first = token_of(&h).await;
    assert_eq!(signin(&h, Some("CC:DD")).await.0, StatusCode::UNAUTHORIZED);
    // The first bearer is untouched.
    assert_eq!(send(&h, get("/api/1/users/me").bearer(&first)).await.0, StatusCode::OK);
    // Missing fingerprint fails signin and the registration check, nothing else.
    assert_eq!(signin(&h, None).await.0, StatusCode::UNAUTHORIZED);
    let reg = |d| {
        let f = url::form_urlencoded::Serializer::new(String::new()).append_pair("account", &h.account).finish();
        send(&h, get("/api/1/users/checkRegistrationStatus").post().device(d).form(f))
    };
    assert_eq!(reg(None).await.0, StatusCode::UNAUTHORIZED);
    let (s, b) = reg(Some("zz")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["data"], json!({"isRegistered": true}));
    assert_eq!(send(&h, get("/api/1/users/me").bearer(&first).device(None)).await.0, StatusCode::OK);
    // Unknown account.
    let f = "account=nobody%40libreboox.invalid".to_owned();
    assert_eq!(send(&h, get("/api/1/users/checkRegistrationStatus").post().form(f)).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn signin_form_is_capped_at_64_kib() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let big = format!("account=x&code={}", "a".repeat(70_000));
    assert_eq!(send(&h, get("/api/1/users/signin").post().form(big)).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn bare_43_char_authorization_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    assert_eq!(send(&h, get("/api/1/users/me").raw_auth(&t)).await.0, StatusCode::OK);
    assert_eq!(send(&h, get("/api/1/users/me").raw_auth(&format!("{t}x"))).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&h, get("/api/1/users/me").raw_auth(&t[..42])).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&h, get("/api/1/users/me").raw_auth(&format!("Bearer {t}x"))).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&h, get("/api/1/users/me")).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn expired_bearer_fails_except_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    h.now.fetch_add(181 * DAY, Ordering::SeqCst);
    let (s, b) = send(&h, get("/api/1/users/me").bearer(&t)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(b["code"], -1);
    let (s, b) = send(&h, get("/api/1/token/refresh").bearer(&t)).await;
    assert_eq!(s, StatusCode::OK);
    let exp = 1_800_000_000 + 181 * DAY + 180 * DAY;
    assert_eq!(b["data"], json!({"token": t, "tokenExpiredAt": exp}));
    assert_eq!(send(&h, get("/api/1/users/me").bearer(&t)).await.0, StatusCode::OK);
    // A revoked device cannot refresh.
    let id: String = sqlx::query_scalar("SELECT id FROM device").fetch_one(h.store.pool()).await.unwrap();
    h.store.revoke_device(&id, libreboox::devices::Revoker::Companion).await.unwrap();
    assert_eq!(send(&h, get("/api/1/token/refresh").bearer(&t)).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn users_me_shape() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let (s, b) = send(&h, get("/api/v2/users/me").bearer(&t)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        b["data"],
        json!({"id": 2_000_000_001_i64, "uid": h.store.uid(), "name": "libreboox", "nickname": "libreboox",
               "email": h.account, "parent": "", "storage_limit": 1_099_511_627_776_i64, "storage_used": 0})
    );
    assert_eq!(b["tokenExpiredAt"], 1_800_000_000 + 180 * DAY);
    // Fixed answers.
    let (_, b) = send(&h, get("/api/1/statistics/user/left").bearer(&t)).await;
    assert_eq!(
        b["data"],
        json!({"storage_left": 1_099_511_627_776_i64, "storage_limit": 1_099_511_627_776_i64, "storage_used": 0, "storage_red": 1_048_576})
    );
    for p in ["/api/1/users/device", "/api/1/devices/logout"] {
        let (s, b) = send(&h, get(p).post().bearer(&t)).await;
        assert_eq!((s, b["data"].clone()), (StatusCode::OK, json!({})), "{p}");
    }
}

#[tokio::test]
async fn core_feature_shape_matches_alexandria_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let want: Value = serde_json::from_str(include_str!("fixtures/core_feature.json")).unwrap();
    // Anonymous, no envelope.
    let (s, b) = send(&h, get("/api/v2/service/core/feature").device(None)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, want);
}

async fn put_blob(h: &Harness, key: &str) {
    sqlx::query("INSERT INTO blob (key, size, md5, content_type, modified, file) VALUES (?, 10, 'x', 'a', 1, 'f')")
        .bind(key)
        .execute(h.store.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn notes_version_requires_stored_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let uid = h.store.uid().to_owned();
    let key = format!("{uid}/note/pb/tree-1");
    let post = |k: &str| {
        let v = json!({"ossKey": k, "device": "d", "md5": "m", "createAt": 1, "docCount": 2, "folderCount": 3});
        send(&h, get("/api/1/notes/version").post().bearer(&t).json(&v))
    };
    let (s, b) = post(&key).await;
    assert_eq!((s, b["error"].clone()), (StatusCode::NOT_FOUND, json!("Not Found")));
    put_blob(&h, &key).await;
    let (s, b) = post(&key).await;
    assert_eq!((s, b["data"].clone()), (StatusCode::OK, json!({})));
    let dotted = format!("{uid}/note/pb/../x");
    put_blob(&h, &dotted).await;
    assert_eq!(post(&dotted).await.0, StatusCode::BAD_REQUEST);
    put_blob(&h, &format!("{uid}/note/other")).await;
    assert_eq!(post(&format!("{uid}/note/other")).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(post("x/note/pb/a").await.0, StatusCode::BAD_REQUEST);
    // Unknown fields and wrong-typed optional fields are ignored.
    let lenient = json!({"ossKey": key, "extra": {"a": 1}, "docCount": 1.5, "createAt": "x", "device": 7});
    let (s, b) = send(&h, get("/api/1/notes/version").post().bearer(&t).json(&lenient)).await;
    assert_eq!((s, b["data"].clone()), (StatusCode::OK, json!({})));
    let bad = send(&h, get("/api/1/notes/version").post().bearer(&t).json(&json!({"nope": 1}))).await;
    assert_eq!(bad.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn storage_status_sums_blobs_without_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let uid = h.store.uid().to_owned();
    let (s, b) = send(&h, get("/api/v2/statistics/v2/user/storage").bearer(&t)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        b,
        json!({"total": 1_099_511_627_776_i64, "data": {"left": {"name": "Available", "data": 1_099_511_627_776_i64}}})
    );
    put_blob(&h, &format!("{uid}/note/a")).await;
    put_blob(&h, &format!("{uid}/note/b")).await;
    put_blob(&h, &format!("{uid}/reader/c")).await;
    put_blob(&h, "other/note/d").await;
    let (_, b) = send(&h, get("/api/v2/statistics/v2/user/storage").bearer(&t)).await;
    assert_eq!(b["data"]["note"], json!({"name": "Notebook resources", "data": 20}));
    assert_eq!(b["data"]["reader"], json!({"name": "Reading resources", "data": 10}));
    assert_eq!(b["data"]["left"]["data"], 1_099_511_627_776_i64 - 30);
    assert!(b.get("code").is_none());
}

#[tokio::test]
async fn other_account_paths_are_501_and_recorded_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let (s, _) = send(&h, get("/api/1/something/else").bearer(&t)).await;
    assert_eq!(s, StatusCode::NOT_IMPLEMENTED);
    let (s, _) = send(&h, get("/api/1/users/me").post().bearer(&t)).await;
    assert_eq!(s, StatusCode::NOT_IMPLEMENTED);
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT method, template, category FROM unknown_request ORDER BY method")
            .fetch_all(h.store.pool())
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![
            ("GET".to_owned(), "/api/1/something/else".to_owned(), "unknown".to_owned()),
            ("POST".to_owned(), "/api/1/users/me".to_owned(), "unknown".to_owned()),
        ]
    );
}

#[tokio::test]
async fn me_has_uid_and_empty_parent() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let (_, si) = signin(&h, Some("AA:BB")).await;
    let t = si["data"]["token"].as_str().unwrap().to_owned();
    let (s, b) = send(&h, get("/api/1/users/me").bearer(&t)).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!b["data"]["uid"].as_str().unwrap().trim().is_empty());
    assert_eq!(b["data"]["parent"], json!(""));
    let now = h.now.load(Ordering::SeqCst);
    assert!(b["tokenExpiredAt"].as_i64().unwrap() > now);
    assert!(si["data"]["tokenExpiredAt"].as_i64().unwrap() > now);
}

#[tokio::test]
async fn refresh_accepts_expired_token_of_live_device() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    h.now.fetch_add(400 * DAY, Ordering::SeqCst);
    assert_eq!(send(&h, get("/api/1/users/me").bearer(&t)).await.0, StatusCode::UNAUTHORIZED);
    let (s, b) = send(&h, get("/api/1/token/refresh").raw_auth(&t)).await;
    assert_eq!(s, StatusCode::OK);
    assert!(b["data"]["tokenExpiredAt"].as_i64().unwrap() > h.now.load(Ordering::SeqCst));
}

#[tokio::test]
async fn refresh_refuses_revoked_device() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    h.now.fetch_add(400 * DAY, Ordering::SeqCst);
    let id: String = sqlx::query_scalar("SELECT id FROM device").fetch_one(h.store.pool()).await.unwrap();
    h.store.revoke_device(&id, libreboox::devices::Revoker::Companion).await.unwrap();
    assert_eq!(send(&h, get("/api/1/token/refresh").bearer(&t)).await.0, StatusCode::UNAUTHORIZED);
}
