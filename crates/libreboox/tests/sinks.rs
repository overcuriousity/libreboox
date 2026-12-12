#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::boox::sinks::{Category, record};
use libreboox::config::Config;
use libreboox::store::Store;
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";

async fn app(dir: &std::path::Path) -> (axum::Router, Store) {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg: Config = libreboox::config::load(&path).unwrap();
    let st = AppState::open(cfg).await.unwrap();
    let store = st.store.clone();
    (build(st).await.unwrap(), store)
}

fn req(method: Method, uri: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(uri).header(header::HOST, HOST)
}

async fn rows(store: &Store) -> Vec<(String, String, String, i64)> {
    sqlx::query_as("SELECT method, template, category, count FROM unknown_request ORDER BY method, template")
        .fetch_all(store.pool())
        .await
        .unwrap()
}

async fn json_body(res: axum::response::Response) -> Value {
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn log_sink_answers_204_and_never_reads_body() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    let polled = Arc::new(AtomicBool::new(false));
    let flag = polled.clone();
    let stream = futures_util::stream::poll_fn(move |_| {
        flag.store(true, Ordering::SeqCst);
        Poll::Ready(Some(Err::<Bytes, _>(std::io::Error::other("the body must not be read"))))
    });
    let r = req(Method::POST, "/sink/log/reports").body(Body::from_stream(stream)).unwrap();
    let res = app.oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(!polled.load(Ordering::SeqCst), "the log sink polled the request body");
    assert!(rows(&store).await.is_empty());
}

#[tokio::test]
async fn generate_204_has_empty_body_and_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    let res = app.oneshot(req(Method::GET, "/generate_204").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(res.into_body().collect().await.unwrap().to_bytes().is_empty());
    assert!(rows(&store).await.is_empty());
}

#[tokio::test]
async fn unknown_request_recorded_without_query() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    let r = req(Method::GET, "/x?imei=123")
        .header("x-imei", "imei-in-a-header")
        .header(header::USER_AGENT, "imei-agent")
        .header("x-forwarded-for", "192.0.2.7")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(rows(&store).await, vec![("GET".into(), "/x".into(), "unknown".into(), 1)]);
    let dump: Vec<(String,)> = sqlx::query_as(
        "SELECT method || '|' || template || '|' || category || '|' || count || '|' || first_seen || '|' || last_seen FROM unknown_request",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    for (row,) in dump {
        assert!(!row.contains("imei") && !row.contains("123") && !row.contains("192.0.2.7"), "{row}");
    }
}

#[tokio::test]
async fn unknown_paths_are_recorded_as_templates_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    for p in ["/wp/12345678/x", "/wp/87654321/x", "/wp/550e8400-e29b-41d4-a716-446655440000/x"] {
        let res = app.clone().oneshot(req(Method::GET, p).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(rows(&store).await, vec![("GET".into(), "/wp/{id}/x".into(), "unknown".into(), 3)]);
}

#[tokio::test]
async fn unknown_table_caps_at_2000_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (_app, store) = app(dir.path()).await;
    for i in 0..2100 {
        record(&store, &Method::GET, &format!("/flood/p{i}"), Category::Unknown).await;
    }
    // A path already recorded keeps counting once the table is full.
    record(&store, &Method::GET, "/flood/p7", Category::Unknown).await;
    let all = rows(&store).await;
    assert_eq!(all.len(), 2001);
    let overflow = all.iter().find(|r| r.0 == "*").unwrap();
    assert_eq!((overflow.1.as_str(), overflow.3), ("{overflow}", 100));
    let p7 = all.iter().find(|r| r.1 == "/flood/p7").unwrap();
    assert_eq!(p7.3, 2);
}

#[tokio::test]
async fn telemetry_and_refused_answer_404_in_the_envelope_and_are_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    let res = app
        .clone()
        .oneshot(req(Method::POST, "/api/1/statistics/update?mac=aa").body(Body::from("{\"imei\":1}")).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(res).await, json!({"code": -1, "result_code": -1, "error": "Not Found"}));
    let res = app.oneshot(req(Method::GET, "/api/1/apks/12345678").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        rows(&store).await,
        vec![
            ("GET".into(), "/api/1/apks/{id}".into(), "refused".into(), 1),
            ("POST".into(), "/api/1/statistics/update".into(), "telemetry".into(), 1),
        ]
    );
}

