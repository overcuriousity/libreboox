#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::boox::cluster;
use libreboox::config::Config;
use libreboox::store::Store;
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const INSTALL_A: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const INSTALL_B: &str = "7a1c9d20-5e3b-4f8a-8b6c-0d9e8f7a6b5c";

struct Harness {
    app: axum::Router,
    store: Store,
    cfg: Config,
    now: Arc<AtomicI64>,
    settings: libreboox::settings::Settings,
}

async fn harness(dir: &std::path::Path) -> Harness {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg = libreboox::config::load(&path).unwrap();
    let mut st = AppState::open(cfg.clone()).await.unwrap();
    let now = Arc::new(AtomicI64::new(1_800_000_000));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let store = st.store.clone();
    let settings = st.settings.clone();
    Harness { app: build(st).await.unwrap(), store, cfg, now, settings }
}

async fn call(
    h: &Harness,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(uri).header(header::HOST, HOST);
    if let Some(b) = bearer {
        r = r.header(header::AUTHORIZATION, format!("Bearer {b}"));
    }
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    let res = h.app.clone().oneshot(r.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn enroll_body(code: &str, installation: &str, native: &str) -> Value {
    json!({"code": code, "installationId": installation, "nativeDeviceId": native, "model": "Go 10.3"})
}

async fn enroll(h: &Harness, code: &str, installation: &str, native: &str) -> (StatusCode, Value) {
    call(h, Method::POST, "/api/v1/companion/enroll", None, Some(enroll_body(code, installation, native))).await
}

fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

/// Every key path, with arrays and values ignored.
fn shape(v: &Value, prefix: &str, out: &mut Vec<String>) {
    if let Value::Object(o) = v {
        for (k, x) in o {
            let p = format!("{prefix}/{k}");
            out.push(p.clone());
            shape(x, &p, out);
        }
    }
}

#[tokio::test]
async fn enroll_with_valid_code_returns_profile_without_boox_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.store.issue_enrollment_code().await.unwrap();
    assert_eq!(code.len(), 8);
    assert!(code.chars().all(|c| "23456789ABCDEFGHJKMNPQRSTUVWXYZ".contains(c)));
    let (status, p) = enroll(&h, &code, INSTALL_A, "serial-1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(p["version"], 1);
    assert_eq!(p["nativeUid"], h.store.uid());
    assert!(p["account"]["account"].as_str().unwrap().starts_with("device-"));
    assert!(p["account"]["account"].as_str().unwrap().ends_with("@libreboox.invalid"));
    assert_eq!(p["cluster"]["name"], "libreboox");
    assert_eq!(p["cluster"]["clusterId"], p["cluster"]["lang"]);
    let mut all = Vec::new();
    strings(&p["cluster"], &mut all);
    for s in all.iter().filter(|s| s.contains("://")) {
        assert!(s.starts_with("https://libreboox.test") || s.starts_with("wss://libreboox.test"), "{s}");
    }
    assert!(all.iter().all(|s| !s.to_lowercase().replace("libreboox", "").contains("boox")), "{all:?}");
    assert_eq!(p["cluster"]["ossConfig"]["ossNoteBucket"], h.store.bucket());
    assert_eq!(p["cluster"]["clusterHost"]["onyxCouchbaseWSSHost"], "wss://libreboox.test/replicate");
    // The tablet keeps its own time server and connectivity check.
    assert!(p.get("settings").is_none(), "{p}");
}

#[tokio::test]
async fn enroll_code_is_single_use_and_expires() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.store.issue_enrollment_code().await.unwrap();
    assert_eq!(enroll(&h, &code, INSTALL_A, "s").await.0, StatusCode::OK);
    assert_eq!(enroll(&h, &code, INSTALL_B, "s2").await.0, StatusCode::UNAUTHORIZED);
    let old = h.store.issue_enrollment_code().await.unwrap();
    h.now.fetch_add(11 * 60, Ordering::SeqCst);
    assert_eq!(enroll(&h, &old, INSTALL_B, "s2").await.0, StatusCode::UNAUTHORIZED);
    // Still valid at 9 minutes.
    let fresh = h.store.issue_enrollment_code().await.unwrap();
    h.now.fetch_add(9 * 60, Ordering::SeqCst);
    assert_eq!(enroll(&h, &fresh, INSTALL_B, "s2").await.0, StatusCode::OK);
}

#[tokio::test]
async fn code_is_case_insensitive() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.store.issue_enrollment_code().await.unwrap();
    let lower = format!(" {} ", code.to_lowercase());
    assert_eq!(enroll(&h, &lower, INSTALL_A, "s").await.0, StatusCode::OK);
}

