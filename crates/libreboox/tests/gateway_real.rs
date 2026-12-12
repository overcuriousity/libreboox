//! Against the real Sync Gateway fixture (`scripts/gateway-fixture.sh up`). Skipped unless
//! `LIBREBOOX_TEST_GATEWAY=1`; `LIBREBOOX_REQUIRE_GATEWAY=1` turns a skip into a failure.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use libreboox::config::GatewayConfig;
use libreboox::gateway::{COOKIE_NAME, Client, principal};
use reqwest::StatusCode;
use serde_json::json;

const PUBLIC: &str = "http://127.0.0.1:19767";
const ADMIN: &str = "http://127.0.0.1:19768";

fn enabled() -> bool {
    if std::env::var("LIBREBOOX_TEST_GATEWAY").as_deref() == Ok("1") {
        return true;
    }
    assert_ne!(
        std::env::var("LIBREBOOX_REQUIRE_GATEWAY").as_deref(),
        Ok("1"),
        "LIBREBOOX_REQUIRE_GATEWAY=1 but LIBREBOOX_TEST_GATEWAY is not 1"
    );
    eprintln!("skipped: set LIBREBOOX_TEST_GATEWAY=1 with scripts/gateway-fixture.sh up");
    false
}

fn cfg(db: &str) -> GatewayConfig {
    GatewayConfig {
        public_url: PUBLIC.parse().unwrap(),
        admin_url: ADMIN.parse().unwrap(),
        database: db.into(),
        admin_credential_file: None,
    }
}

fn hex(n: usize) -> String {
    libreboox::store::token_hash(&libreboox::store::token())[..n].to_owned()
}

