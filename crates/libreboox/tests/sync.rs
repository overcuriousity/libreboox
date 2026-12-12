//! `users/syncToken`, `users/updateSyncChannels` and revocation against a fake Sync Gateway.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::gateway::principal;
use libreboox::store::{Store, token_hash};
use serde_json::{Value, json};
use tower::ServiceExt;

use fake::FakeGateway;

const HOST: &str = "libreboox.test";
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";

struct Harness {
    app: axum::Router,
    store: Store,
    device: String,
    bearer: String,
    companion: String,
}

/// An enrolled, signed-in device; Sync Gateway's admin API at `admin`.
async fn harness(dir: &std::path::Path, admin: &str) -> Harness {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{admin}\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let store = st.store.clone();
    let app = build(st).await.unwrap();
    let mut h = Harness { app, store, device: String::new(), bearer: String::new(), companion: String::new() };
    let code = h.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": code, "installationId": INSTALL, "nativeDeviceId": "s", "model": "Go 10.3"});
    let (s, p) = send(&h, Method::POST, "/api/v1/companion/enroll", None, Some(body.to_string()), None).await;
    assert_eq!(s, StatusCode::OK);
    h.device = p["deviceId"].as_str().unwrap().to_owned();
    h.companion = p["companionToken"].as_str().unwrap().to_owned();
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", p["account"]["account"].as_str().unwrap())
        .append_pair("code", p["account"]["code"].as_str().unwrap())
        .finish();
    let (s, b) =
        send(&h, Method::POST, "/api/1/users/signin", None, Some(form), Some("application/x-www-form-urlencoded"))
            .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    h.bearer = b["data"]["token"].as_str().unwrap().to_owned();
    h
}

async fn send(
    h: &Harness,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<String>,
    content_type: Option<&str>,
) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(uri).header(header::HOST, HOST).header("DeviceUniqueId", "AA:BB");
    if let Some(b) = bearer {
        r = r.header(header::AUTHORIZATION, format!("Bearer {b}"));
    }
    r = r.header(header::CONTENT_TYPE, content_type.unwrap_or("application/json"));
    let body = body.map_or_else(Body::empty, Body::from);
    let res = h.app.clone().oneshot(r.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn sync_token(h: &Harness) -> (StatusCode, Value) {
    send(h, Method::GET, "/api/1/users/syncToken", Some(&h.bearer), None, None).await
}

async fn update_channels(h: &Harness, body: &Value) -> (StatusCode, Value) {
    send(h, Method::POST, "/api/1/users/updateSyncChannels", Some(&h.bearer), Some(body.to_string()), None).await
}

async fn stored_channels(h: &Harness) -> Value {
    let raw: String = sqlx::query_scalar("SELECT channels FROM device WHERE id = ?")
        .bind(&h.device)
        .fetch_one(h.store.pool())
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn closed_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    format!("http://{addr}")
}

#[tokio::test]
async fn sync_token_creates_backend_session_and_returns_front_id() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url).await;
    let p = principal(&h.device);

    let (s, b) = sync_token(&h).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["code"], 0);
    let data = &b["data"];
    assert_eq!(data["cookie_name"], "SyncGatewaySession");
    let front = data["session_id"].as_str().unwrap();
    assert!(front.starts_with("QSG") && front.len() == 46, "{front}");
    assert_eq!(data.as_object().unwrap().len(), 2);

    let user = fake.user(&p).unwrap();
    assert_eq!(user["admin_channels"], json!([h.store.uid()]));
    let backend = fake.sessions_of(&p);
    assert_eq!(backend.len(), 1);
    assert_ne!(backend[0], front, "the backend session id reached the tablet");

    let row = sqlx::query_as::<_, (String, String, String, i64, i64)>(
        "SELECT device_id, kind, backend_session, backend_expires, expires_at FROM grants WHERE id = ?",
    )
    .bind(token_hash(front))
    .fetch_one(h.store.pool())
    .await
    .unwrap();
    assert_eq!(row.0, h.device);
    assert_eq!(row.1, "session");
    assert_eq!(row.2, backend[0]);
    let now =
        i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()).unwrap();
    assert!((row.3 - (now + 24 * 3600)).abs() < 60, "backend expiry {} now {now}", row.3);
    assert!((row.4 - (now + 180 * 24 * 3600)).abs() < 60, "grant expiry {} now {now}", row.4);
    let clear: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grants WHERE id = ? OR backend_session = ?")
        .bind(front)
        .bind(front)
        .fetch_one(h.store.pool())
        .await
        .unwrap();
    assert_eq!(clear, 0, "the front id is stored in clear");

    // A second call is a second session; the password is not rotated.
    let pw = user["password"].clone();
    let (s, b2) = sync_token(&h).await;
    assert_eq!(s, StatusCode::OK);
    assert_ne!(b2["data"]["session_id"], data["session_id"]);
    assert_eq!(fake.sessions_of(&p).len(), 2);
    assert_eq!(fake.user(&p).unwrap()["password"], pw);

    // Without a bearer: 401, nothing asked of the Gateway.
    let calls = fake.calls().len();
    let (s, _) = send(&h, Method::GET, "/api/1/users/syncToken", None, None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(fake.calls().len(), calls);
}

