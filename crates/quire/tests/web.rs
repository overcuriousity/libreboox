//! The owner's web UI: devices, the request record, status. Signed in as `owner` with the first-run
//! password, through the finished app (BOOX dispatch included).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use quire::app::{AppState, build};
use quire::store::Store;
use serde_json::{Value, json};
use tower::ServiceExt;

use fake::FakeGateway;

const HOST: &str = "quire.test";
const ORIGIN: &str = "https://quire.test";
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";

struct Harness {
    app: axum::Router,
    store: Store,
    now: Arc<AtomicI64>,
    cookie: String,
}

fn closed_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    format!("http://{addr}")
}

/// Signed in as the owner unless `signed_in` is false; Sync Gateway's admin API at `admin`.
async fn harness(dir: &std::path::Path, admin: &str, signed_in: bool) -> Harness {
    let path = dir.join("quire.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{admin}\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg = quire::config::load(&path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let now = Arc::new(AtomicI64::new(1_800_000_000));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let store = st.store.clone();
    let password = quire::web::ensure_owner(store.pool()).await.unwrap().expect("first start creates the owner");
    let app = build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness { app, store, now, cookie: String::new() };
    if signed_in {
        let form = format!("username=owner&password={}&next=/", urlencode(&password));
        let res = h.post("/auth/sign-in", &form).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        h.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    }
    h
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

impl Harness {
    fn req(&self, method: Method, uri: &str) -> axum::http::request::Builder {
        let mut b = Request::builder().method(method.clone()).uri(uri).header(header::HOST, HOST);
        if !self.cookie.is_empty() {
            b = b.header(header::COOKIE, &self.cookie);
        }
        if method != Method::GET {
            b = b.header(header::ORIGIN, ORIGIN);
        }
        b
    }

    async fn send(&self, r: Request<Body>) -> Response {
        self.app.clone().oneshot(r).await.unwrap()
    }

    async fn get(&self, uri: &str) -> Response {
        self.send(self.req(Method::GET, uri).header(header::ACCEPT, "text/html").body(Body::empty()).unwrap()).await
    }

    async fn post(&self, uri: &str, form: &str) -> Response {
        let r = self
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("hx-request", "true")
            .body(Body::from(form.to_owned()))
            .unwrap();
        self.send(r).await
    }

    /// The page's HTML, after checking it is a 200 that passes `oc-check`.
    async fn page(&self, uri: &str) -> String {
        let res = self.get(uri).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{uri}: {findings:?}");
        html
    }

    async fn json(&self, method: Method, uri: &str, bearer: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = Request::builder().method(method).uri(uri).header(header::HOST, HOST);
        if let Some(b) = bearer {
            r = r.header(header::AUTHORIZATION, format!("Bearer {b}"));
        }
        let res = self.send(r.body(body.map_or_else(Body::empty, |v| Body::from(v.to_string()))).unwrap()).await;
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Enrolls a device through the companion API: its id and companion token.
    async fn enroll(&self) -> (String, Value) {
        let code = self.store.issue_enrollment_code().await.unwrap();
        let body = json!({"code": code, "installationId": INSTALL, "nativeDeviceId": "serial-1", "model": "Go 10.3"});
        let (s, p) = self.json(Method::POST, "/api/v1/companion/enroll", None, Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{p}");
        (p["deviceId"].as_str().unwrap().to_owned(), p)
    }
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

/// The enrollment code inside a fragment: the value of its copy button.
fn shown_code(html: &str) -> String {
    let start = html.find("data-oc-copy=\"").expect("a copy button") + "data-oc-copy=\"".len();
    html[start..start + html[start..].find('"').unwrap()].to_owned()
}

#[tokio::test]
async fn first_start_creates_the_owner_once() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), false).await;
    assert!(quire::web::ensure_owner(h.store.pool()).await.unwrap().is_none());
    let user = oc_kit::identity::users::by_username(h.store.pool(), "owner").await.unwrap().unwrap();
    assert!(user.is_admin);
}

#[tokio::test]
async fn pages_require_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), false).await;
    for uri in ["/", "/devices", "/requests", "/status", "/account"] {
        let res = h.get(uri).await;
        assert!(res.status().is_redirection(), "{uri}: {}", res.status());
        let to = res.headers()[header::LOCATION].to_str().unwrap();
        assert!(to.starts_with("/auth/sign-in"), "{uri}: {to}");
    }
    for uri in ["/devices/code", "/devices/abc/revoke", "/devices/abc/restore"] {
        let res = h.post(uri, "").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    let codes = sqlx::query_scalar!("SELECT COUNT(*) FROM enrollment").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(codes, 0);
}

