//! Against the real Sync Gateway fixture (`scripts/gateway-fixture.sh up`). Skipped unless
//! `LIBREBOOX_TEST_GATEWAY=1`; `LIBREBOOX_REQUIRE_GATEWAY=1` turns a skip into a failure.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use libreboox::config::GatewayConfig;
use libreboox::gateway::{COOKIE_NAME, Changes, Client, DocRev, principal};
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

/// The tests share one database and the backup ones purge it, so every test holds this.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    let _serial = SERIAL.lock().await;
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

/// A deleted document reaches the devices that may read it: its tombstone stays in the channel.
#[tokio::test]
async fn real_deletion_reaches_the_channel() {
    if !enabled() {
        return;
    }
    let _serial = SERIAL.lock().await;
    let uid = format!("q_{}", hex(32));
    let gw = Client::new(&cfg("neocloud"), &uid).unwrap();
    let (id, channel) = (hex(32), format!("{uid}-MESSAGE"));
    gw.put_doc(&id, &json!({"user": uid, "dbId": channel})).await.unwrap();
    let Changes::Page(_, before) = gw.changes(&channel, "", 10).await.unwrap() else { panic!("too large") };
    gw.delete_doc(&id).await.unwrap();
    assert_eq!(gw.get_doc(&id).await.unwrap(), None);
    let Changes::Page(after, _) = gw.changes(&channel, &before, 10).await.unwrap() else { panic!("too large") };
    assert!(after.iter().any(|d| d["_deleted"] == true && d["_id"] == *id), "{after:?}");
    gw.delete_doc(&id).await.unwrap(); // already gone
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
    let _serial = SERIAL.lock().await;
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

fn admin_client() -> (Client, String) {
    let uid = format!("q_{}", hex(32));
    (Client::new(&cfg("neocloud"), &uid).unwrap(), uid)
}

fn doc_of(uid: &str, n: u32) -> serde_json::Value {
    json!({"user": uid, "dbId": format!("{uid}-1"), "n": n})
}

async fn rev_of(gw: &Client, id: &str) -> DocRev {
    let (all, _) = gw.doc_revs("", 1000).await.unwrap();
    all.into_iter().find(|r| r.id == id).unwrap()
}

#[tokio::test]
async fn an_exported_document_imports_with_the_same_revision_and_history() {
    if !enabled() {
        return;
    }
    let _serial = SERIAL.lock().await;
    let (gw, uid) = admin_client();
    let id = format!("libreboox-real-{}", hex(12));
    for n in 1..=3 {
        gw.put_doc(&id, &doc_of(&uid, n)).await.unwrap();
    }
    let before = gw.get_doc(&id).await.unwrap().unwrap();
    let rev = rev_of(&gw, &id).await;
    assert_eq!(rev.rev, before["_rev"].as_str().unwrap());
    let exported = gw.export_doc(&rev).await.unwrap();
    let ids = exported["_revisions"]["ids"].clone();
    assert_eq!(ids.as_array().unwrap().len(), 3, "{exported}");

    gw.purge_all().await.unwrap();
    assert!(gw.get_doc(&id).await.unwrap().is_none());
    gw.import_docs(&[exported]).await.unwrap();

    let after = gw.get_doc(&id).await.unwrap().unwrap();
    assert_eq!(after["_rev"], before["_rev"]);
    let again = gw.export_doc(&rev_of(&gw, &id).await).await.unwrap();
    assert_eq!(again["_revisions"]["ids"], ids);
}

#[tokio::test]
async fn a_document_with_an_attachment_survives_export_and_import() {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    if !enabled() {
        return;
    }
    let _serial = SERIAL.lock().await;
    let (gw, uid) = admin_client();
    let id = format!("libreboox-real-{}", hex(12));
    let bytes: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let mut doc = doc_of(&uid, 1);
    doc["_attachments"] = json!({"blob.bin": {"content_type": "application/octet-stream", "data": data}});
    gw.put_doc(&id, &doc).await.unwrap();

    let exported = gw.export_doc(&rev_of(&gw, &id).await).await.unwrap();
    gw.purge_all().await.unwrap();
    gw.import_docs(&[exported]).await.unwrap();

    let back = reqwest::Client::builder().no_proxy().build().unwrap();
    let got = back.get(format!("{ADMIN}/neocloud/{id}/blob.bin")).send().await.unwrap();
    assert_eq!(got.status(), StatusCode::OK);
    let got = got.bytes().await.unwrap();
    assert_eq!(Sha256::digest(&got), Sha256::digest(&bytes));
}

#[tokio::test]
async fn a_deleted_document_is_exported_and_imported_as_a_tombstone() {
    if !enabled() {
        return;
    }
    let _serial = SERIAL.lock().await;
    let (gw, uid) = admin_client();
    let id = format!("libreboox-real-{}", hex(12));
    gw.put_doc(&id, &doc_of(&uid, 1)).await.unwrap();
    let rev = gw.get_doc(&id).await.unwrap().unwrap()["_rev"].as_str().unwrap().to_owned();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let res = http.delete(format!("{ADMIN}/neocloud/{id}?rev={rev}")).send().await.unwrap();
    assert!(res.status().is_success());
    let tomb = rev_of(&gw, &id).await;
    assert!(tomb.deleted);

    let exported = gw.export_doc(&tomb).await.unwrap();
    gw.purge_all().await.unwrap();
    gw.import_docs(&[exported]).await.unwrap();

    assert!(gw.get_doc(&id).await.unwrap().is_none());
    let after = rev_of(&gw, &id).await;
    assert!(after.deleted);
    assert_eq!(after.rev, tomb.rev);
}

#[tokio::test]
async fn purge_all_leaves_no_document() {
    if !enabled() {
        return;
    }
    let _serial = SERIAL.lock().await;
    let (gw, uid) = admin_client();
    gw.purge_all().await.unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut first = String::new();
    for n in 0..4 {
        let id = format!("libreboox-real-{}", hex(12));
        gw.put_doc(&id, &doc_of(&uid, n)).await.unwrap();
        if n == 0 {
            first = id;
        }
    }
    let rev = gw.get_doc(&first).await.unwrap().unwrap()["_rev"].as_str().unwrap().to_owned();
    http.delete(format!("{ADMIN}/neocloud/{first}?rev={rev}")).send().await.unwrap();

    assert_eq!(gw.purge_all().await.unwrap(), 4);
    assert!(gw.doc_revs("", 100).await.unwrap().0.is_empty());
}

#[tokio::test]
async fn delete_user_removes_the_user_and_a_missing_one_is_fine() {
    if !enabled() {
        return;
    }
    let _serial = SERIAL.lock().await;
    let (gw, _) = admin_client();
    let p = principal(&hex(32));
    gw.ensure_user(&p, &[]).await.unwrap();
    gw.delete_user(&p).await.unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let res = http.get(format!("{ADMIN}/neocloud/_user/{p}")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    gw.delete_user(&p).await.unwrap();
}

/// A restore imports the archive's documents on a server with another uid: the tombstone keeps the
/// archive's owner and channel, so a user granted that channel still sees it.
#[tokio::test]
async fn a_tombstone_imported_on_another_server_stays_in_its_owners_channel() {
    if !enabled() {
        return;
    }
    let _serial = SERIAL.lock().await;
    let (gw_a, uid_a) = admin_client();
    let (gw_b, _) = admin_client();
    let id = format!("libreboox-real-{}", hex(12));
    gw_a.put_doc(&id, &doc_of(&uid_a, 1)).await.unwrap();
    let rev = gw_a.get_doc(&id).await.unwrap().unwrap()["_rev"].as_str().unwrap().to_owned();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    http.delete(format!("{ADMIN}/neocloud/{id}?rev={rev}")).send().await.unwrap();
    let exported = gw_a.export_doc(&rev_of(&gw_a, &id).await).await.unwrap();
    gw_a.purge_all().await.unwrap();

    // The grant exists before the import: Sync Gateway does not backfill a tombstone to a later grant.
    let p = principal(&hex(32));
    gw_a.ensure_user(&p, &[]).await.unwrap();
    let (session, _) = gw_a.create_session(&p, Duration::from_secs(3600)).await.unwrap();
    gw_b.import_docs(&[exported]).await.unwrap();

    let feed = http
        .get(format!("{ADMIN}/neocloud/_changes?filter=sync_gateway/bychannel&channels={uid_a}&style=all_docs"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(feed.contains(&id) && feed.contains("\"deleted\":true"), "{feed}");
    let seen = http
        .get(format!("{PUBLIC}/neocloud/_changes?style=all_docs"))
        .header("Cookie", format!("{COOKIE_NAME}={session}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(seen.contains(&id), "{seen}");
}