#[tokio::test]
async fn channels_outside_uid_namespace_are_dropped() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url).await;
    let uid = h.store.uid().to_owned();
    let p = principal(&h.device);
    let (a, b, c) = (format!("{uid}-b"), format!("{uid}-a"), format!("{uid}-c"));

    // A bare array means `set`.
    let (s, r) = update_channels(&h, &json!([a, "foreign-x", uid, b, "q_other-y"])).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["data"], json!({"channels": [b, a]}));
    assert_eq!(stored_channels(&h).await, json!([b, a]));
    assert_eq!(fake.user(&p).unwrap()["admin_channels"], json!([uid, b, a]));

    let (_, r) = update_channels(&h, &json!({"channels": [c, "foreign"], "action": "add"})).await;
    assert_eq!(r["data"]["channels"], json!([b, a, c]));
    let (_, r) = update_channels(&h, &json!({"channels": [a], "action": "remove"})).await;
    assert_eq!(r["data"]["channels"], json!([b, c]));
    let (_, r) = update_channels(&h, &json!({"channels": [a]})).await;
    assert_eq!(r["data"]["channels"], json!([a]));
    assert_eq!(stored_channels(&h).await, json!([a]));
    assert_eq!(fake.user(&p).unwrap()["admin_channels"], json!([uid, a]));

    // syncToken applies the stored channels.
    assert_eq!(sync_token(&h).await.0, StatusCode::OK);
    assert_eq!(fake.user(&p).unwrap()["admin_channels"], json!([uid, a]));

    // Limits and bad bodies: 400, nothing changes.
    let too_many = vec!["x"; 10_001];
    let too_long = format!("{uid}-{}", "x".repeat(256));
    for bad in [json!(too_many), json!([too_long]), json!({"channels": [a], "action": "replace"}), json!("x")] {
        let (s, r) = update_channels(&h, &bad).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{r}");
        assert_eq!(r["code"], -1);
    }
    let (s, _) =
        send(&h, Method::POST, "/api/1/users/updateSyncChannels", Some(&h.bearer), Some("[".into()), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(stored_channels(&h).await, json!([a]));
    let (s, _) = send(&h, Method::POST, "/api/1/users/updateSyncChannels", None, Some("[]".into()), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn channel_update_not_stored_when_gateway_fails() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url).await;
    let uid = h.store.uid().to_owned();
    let a = format!("{uid}-a");
    assert_eq!(update_channels(&h, &json!([a])).await.0, StatusCode::OK);

    fake.set_fail(true);
    let (s, r) = update_channels(&h, &json!([format!("{uid}-b")])).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r, json!({"code": -1, "result_code": -1, "error": "Service Unavailable"}));
    assert_eq!(stored_channels(&h).await, json!([a]));
    let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grants").fetch_one(h.store.pool()).await.unwrap();
    let (s, _) = sync_token(&h).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grants").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(after, grants, "a grant was stored without a backend session");

    fake.set_fail(false);
    assert_eq!(
        update_channels(&h, &json!({"channels": [format!("{uid}-b")], "action": "add"})).await.0,
        StatusCode::OK
    );
    assert_eq!(stored_channels(&h).await, json!([a, format!("{uid}-b")]));
}

#[tokio::test]
async fn gateway_down_gives_503_and_users_me_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port()).await;
    let (s, b) = sync_token(&h).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(b, json!({"code": -1, "result_code": -1, "error": "Service Unavailable"}));
    let (s, _) = update_channels(&h, &json!([])).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    let (s, b) = send(&h, Method::GET, "/api/1/users/me", Some(&h.bearer), None, None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["data"]["uid"], h.store.uid());
    let (s, _) = send(&h, Method::GET, "/api/1/token/refresh", Some(&h.bearer), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grants").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(grants, 0);
}

#[tokio::test]
async fn revoke_ends_the_devices_backend_sessions() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url).await;
    let p = principal(&h.device);
    assert_eq!(sync_token(&h).await.0, StatusCode::OK);
    assert_eq!(sync_token(&h).await.0, StatusCode::OK);
    assert_eq!(fake.sessions_of(&p).len(), 2);
    let (s, _) = send(&h, Method::POST, "/api/v1/companion/revoke", Some(&h.companion), None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(fake.sessions_of(&p).is_empty());
    assert!(fake.calls().contains(&format!("DELETE /neocloud/_user/{p}/_session")));
}

#[tokio::test]
async fn revoke_succeeds_while_the_gateway_fails() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url).await;
    assert_eq!(sync_token(&h).await.0, StatusCode::OK);
    fake.set_fail(true);
    let (s, _) = send(&h, Method::POST, "/api/v1/companion/revoke", Some(&h.companion), None, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(h.store.list_devices().await.unwrap()[0].revoked);
    let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grants").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(grants, 0);
}

#[tokio::test]
async fn sync_token_prunes_the_devices_expired_session_grants() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url).await;
    // Another device, with an expired grant of its own that must stay.
    let other = "0b9c7d6e-5f4a-4b3c-8d2e-1f0a9b8c7d6e";
    sqlx::query("INSERT INTO device (id, account, revoked) VALUES (?, 'other', 0)")
        .bind(other)
        .execute(h.store.pool())
        .await
        .unwrap();
    for (id, device, kind, expires) in [
        ("expired-mine", h.device.as_str(), "session", 1_i64),
        ("expired-oss", h.device.as_str(), "oss", 1),
        ("live-mine", h.device.as_str(), "session", i64::MAX / 2),
        ("expired-other", other, "session", 1),
    ] {
        sqlx::query("INSERT INTO grants (id, device_id, kind, secret, expires_at) VALUES (?, ?, ?, '', ?)")
            .bind(id)
            .bind(device)
            .bind(kind)
            .bind(expires)
            .execute(h.store.pool())
            .await
            .unwrap();
    }
    assert_eq!(sync_token(&h).await.0, StatusCode::OK);
    let left: Vec<String> = sqlx::query_scalar("SELECT id FROM grants WHERE length(id) < 20 ORDER BY id")
        .fetch_all(h.store.pool())
        .await
        .unwrap();
    assert_eq!(left, ["expired-oss", "expired-other", "live-mine"]);
}