/// `OnyxStatisticsService GET statistics/person/{mac}`: Retrofit leaves the colons as they are.
#[tokio::test]
async fn a_mac_in_the_path_is_never_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    for p in [
        "/api/1/statistics/person/AA:BB:CC:DD:EE:FF",
        "/api/1/statistics/person/aa%3Abb%3Acc%3Add%3Aee%3Aff",
        "/api/1/devices/findByMac/AA-BB-CC-DD-EE-FF",
        "/api/1/somethingNew/AA:BB:CC:DD:EE:FF",
        "/elsewhere/AA:BB:CC:DD:EE:FF/x",
    ] {
        let res = app.clone().oneshot(req(Method::GET, p).body(Body::empty()).unwrap()).await.unwrap();
        assert!(res.status().is_client_error() || res.status().is_server_error(), "{p}");
    }
    let all = rows(&store).await;
    for r in &all {
        let t = r.1.to_ascii_lowercase();
        assert!(!t.contains("aa") && !t.contains("ff") && !t.contains(':'), "a MAC was recorded: {all:?}");
    }
    assert!(all.iter().any(|r| r.1 == "/api/1/statistics/person/{\u{2026}}" && r.3 == 2), "{all:?}");
}

/// Rows recorded before the collapse knew device identifiers are rewritten on the next start: merged
/// into their new template, counts added, first and last seen kept.
#[tokio::test]
async fn stored_identifiers_are_scrubbed_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (_app, store) = app(dir.path()).await;
    for (m, t, c, n, first, last) in [
        ("GET", "/api/1/statistics/person/aa:bb:cc:dd:ee:ff", "telemetry", 3, 10, 20),
        ("GET", "/api/1/statistics/person/11:22:33:44:55:66", "telemetry", 2, 5, 30),
        ("GET", "/api/1/statistics/person/{\u{2026}}", "telemetry", 1, 7, 8),
        ("POST", "/x/NX3A1B2C3D/y", "unknown", 4, 1, 2),
        ("GET", "/wp/{id}/x", "unknown", 6, 1, 2),
        ("*", "{overflow}", "overflow", 9, 1, 2),
    ] {
        sqlx::query(
            "INSERT INTO unknown_request (method, template, category, count, first_seen, last_seen) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(m)
        .bind(t)
        .bind(c)
        .bind(n)
        .bind(first)
        .bind(last)
        .execute(store.pool())
        .await
        .unwrap();
    }
    drop(_app);
    drop(store);
    let (_app, store) = app(dir.path()).await;
    let all: Vec<(String, String, String, i64, i64, i64)> = sqlx::query_as(
        "SELECT method, template, category, count, first_seen, last_seen FROM unknown_request ORDER BY method, template",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    assert_eq!(
        all,
        vec![
            ("*".into(), "{overflow}".into(), "overflow".into(), 9, 1, 2),
            ("GET".into(), "/api/1/statistics/person/{\u{2026}}".into(), "telemetry".into(), 6, 5, 30),
            ("GET".into(), "/wp/{id}/x".into(), "unknown".into(), 6, 1, 2),
            ("POST".into(), "/x/{id}/y".into(), "unknown".into(), 4, 1, 2),
        ]
    );
}

#[tokio::test]
async fn a_recording_failure_does_not_change_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    sqlx::query("DROP TABLE unknown_request").execute(store.pool()).await.unwrap();
    let res = app.clone().oneshot(req(Method::GET, "/api/1/apks").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(res).await["error"], "Not Found");
    let res = app.oneshot(req(Method::GET, "/nothing-here").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn oss_on_the_root_is_answered_by_the_boox_side_unrecorded() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    // `/` is also an owner page (GET only); OSS on it, with any method, is still the BOOX side's: an
    // unknown access key is refused in OSS XML.
    for m in [Method::GET, Method::PUT, Method::DELETE] {
        let oss = req(m.clone(), "/").header(header::AUTHORIZATION, "OSS a:b").body(Body::empty()).unwrap();
        let res = app.clone().oneshot(oss).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{m} /");
        assert_eq!(res.headers()["x-oss-request-id"], "libreboox", "{m} /");
    }
    assert!(rows(&store).await.is_empty());
}

#[tokio::test]
async fn a_cross_origin_post_with_a_cookie_reaches_the_boox_routes() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _store) = app(dir.path()).await;
    let r = req(Method::POST, "/sink/log/x")
        .header(header::ORIGIN, "https://evil.test")
        .header(header::COOKIE, "SyncGatewaySession=abc")
        .body(Body::from("log"))
        .unwrap();
    let res = app.oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(res.headers()[header::STRICT_TRANSPORT_SECURITY], "max-age=63072000");
}

