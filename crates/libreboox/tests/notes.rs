#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Notes: the notebooks libreboox holds (the NOTE changes feed, against the fake Sync Gateway),
//! the companion's count (`POST /api/v1/companion/notes`) and the Notes line of the Integrations
//! overview.

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use fake::FakeGateway;
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::notes::{self, Read};
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const NOW: i64 = 1_800_000_000;

struct H {
    st: AppState,
    gw: FakeGateway,
    app: axum::Router,
    now: Arc<AtomicI64>,
    cookie: String,
    _dir: tempfile::TempDir,
}

async fn setup() -> H {
    let gw = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{}\"\n",
        dir.path().join("data"),
        gw.url
    );
    std::fs::write(&path, toml).unwrap();
    let mut st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let now = Arc::new(AtomicI64::new(NOW));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st.clone()).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = H { st, gw, app, now, cookie: String::new(), _dir: dir };
    let form = format!(
        "username=owner&password={}&next=/",
        url::form_urlencoded::byte_serialize(password.as_bytes()).collect::<String>()
    );
    let r = Request::builder()
        .method(Method::POST)
        .uri("/auth/sign-in")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let res = h.app.clone().oneshot(r).await.unwrap();
    h.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    h
}

impl H {
    fn note(&self, id: &str, doc: Value) {
        let mut doc = doc;
        doc["dbId"] = json!(format!("{}-NOTE_TREE", self.st.store.uid()));
        doc["user"] = json!(self.st.store.uid());
        self.gw.put_raw(id, doc);
    }