#[tokio::test]
async fn every_page_renders_under_the_everyday_profile_with_a_labelled_tab_bar() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let res = h.get("/").await;
    assert_eq!(res.headers()[header::LOCATION], "/devices");
    for uri in ["/devices", "/requests", "/status", "/account"] {
        let html = h.page(uri).await;
        assert!(html.contains("oc-app--everyday"), "{uri}");
        assert!(html.contains("class=\"oc-tabbar\""), "{uri}");
        for label in ["Devices", "Requests", "Status"] {
            assert!(html.contains(&format!("<span>{label}</span>")), "{uri}: {label}");
        }
        assert!(html.contains(&format!("href=\"{uri}\" aria-current=\"page\"")), "{uri}");
    }
}

#[tokio::test]
async fn enroll_code_shown_once() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/devices").await;
    assert!(page.contains("hx-post=\"/devices/code\""), "{page}");
    let res = h.post("/devices/code", "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    let fragment = text(res).await;
    assert!(fragment.contains("Shown once") && fragment.contains("10 minutes"), "{fragment}");
    let code = shown_code(&fragment);
    assert_eq!(code.len(), 8, "{code}");
    // Stored only as its hash; never on a page again.
    let stored: Vec<String> =
        sqlx::query_scalar!(r#"SELECT code_hash AS "h!" FROM enrollment"#).fetch_all(h.store.pool()).await.unwrap();
    assert_eq!(stored, vec![quire::store::token_hash(&code)]);
    assert!(!h.page("/devices").await.contains(&code));
    // And it enrolls.
    let body = json!({"code": code, "installationId": INSTALL, "nativeDeviceId": "s", "model": "Go 10.3"});
    assert_eq!(h.json(Method::POST, "/api/v1/companion/enroll", None, Some(body)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn devices_page_lists_model_account_and_last_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    assert!(h.page("/devices").await.contains("No devices yet."));
    let (_, p) = h.enroll().await;
    let account = p["account"]["account"].as_str().unwrap().to_owned();
    let page = h.page("/devices").await;
    assert!(page.contains("Go 10.3") && page.contains(&account), "{page}");
    assert!(page.contains("Never"), "no sign-in yet: {page}");
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", &account)
        .append_pair("code", p["account"]["code"].as_str().unwrap())
        .finish();
    let r = Request::post("/api/1/users/signin")
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("DeviceUniqueId", "AA:BB")
        .body(Body::from(form))
        .unwrap();
    assert_eq!(h.send(r).await.status(), StatusCode::OK);
    let page = h.page("/devices").await;
    // 1_800_000_000 is 2027-01-15 08:00 UTC.
    assert!(page.contains("2027-01-15 08:00"), "{page}");
    assert!(page.contains("Active"), "{page}");
}

#[tokio::test]
async fn revoke_then_undo_restores_device() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url, true).await;
    let (id, p) = h.enroll().await;
    let companion = p["companionToken"].as_str().unwrap().to_owned();

    let res = h.post(&format!("/devices/{id}/revoke"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("Revoked") && html.contains("Undo"), "{html}");
    assert!(html.contains(&format!("hx-post=\"/devices/{id}/restore\"")), "{html}");
    assert!(html.contains("data-oc-autohide"), "{html}");
    assert!(h.store.list_devices().await.unwrap()[0].revoked);
    // Revoked at once: the companion token no longer works, and the Gateway sessions were ended
    // by the same code path the companion's own revoke uses.
    let (s, _) = h.json(Method::GET, "/api/v1/companion/status", Some(&companion), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // The owner's revoke ends the Gateway sessions in the background.
    let principal = quire::gateway::principal(&id);
    let ended = format!("DELETE /neocloud/_user/{principal}/_session");
    for _ in 0..100 {
        if fake.calls().contains(&ended) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(fake.calls().contains(&ended), "{:?}", fake.calls());
    assert!(h.page("/devices").await.contains("Revoked"));

    h.now.fetch_add(9, Ordering::SeqCst);
    let res = h.post(&format!("/devices/{id}/restore"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(!h.store.list_devices().await.unwrap()[0].revoked);
    let (s, _) = h.json(Method::GET, "/api/v1/companion/status", Some(&companion), None).await;
    assert_eq!(s, StatusCode::OK);

    // Undo is offered for 10 s only.
    assert_eq!(h.post(&format!("/devices/{id}/revoke"), "").await.status(), StatusCode::OK);
    h.now.fetch_add(11, Ordering::SeqCst);
    let res = h.post(&format!("/devices/{id}/restore"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(text(res).await.contains("Undo is no longer possible"));
    assert!(h.store.list_devices().await.unwrap()[0].revoked);

    // Revoking a revoked device changes nothing and offers no Undo.
    let res = h.post(&format!("/devices/{id}/revoke"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("Already revoked.") && !html.contains("/restore"), "{html}");
    assert_eq!(h.post(&format!("/devices/{id}/restore"), "").await.status(), StatusCode::OK);
    assert!(h.store.list_devices().await.unwrap()[0].revoked);

    assert_eq!(h.post("/devices/nope/revoke", "").await.status(), StatusCode::NOT_FOUND);
}

/// The companion's own revoke (the owner's phone app, "Return").
async fn companion_revoke(h: &Harness, token: &str) {
    let (s, _) = h.json(Method::POST, "/api/v1/companion/revoke", Some(token), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn undo_never_reverses_a_companion_revoke_after_an_owner_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let (id, p) = h.enroll().await;
    companion_revoke(&h, p["companionToken"].as_str().unwrap()).await;
    h.now.fetch_add(11, Ordering::SeqCst);
    let res = h.post(&format!("/devices/{id}/revoke"), "").await;
    assert!(!text(res).await.contains("/restore"));
    let res = h.post(&format!("/devices/{id}/restore"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(h.store.list_devices().await.unwrap()[0].revoked);
}

#[tokio::test]
async fn undo_never_reverses_a_companion_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let (id, p) = h.enroll().await;
    companion_revoke(&h, p["companionToken"].as_str().unwrap()).await;
    h.now.fetch_add(2, Ordering::SeqCst);
    let res = h.post(&format!("/devices/{id}/restore"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(text(res).await.contains("Undo is no longer possible"));
    assert!(h.store.list_devices().await.unwrap()[0].revoked);
}

#[tokio::test]
async fn restoring_an_active_device_just_shows_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let (id, _) = h.enroll().await;
    let res = h.post(&format!("/devices/{id}/restore"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("id=\"device-list\"") && !html.contains("oc-notice"), "{html}");
    assert!(!h.store.list_devices().await.unwrap()[0].revoked);
}

async fn insert_row(store: &Store, method: &str, template: &str, category: &str, count: i64, last_seen: i64) {
    sqlx::query!(
        "INSERT INTO unknown_request (method, template, category, count, first_seen, last_seen) VALUES (?, ?, ?, ?, ?, ?)",
        method,
        template,
        category,
        count,
        last_seen,
        last_seen
    )
    .execute(store.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn requests_table_lists_recorded_rows() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    assert!(h.page("/requests").await.contains("Nothing recorded yet."));
    // One recorded through the app, the rest with chosen times.
    let r = h.req(Method::GET, "/api/1/apks/12345678").body(Body::empty()).unwrap();
    assert_eq!(h.send(r).await.status(), StatusCode::NOT_FOUND);
    insert_row(&h.store, "POST", "/api/1/statistics/update", "telemetry", 7, 1_000).await;
    insert_row(&h.store, "GET", "/<script>", "unknown", 2, 3_000).await;
    insert_row(&h.store, "GET", "/old", "unknown", 1, 2_000).await;

    let page = h.page("/requests").await;
    let at = |s: &str| page.find(s).unwrap_or_else(|| panic!("{s} missing: {page}"));
    // Newest first; the one recorded now is the newest.
    assert!(at("/api/1/apks/{id}") < at("/&#60;script&#62;"));
    assert!(at("/&#60;script&#62;") < at("/old"));
    assert!(at("/old") < at("/api/1/statistics/update"));
    assert!(!page.contains("<script>"));

    let refused = h.page("/requests?category=refused").await;
    assert!(refused.contains("/api/1/apks/{id}"));
    assert!(!refused.contains("/old") && !refused.contains("/api/1/statistics/update"));
    assert!(refused.contains("href=\"/requests?category=refused\" aria-current=\"page\""), "{refused}");
    let telemetry = h.page("/requests?category=telemetry").await;
    assert!(telemetry.contains("/api/1/statistics/update") && !telemetry.contains("/old"));
    let unknown = h.page("/requests?category=unknown").await;
    assert!(unknown.contains("/old") && !unknown.contains("/api/1/apks/{id}"));
}

#[tokio::test]
async fn requests_table_shows_at_most_500_rows() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for i in 0..501 {
        insert_row(&h.store, "GET", &format!("/p{i:03}"), "unknown", 1, i64::from(i)).await;
    }
    let page = h.page("/requests").await;
    assert!(page.contains("Newest 500 of 501."), "{page}");
    assert!(page.contains("/p500") && !page.contains("/p000<"), "oldest row dropped");
}

#[tokio::test]
async fn status_shows_gateway_down() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/status").await;
    let gateway = section(&page, "Gateway admin");
    assert!(gateway.contains("oc-status--danger") && gateway.contains(">No<"), "{gateway}");
    let db = section(&page, "Database configured");
    assert!(db.contains("oc-status--danger") && db.contains(">No<"), "{db}");
    assert!(section(&page, "Stored objects").contains(">0<"), "{page}");
}

#[tokio::test]
async fn status_shows_gateway_up_and_blob_totals() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url, true).await;
    for (key, size) in [("a", 1_000_i64), ("b", 2_500_000)] {
        sqlx::query!("INSERT INTO blob (key, size) VALUES (?, ?)", key, size).execute(h.store.pool()).await.unwrap();
    }
    let page = h.page("/status").await;
    let gateway = section(&page, "Gateway admin");
    assert!(gateway.contains("oc-status--success") && gateway.contains(">Yes<"), "{gateway}");
    let db = section(&page, "Database configured");
    assert!(db.contains("oc-status--success") && db.contains(">Yes<"), "{db}");
    assert!(section(&page, "Stored objects").contains(">2<"), "{page}");
    assert!(section(&page, "Stored bytes").contains("2.4 MiB"), "{page}");

    fake.state.lock().unwrap().sync = "function(doc){}".into();
    let db = section(&h.page("/status").await, "Database configured").to_owned();
    assert!(db.contains(">No<"), "{db}");
}

#[tokio::test]
async fn status_never_waits_more_than_3_s_for_the_gateway() {
    // Accepts connections but never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin = format!("http://{}", silent.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &admin, true).await;
    let started = Instant::now();
    let page = tokio::time::timeout(Duration::from_secs(6), h.page("/status")).await.expect("page hangs");
    assert!(started.elapsed() < Duration::from_millis(4_000), "{:?}", started.elapsed());
    assert!(section(&page, "Gateway admin").contains(">No<"));
    drop(silent);
}

/// The facts row labelled `label`: from its `<dt>` to the next `<dt>`.
fn section<'a>(page: &'a str, label: &str) -> &'a str {
    let start = page.find(&format!("<dt>{label}</dt>")).unwrap_or_else(|| panic!("{label} missing: {page}"));
    let rest = &page[start + 4..];
    &page[start..start + 4 + rest.find("<dt>").unwrap_or(rest.len())]
}

/// Carry from A3: the owner routes are merged before the BOOX dispatch layer, so the tablet's
/// routes still win on the finished app.
#[tokio::test]
async fn boox_routes_still_answer_after_the_owner_routes() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let r = Request::get("/api/1/apks").header(header::HOST, HOST).body(Body::empty()).unwrap();
    let res = h.send(r).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_str(&text(res).await).unwrap();
    assert_eq!(body, json!({"code": -1, "result_code": -1, "error": "Not Found"}));
    // OSS on `/`, even with the owner's session cookie, is the BOOX side's.
    let r = h.req(Method::GET, "/").header(header::AUTHORIZATION, "OSS a:b").body(Body::empty()).unwrap();
    let res = h.send(r).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(res.headers()["x-oss-request-id"], "quire");
}