#[tokio::test]
async fn reenroll_same_installation_reuses_device() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c1 = h.store.issue_enrollment_code().await.unwrap();
    let (_, p1) = enroll(&h, &c1, INSTALL_A, "serial-1").await;
    let tok1 = p1["companionToken"].as_str().unwrap().to_owned();
    // Revoked, then re-enrolled: un-revoked with new secrets.
    assert_eq!(call(&h, Method::POST, "/api/v1/companion/revoke", Some(&tok1), None).await.0, StatusCode::NO_CONTENT);
    let c2 = h.store.issue_enrollment_code().await.unwrap();
    let (status, p2) = enroll(&h, &c2, &INSTALL_A.to_uppercase(), "serial-1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(p1["deviceId"], p2["deviceId"]);
    assert_eq!(p1["account"]["account"], p2["account"]["account"]);
    assert_ne!(p1["companionToken"], p2["companionToken"]);
    assert_ne!(p1["account"]["code"], p2["account"]["code"]);
    let tok2 = p2["companionToken"].as_str().unwrap();
    assert_eq!(call(&h, Method::GET, "/api/v1/companion/endpoints", Some(tok2), None).await.0, StatusCode::OK);
    assert_eq!(
        call(&h, Method::GET, "/api/v1/companion/endpoints", Some(&tok1), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(h.store.list_devices().await.unwrap().len(), 1);
}

/// The native identity is stored keyed (HMAC with the installation's secret), never as a plain
/// hash; a device stored before that (no hint) adopts the identity of its next enrollment.
#[tokio::test]
async fn native_identity_is_stored_keyed_and_a_missing_one_is_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c1 = h.store.issue_enrollment_code().await.unwrap();
    enroll(&h, &c1, INSTALL_A, "serial-1").await;
    let hint = || async {
        sqlx::query_scalar::<_, Option<String>>("SELECT identity_hint FROM device")
            .fetch_one(h.store.pool())
            .await
            .unwrap()
    };
    assert_eq!(hint().await, Some(h.store.device_hash("serial-1")));
    assert_ne!(hint().await, Some(libreboox::store::token_hash("serial-1")));
    sqlx::query("UPDATE device SET identity_hint = NULL").execute(h.store.pool()).await.unwrap();
    let c2 = h.store.issue_enrollment_code().await.unwrap();
    assert_eq!(enroll(&h, &c2, INSTALL_A, "serial-1").await.0, StatusCode::OK);
    assert_eq!(hint().await, Some(h.store.device_hash("serial-1")));
    let c3 = h.store.issue_enrollment_code().await.unwrap();
    assert_eq!(enroll(&h, &c3, INSTALL_A, "serial-2").await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn reenroll_with_other_native_device_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c1 = h.store.issue_enrollment_code().await.unwrap();
    enroll(&h, &c1, INSTALL_A, "serial-1").await;
    let c2 = h.store.issue_enrollment_code().await.unwrap();
    assert_eq!(enroll(&h, &c2, INSTALL_A, "serial-2").await.0, StatusCode::UNAUTHORIZED);
    // The refused attempt did not burn the code.
    assert_eq!(enroll(&h, &c2, INSTALL_B, "serial-2").await.0, StatusCode::OK);
}

#[tokio::test]
async fn second_installation_gets_second_device_and_both_listed() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c1 = h.store.issue_enrollment_code().await.unwrap();
    let (_, p1) = enroll(&h, &c1, INSTALL_A, "serial-1").await;
    let c2 = h.store.issue_enrollment_code().await.unwrap();
    let (_, p2) = enroll(&h, &c2, INSTALL_B, "serial-2").await;
    assert_ne!(p1["deviceId"], p2["deviceId"]);
    let list = h.store.list_devices().await.unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().all(|d| !d.revoked));
}