    async fn json(&self, method: Method, uri: &str, bearer: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = Request::builder().method(method).uri(uri).header(header::HOST, HOST);
        if let Some(b) = bearer {
            r = r.header(header::AUTHORIZATION, format!("Bearer {b}"));
        }
        let res = self
            .app
            .clone()
            .oneshot(r.body(body.map_or_else(Body::empty, |v| Body::from(v.to_string()))).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn enroll(&self, install: &str, model: &str) -> String {
        let code = self.st.store.issue_enrollment_code().await.unwrap();
        let body = json!({"code": code, "installationId": install, "nativeDeviceId": install, "model": model});
        let (s, p) = self.json(Method::POST, "/api/v1/companion/enroll", None, Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{p}");
        p["companionToken"].as_str().unwrap().to_owned()
    }

    async fn report(&self, token: &str, body: Value) -> StatusCode {
        self.json(Method::POST, "/api/v1/companion/notes", Some(token), Some(body)).await.0
    }

    /// The overview's Notes row, after checking the page passes `oc-check`.
    async fn notes_row(&self) -> String {
        let r = Request::builder()
            .uri("/integrations")
            .header(header::HOST, HOST)
            .header(header::COOKIE, &self.cookie)
            .header(header::ACCEPT, "text/html")
            .body(Body::empty())
            .unwrap();
        let res = self.app.clone().oneshot(r).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let html = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{findings:?}");
        let start = html.find(">Notes<").unwrap_or_else(|| panic!("no Notes row: {html}"));
        let end = html[start..].find("</li>").unwrap();
        html[start..start + end].to_owned()
    }
}

fn notebook(title: &str) -> Value {
    json!({"type": 1, "status": 1, "title": title, "parentUniqueId": "", "pageNameList": {"pageNameList": ["p1"]}})
}

#[tokio::test]
async fn live_notebooks_and_folders_are_counted_and_deletes_follow() {
    let h = setup().await;
    let uid = h.st.store.uid().to_owned();
    h.note("n1", notebook("One"));
    h.note("n2", notebook("Two"));
    h.note("f1", json!({"type": 0, "status": 1, "title": "Folder", "parentUniqueId": ""}));
    h.note("trash", json!({"type": 1, "status": 0, "title": "In the trash"}));
    h.note("tag", json!({"modeType": 1, "type": 1}));
    // Another channel's documents do not count.
    h.gw.put_raw(
        &format!("{uid}#book"),
        json!({"dbId": format!("{uid}-READER_LIBRARY"), "user": uid, "type": 1, "title": "x"}),
    );

    notes::sync(&h.st).await.unwrap();
    assert_eq!(notes::held(&h.st.store).await.unwrap(), (2, 1));

    // Only what changed is read again.
    h.note("n1", json!({"_deleted": true}));
    h.note("trash", notebook("Restored"));
    let before = h.gw.calls().len();
    notes::sync(&h.st).await.unwrap();
    assert_eq!(notes::held(&h.st.store).await.unwrap(), (2, 1));
    let reads: Vec<String> = h.gw.calls()[before..].to_vec();
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(reads[0].contains(&format!("channels={uid}-NOTE_TREE")) && reads[0].contains("since=6"), "{reads:?}");

    h.note("n2", json!({"type": 1, "status": 0, "title": "Two"}));
    notes::sync(&h.st).await.unwrap();
    assert_eq!(notes::held(&h.st.store).await.unwrap(), (1, 1), "moved to the notes app's trash");
}

#[tokio::test]
async fn an_outage_keeps_the_count_and_is_recorded() {
    let h = setup().await;
    h.note("n1", notebook("One"));
    notes::tick(&h.st).await;
    assert_eq!(h.st.notes.last(), Some(Read::Ok));
    h.gw.set_fail(true);
    notes::tick(&h.st).await;
    assert!(matches!(h.st.notes.last(), Some(Read::Failed(_))));
    assert_eq!(notes::held(&h.st.store).await.unwrap(), (1, 0));
    let row = h.notes_row().await;
    assert!(row.contains("oc-status--warning"), "{row}");
    assert!(row.contains("Sync Gateway") && row.contains("1 notebook on libreboox at the last count"), "{row}");
}

#[tokio::test]
async fn companion_count_needs_its_token_and_a_plausible_body() {
    let h = setup().await;
    let body = json!({"notebooks": 6, "folders": 1, "measuredAt": 1_800_000_000_000_i64});
    assert_eq!(h.report("nope", body.clone()).await, StatusCode::UNAUTHORIZED);
    let tok = h.enroll("3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b", "Go 10.3").await;
    assert_eq!(
        h.json(Method::GET, "/api/v1/companion/notes", Some(&tok), None).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(h.report(&tok, json!({"notebooks": -1, "folders": 0, "measuredAt": 1})).await, StatusCode::BAD_REQUEST);
    assert_eq!(h.report(&tok, json!({"notebooks": "six"})).await, StatusCode::BAD_REQUEST);
    assert_eq!(h.report(&tok, body).await, StatusCode::NO_CONTENT);
    let t = notes::tablets(&h.st.store).await.unwrap();
    assert_eq!(t.len(), 1);
    assert_eq!((t[0].model.as_str(), t[0].notebooks, t[0].folders, t[0].at), ("Go 10.3", Some(6), Some(1), NOW));
    // The notes app could not be read: the counts are null, and the overview says unknown.
    assert_eq!(
        h.report(&tok, json!({"notebooks": null, "folders": null, "measuredAt": 1})).await,
        StatusCode::NO_CONTENT
    );
    let row = h.notes_row().await;
    assert!(row.contains("tablet &#34;Go 10.3&#34;: notebooks unknown"), "{row}");
}

#[tokio::test]
async fn overview_compares_and_warns_only_after_an_hour_behind() {
    let h = setup().await;
    assert!(h.notes_row().await.contains("0 notebooks on libreboox"));
    h.note("n1", notebook("One"));
    h.note("n2", notebook("Two"));
    notes::tick(&h.st).await;
    let tok = h.enroll("3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b", "Go 10.3").await;

    assert_eq!(h.report(&tok, json!({"notebooks": 2, "folders": 0, "measuredAt": 1})).await, StatusCode::NO_CONTENT);
    let row = h.notes_row().await;
    assert!(row.contains("2 notebooks on libreboox · tablet &#34;Go 10.3&#34;: 2 notebooks (as of "), "{row}");
    assert!(!row.contains("oc-status--warning"), "{row}");

    // The tablet has a third notebook that has not synced: fine for an hour, then a warning.
    assert_eq!(h.report(&tok, json!({"notebooks": 3, "folders": 0, "measuredAt": 2})).await, StatusCode::NO_CONTENT);
    assert!(!h.notes_row().await.contains("not all notes have synced yet"));
    h.now.store(NOW + 1800, Ordering::SeqCst);
    // A later report while still behind keeps when it began.
    assert_eq!(h.report(&tok, json!({"notebooks": 3, "folders": 0, "measuredAt": 3})).await, StatusCode::NO_CONTENT);
    h.now.store(NOW + 3600, Ordering::SeqCst);
    let row = h.notes_row().await;
    assert!(row.contains("oc-status--warning") && row.contains("not all notes have synced yet"), "{row}");

    // Once it arrives, the warning goes.
    h.note("n3", notebook("Three"));
    notes::tick(&h.st).await;
    let row = h.notes_row().await;
    assert!(row.contains("3 notebooks on libreboox") && !row.contains("not all notes"), "{row}");
    assert!(notes::tablets(&h.st.store).await.unwrap()[0].ahead_since.is_none());
}

#[tokio::test]
async fn notes_files_show_their_size() {
    let h = setup().await;
    let key = format!("{}/note/pb/abc.pb", h.st.store.uid());
    let tmp = libreboox::boox::oss::tmp_path(&h.st);
    std::fs::write(&tmp, vec![0u8; 3 * 1024 * 1024]).unwrap();
    libreboox::boox::oss::store_own_file(&h.st, &key, &tmp, "application/octet-stream").await.unwrap();
    assert_eq!(notes::stored_bytes(&h.st.store).await.unwrap(), 3 * 1024 * 1024);
    assert!(h.notes_row().await.contains("0 notebooks on libreboox (3.0 MiB)"));
}