#[tokio::test]
async fn the_owner_ui_still_blocks_a_cross_origin_post_with_a_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _store) = app(dir.path()).await;
    let r = req(Method::POST, "/auth/sign-in")
        .header(header::ORIGIN, "https://evil.test")
        .header(header::COOKIE, "a=b")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(r).await.unwrap().status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn boox_json_answers_carry_the_minimal_headers_and_no_csp() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _store) = app(dir.path()).await;
    let res = app.oneshot(req(Method::GET, "/api/1/fonts").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let h = res.headers();
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert_eq!(h[header::STRICT_TRANSPORT_SECURITY], "max-age=63072000");
    assert!(!h.contains_key(header::CONTENT_SECURITY_POLICY));
}

fn decrypt_like_firmware(key: &str, cert: &str) -> String {
    use aes::cipher::{BlockCipherDecrypt, KeyInit};
    use md5::Digest;
    let raw = hex::decode(cert).unwrap();
    assert!(!raw.is_empty() && raw.len().is_multiple_of(16), "{cert}");
    let cipher = aes::Aes128::new(&md5::Md5::digest(key.as_bytes()));
    let mut out = Vec::new();
    for chunk in raw.chunks(16) {
        let mut block = aes::Block::try_from(chunk).unwrap();
        cipher.decrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    let pad = usize::from(*out.last().unwrap());
    assert!((1..=16).contains(&pad), "padding {pad}");
    assert!(out[out.len() - pad..].iter().all(|b| usize::from(*b) == pad));
    out.truncate(out.len() - pad);
    String::from_utf8(out).unwrap()
}

#[tokio::test]
async fn cloud_storage_certificates_decrypt_to_an_empty_provider_list() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    for name in ["cloudStorageV2", "cloudStorage"] {
        let uri = format!("/sink/data/api/certificates/findByNameWithKey?name={name}");
        let res = app.clone().oneshot(req(Method::GET, &uri).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{name}");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let v = json_body(res).await;
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 2, "{v}");
        assert_eq!(v["key"], "libreboox-cloud-storage");
        let plain = decrypt_like_firmware(v["key"].as_str().unwrap(), v["cert"].as_str().unwrap());
        assert_eq!(plain, r#"{"certificates":[]}"#);
    }
    assert!(rows(&store).await.is_empty());
}

#[tokio::test]
async fn other_certificate_names_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    for uri in [
        "/sink/data/api/certificates/findByNameWithKey?name=calendar",
        "/sink/data/api/certificates/findByNameWithKey",
        "/sink/data/api/certificates/findByNameWithKey?name=cloudStorageV2x",
    ] {
        let res = app.clone().oneshot(req(Method::GET, uri).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(json_body(res).await, json!({"code": -1, "result_code": -1, "error": "Not Found"}));
    }
    let post = req(Method::POST, "/sink/data/api/certificates/findByNameWithKey?name=cloudStorageV2");
    let res = app.oneshot(post.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        rows(&store).await,
        vec![
            ("GET".into(), "/sink/data/api/certificates/findByNameWithKey".into(), "refused".into(), 3),
            ("POST".into(), "/sink/data/api/certificates/findByNameWithKey".into(), "refused".into(), 1),
        ]
    );
}

#[tokio::test]
async fn boox_routes_refuse_a_foreign_host_name() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = app(dir.path()).await;
    for (m, p) in [(Method::POST, "/sink/log/x"), (Method::GET, "/generate_204"), (Method::GET, "/api/1/apks")] {
        let r = Request::builder().method(m.clone()).uri(p).header(header::HOST, "evil.test").body(Body::empty());
        let res = app.clone().oneshot(r.unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST, "{m} {p}");
    }
    let r = Request::get("/generate_204").body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(r).await.unwrap().status(), StatusCode::MISDIRECTED_REQUEST, "no Host");
    let r = Request::get("/generate_204").header(header::HOST, format!("{HOST}:8443")).body(Body::empty()).unwrap();
    assert_eq!(app.oneshot(r).await.unwrap().status(), StatusCode::MISDIRECTED_REQUEST, "other port");
    assert!(rows(&store).await.is_empty());
}