/// `PUT /neocloud/<doc>` on the public API as the session's user.
async fn put_doc(http: &reqwest::Client, session: &str, doc: &str, body: serde_json::Value) -> StatusCode {
    http.put(format!("{PUBLIC}/neocloud/{doc}"))
        .header("Cookie", format!("{COOKIE_NAME}={session}"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
}

async fn get_db(http: &reqwest::Client, session: &str) -> StatusCode {
    http.get(format!("{PUBLIC}/neocloud/"))
        .header("Cookie", format!("{COOKIE_NAME}={session}"))
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn real_gateway_session_roundtrip() {
    if !enabled() {
        return;
    }
    let uid = format!("q_{}", hex(32));
    let gw = Client::new(&cfg("neocloud"), &uid).unwrap();
    gw.check_db().await.expect("the fixture's database must carry libreboox's marker");
    assert!(Client::new(&cfg("nosuchdb"), &uid).unwrap().check_db().await.is_err());

    let device = hex(32);
    let p = principal(&device);
    gw.ensure_user(&p, &[format!("{uid}-1"), "foreign-1".into()]).await.unwrap();
    gw.ensure_user(&p, &[format!("{uid}-1")]).await.unwrap(); // update keeps the user working
    let (session, expires) = gw.create_session(&p, Duration::from_secs(24 * 3600)).await.unwrap();
    let left = expires - time::OffsetDateTime::now_utc();
    assert!(left > time::Duration::hours(23) && left <= time::Duration::hours(24), "{left}");

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(get_db(&http, &session).await, StatusCode::OK);
    let doc = format!("libreboox-real-{}", hex(12));
    assert_eq!(
        put_doc(&http, &session, &doc, json!({"user": uid, "dbId": format!("{uid}-1")})).await,
        StatusCode::CREATED
    );
    assert_eq!(
        put_doc(&http, &session, &format!("{doc}-x"), json!({"user": "other", "dbId": "other-1"})).await,
        StatusCode::FORBIDDEN,
        "the sync function let a foreign owner through"
    );

    gw.delete_session(&session).await.unwrap();
    assert_eq!(get_db(&http, &session).await, StatusCode::UNAUTHORIZED);
    gw.delete_session(&session).await.unwrap(); // already gone

    let (a, _) = gw.create_session(&p, Duration::from_secs(3600)).await.unwrap();
    let (b, _) = gw.create_session(&p, Duration::from_secs(3600)).await.unwrap();
    assert_eq!(get_db(&http, &a).await, StatusCode::OK);
    gw.delete_sessions(&p).await.unwrap();
    assert_eq!(get_db(&http, &a).await, StatusCode::UNAUTHORIZED);
    assert_eq!(get_db(&http, &b).await, StatusCode::UNAUTHORIZED);
    gw.delete_sessions(&principal(&hex(32))).await.unwrap(); // a user that never existed
}

/// The tablet's path: `users/syncToken` through libreboox stores a grant whose backend session works.
#[tokio::test]
async fn real_sync_token_through_libreboox() {
    use axum::body::Body;
    use axum::http::{Method, Request, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    if !enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://libreboox.test\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"{PUBLIC}\"\nadmin_url = \"{ADMIN}\"\n",
        dir.path().join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let st = libreboox::app::AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let store = st.store.clone();
    let app = libreboox::app::build(st).await.unwrap();
    let send = |method: Method, uri: &str, auth: Option<String>, body: String, ct: &str| {
        let mut r = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "libreboox.test")
            .header("DeviceUniqueId", "AA:BB")
            .header(header::CONTENT_TYPE, ct);
        if let Some(a) = auth {
            r = r.header(header::AUTHORIZATION, a);
        }
        let app = app.clone();
        let req = r.body(Body::from(body)).unwrap();
        async move {
            let res = app.oneshot(req).await.unwrap();
            let s = res.status();
            let v: serde_json::Value =
                serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap_or_default();
            (s, v)
        }
    };
    let code = store.issue_enrollment_code().await.unwrap();
    let install = format!("{}-{}-4{}-8{}-{}", hex(8), hex(4), hex(3), hex(3), hex(12));
    let enroll = json!({"code": code, "installationId": install, "nativeDeviceId": "s", "model": "Go 10.3"});
    let (s, p) = send(Method::POST, "/api/v1/companion/enroll", None, enroll.to_string(), "application/json").await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", p["account"]["account"].as_str().unwrap())
        .append_pair("code", p["account"]["code"].as_str().unwrap())
        .finish();
    let (s, b) = send(Method::POST, "/api/1/users/signin", None, form, "application/x-www-form-urlencoded").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let bearer = format!("Bearer {}", b["data"]["token"].as_str().unwrap());

    let uid = store.uid().to_owned();
    let (s, b) = send(
        Method::POST,
        "/api/1/users/updateSyncChannels",
        Some(bearer.clone()),
        json!([format!("{uid}-n")]).to_string(),
        "application/json",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = send(Method::GET, "/api/1/users/syncToken", Some(bearer), String::new(), "application/json").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["data"]["cookie_name"], COOKIE_NAME);
    let front = b["data"]["session_id"].as_str().unwrap();
    let backend: String = sqlx::query_scalar("SELECT backend_session FROM grants WHERE id = ?")
        .bind(libreboox::store::token_hash(front))
        .fetch_one(store.pool())
        .await
        .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(get_db(&http, &backend).await, StatusCode::OK);
    assert_eq!(get_db(&http, front).await, StatusCode::UNAUTHORIZED, "the front id is not a Gateway session");
    let doc = format!("libreboox-real-{}", hex(12));
    assert_eq!(
        put_doc(&http, &backend, &doc, json!({"user": uid, "dbId": format!("{uid}-n")})).await,
        StatusCode::CREATED
    );

    let (s, _) = send(
        Method::POST,
        "/api/v1/companion/revoke",
        Some(format!("Bearer {}", p["companionToken"].as_str().unwrap())),
        String::new(),
        "application/json",
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(get_db(&http, &backend).await, StatusCode::UNAUTHORIZED, "revoke left the backend session alive");
}