#[tokio::test]
async fn revoke_blocks_companion_and_native_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.store.issue_enrollment_code().await.unwrap();
    let (_, p) = enroll(&h, &code, INSTALL_A, "s").await;
    let tok = p["companionToken"].as_str().unwrap();
    let id = p["deviceId"].as_str().unwrap();
    // Give the device a native bearer and a grant, as Tasks A5 and A8 will.
    let bearer = libreboox::store::token();
    let hash = libreboox::store::token_hash(&bearer);
    sqlx::query("UPDATE device SET bearer_hash = ? WHERE id = ?")
        .bind(hash)
        .bind(id)
        .execute(h.store.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO grants (id, device_id, kind) VALUES ('g1', ?, 'oss')")
        .bind(id)
        .execute(h.store.pool())
        .await
        .unwrap();
    assert_eq!(h.store.device_by_bearer(&bearer).await.unwrap().as_deref(), Some(id));
    let me = |h: &Harness| {
        let r = Request::builder()
            .uri("/api/1/users/me")
            .header(header::HOST, HOST)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        h.app.clone().oneshot(r)
    };
    assert_eq!(me(&h).await.unwrap().status(), StatusCode::OK);
    let (s, e) = call(&h, Method::GET, "/api/v1/companion/endpoints", Some(tok), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(e["nativeUid"], h.store.uid());
    // The status route went with 0.3.0's companion.
    assert_eq!(call(&h, Method::GET, "/api/v1/companion/status", Some(tok), None).await.0, StatusCode::NOT_FOUND);

    assert_eq!(call(&h, Method::POST, "/api/v1/companion/revoke", Some(tok), None).await.0, StatusCode::NO_CONTENT);
    let (s, body) = call(&h, Method::GET, "/api/v1/companion/endpoints", Some(tok), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], -1);
    assert!(h.store.device_by_bearer(&bearer).await.unwrap().is_none());
    assert_eq!(me(&h).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grants").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(grants, 0);
    assert!(h.store.list_devices().await.unwrap()[0].revoked);
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.store.issue_enrollment_code().await.unwrap();
    let mut extra = enroll_body(&code, INSTALL_A, "s");
    extra["nativeUid"] = json!("q_x");
    assert_eq!(call(&h, Method::POST, "/api/v1/companion/enroll", None, Some(extra)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(enroll(&h, &code, "not-a-uuid", "s").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(enroll(&h, &code, INSTALL_A, &"x".repeat(201)).await.0, StatusCode::BAD_REQUEST);
    let big = json!({"code": code, "installationId": INSTALL_A, "nativeDeviceId": "s", "model": "m".repeat(70_000)});
    assert_eq!(
        call(&h, Method::POST, "/api/v1/companion/enroll", None, Some(big)).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(call(&h, Method::GET, "/api/v1/companion/endpoints", None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        call(&h, Method::GET, "/api/v1/companion/endpoints", Some("nope"), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(call(&h, Method::GET, "/api/v1/companion/enroll", None, None).await.0, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(call(&h, Method::GET, "/api/v1/companion/other", None, None).await.0, StatusCode::NOT_FOUND);
    // None of that used the code.
    assert_eq!(enroll(&h, &code, INSTALL_A, "s").await.0, StatusCode::OK);
}

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/profile.json");
const FIXTURE_UID: &str = "q_00112233445566778899aabbccddeeff";

fn fixture_profile(h: &Harness) -> Value {
    cluster::profile(
        &h.cfg,
        "0123456789abcdef0123456789abcdef",
        FIXTURE_UID,
        "libreboox-00112233445566778899aabbccddeeff",
        "COMPANION_TOKEN_PLACEHOLDER",
        ("device-0123456789abcdef0123456789abcdef@libreboox.invalid", "LOGIN_CODE_PLACEHOLDER"),
    )
}

#[tokio::test]
async fn profile_fixture_is_current() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let want = serde_json::to_string_pretty(&fixture_profile(&h)).unwrap() + "\n";
    if std::env::var_os("LIBREBOOX_UPDATE_FIXTURE").is_some() {
        std::fs::write(FIXTURE, &want).unwrap();
    }
    assert_eq!(std::fs::read_to_string(FIXTURE).unwrap(), want, "run with LIBREBOOX_UPDATE_FIXTURE=1 to regenerate");
}

#[tokio::test]
async fn live_enroll_matches_fixture_shape() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(FIXTURE).unwrap()).unwrap();
    let code = h.store.issue_enrollment_code().await.unwrap();
    let (_, live) = enroll(&h, &code, INSTALL_A, "s").await;
    let (mut a, mut b) = (Vec::new(), Vec::new());
    shape(&live, "", &mut a);
    shape(&fixture, "", &mut b);
    a.sort();
    b.sort();
    assert_eq!(a, b);
    // The installation's own identifiers differ; with them swapped, the cluster is identical.
    let real_hex = h.store.uid().trim_start_matches("q_");
    let fixed_hex = FIXTURE_UID.trim_start_matches("q_");
    let swapped = live["cluster"].to_string().replace(real_hex, fixed_hex).replace(&real_hex[..16], &fixed_hex[..16]);
    assert_eq!(serde_json::from_str::<Value>(&swapped).unwrap(), fixture["cluster"]);
    assert_eq!(live["version"], fixture["version"]);
}

#[tokio::test]
async fn filter_route_lists_block_list_and_custom() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.settings
        .update(&h.store, |i| i.filter.custom = vec!["*.x.org".to_owned(), "y.example".to_owned()])
        .await
        .unwrap();
    let code = h.store.issue_enrollment_code().await.unwrap();
    let (_, p) = enroll(&h, &code, INSTALL_A, "s").await;
    let tok = p["companionToken"].as_str().unwrap();
    let (s, v) = call(&h, Method::GET, "/api/v1/companion/filter", Some(tok), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["version"], 1);
    assert_eq!(v["custom"], json!(["*.x.org", "y.example"]));

    let r = Request::builder().uri("/blocklist.txt").header(header::HOST, HOST).body(Body::empty()).unwrap();
    let res = h.app.clone().oneshot(r).await.unwrap();
    let body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let served: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    let listed: Vec<&str> = v["listed"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
    assert!(!listed.is_empty());
    assert_eq!(listed, served);
}

#[tokio::test]
async fn filter_route_needs_token() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    assert_eq!(call(&h, Method::GET, "/api/v1/companion/filter", None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&h, Method::GET, "/api/v1/companion/filter", Some("nope"), None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn probe_accepts_a_full_report_of_every_asked_host() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let custom: Vec<String> = (0..libreboox::settings::MAX_FILTER_ENTRIES).map(|i| format!("h{i}.example")).collect();
    h.settings.update(&h.store, |i| i.filter.custom = custom.clone()).await.unwrap();
    let code = h.store.issue_enrollment_code().await.unwrap();
    let (_, p) = enroll(&h, &code, INSTALL_A, "s").await;
    let tok = p["companionToken"].as_str().unwrap();
    let addresses: Vec<String> = (1..=16).map(|i| format!("2001:db8:aaaa:bbbb:cccc:dddd:eeee:{i:x}")).collect();
    let asked = libreboox::reference::request(&custom);
    let hosts: Vec<Value> = asked["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| json!({"host": n, "dns": "ok", "addresses": addresses, "tcp": "open"}))
        .collect();
    let report = json!({"version": 1, "measuredAt": 1, "hosts": hosts});
    assert!(report.to_string().len() > 64 * 1024);
    let (s, _) = call(&h, Method::POST, "/api/v1/companion/probe", Some(tok), Some(report)).await;
    assert_eq!(s, StatusCode::OK);
}
