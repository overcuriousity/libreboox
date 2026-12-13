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
use libreboox::app::{AppState, build};
use libreboox::store::Store;
use serde_json::{Value, json};
use tower::ServiceExt;

use fake::FakeGateway;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";

struct Harness {
    app: axum::Router,
    store: Store,
    settings: libreboox::settings::Settings,
    library: libreboox::library::Mirror,
    now: Arc<AtomicI64>,
    cookie: String,
    /// The first-run password.
    password: String,
}

/// A WebDAV address on a closed loopback port: every request is refused at once, so no test
/// reaches outside the machine. Each call gives another address (the counter), so two accounts
/// are never the same one.
fn dav_down() -> String {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}/remote.php/dav/files/ann{n}/", closed_port())
}

fn closed_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    format!("http://{addr}")
}

/// Signed in as the owner unless `signed_in` is false; Sync Gateway's admin API at `admin`.
async fn harness(dir: &std::path::Path, admin: &str, signed_in: bool) -> Harness {
    harness_with(dir, admin, signed_in, |_| {}).await
}

/// As [`harness`], with a chance to adjust the state before the app is built.
async fn harness_with(
    dir: &std::path::Path,
    admin: &str,
    signed_in: bool,
    tweak: impl FnOnce(&mut AppState),
) -> Harness {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{admin}\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg = libreboox::config::load(&path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let now = Arc::new(AtomicI64::new(1_800_000_000));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    tweak(&mut st);
    let store = st.store.clone();
    let settings = st.settings.clone();
    let library = st.library.clone();
    let password = libreboox::web::ensure_owner(store.pool()).await.unwrap().expect("first start creates the owner");
    let app = build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness { app, store, settings, library, now, cookie: String::new(), password };
    if signed_in {
        h.cookie = h.sign_in("owner", &h.password.clone()).await.expect("the first-run sign-in works");
    }
    h
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

impl Harness {
    /// Signs in with a password: the new session's cookie, or `None` when refused.
    async fn sign_in(&self, user: &str, password: &str) -> Option<String> {
        let form = format!("username={}&password={}&next=/", urlencode(user), urlencode(password));
        let r = Request::builder()
            .method(Method::POST)
            .uri("/auth/sign-in")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap();
        let res = self.send(r).await;
        (res.status() == StatusCode::SEE_OTHER)
            .then(|| res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned())
    }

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
    assert!(libreboox::web::ensure_owner(h.store.pool()).await.unwrap().is_none());
    let user = oc_kit::identity::users::by_username(h.store.pool(), "owner").await.unwrap().unwrap();
    assert!(user.is_admin);
}

#[tokio::test]
async fn pages_require_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), false).await;
    for uri in ["/", "/devices", "/requests", "/status", "/account", "/integrations"] {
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
    // Sign-in lands on Integrations, the first tab; the logo points there too.
    let res = h.get("/").await;
    assert_eq!(res.headers()[header::LOCATION], "/integrations");
    const ORDER: [&str; 5] = ["Integrations", "Devices", "Requests", "Status", "Account"];
    for uri in ["/devices", "/requests", "/status", "/account", "/integrations"] {
        let html = h.page(uri).await;
        assert!(html.contains("oc-app--everyday"), "{uri}");
        assert!(html.contains("class=\"oc-tabbar\""), "{uri}");
        assert!(html.contains("class=\"oc-topbar__logo\" href=\"/integrations\""), "{uri}");
        for bar in ["class=\"oc-topnav\"", "class=\"oc-tabbar\""] {
            let nav = &html[html.find(bar).unwrap()..];
            let nav = &nav[..nav.find("</nav>").unwrap()];
            let at: Vec<usize> = ORDER
                .iter()
                .map(|l| nav.find(&format!("<span>{l}</span>")).unwrap_or_else(|| panic!("{uri}: {l}")))
                .collect();
            assert!(at.windows(2).all(|w| w[0] < w[1]), "{uri} {bar}: {nav}");
        }
        assert!(html.contains(&format!("href=\"{uri}\" aria-current=\"page\"")), "{uri}");
    }
}

#[tokio::test]
async fn devices_page_leads_with_set_up_tablet_and_keeps_the_enrollment_code_quiet() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/devices").await;
    assert_eq!(page.matches("oc-btn--primary").count(), 1, "one primary: {page}");
    assert!(
        page.contains("<form method=\"get\" action=\"/setup\"><button type=\"submit\" class=\"oc-btn oc-btn--primary\">Set up tablet</button></form>"),
        "{page}"
    );
    assert!(page.contains("<button type=\"button\" class=\"oc-btn\" hx-post=\"/devices/code\""), "{page}");
    assert!(page.find("Set up tablet</button>").unwrap() < page.find("New enrollment code").unwrap(), "{page}");
}

#[tokio::test]
async fn integrations_links_the_block_list() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations").await;
    assert!(page.contains("To block BOOX hosts"), "{page}");
    assert!(page.contains("href=\"/blocklist.txt\"") && page.contains("href=\"/blocklist-hosts.txt\""), "{page}");
}

/// libreboox has one owner: no OIDC sign-in, no OAuth resource metadata.
#[tokio::test]
async fn there_is_no_oidc() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), false).await;
    let res = h.get("/auth/sign-in").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(!html.contains("oidc") && !html.contains("SSO"), "{html}");
    for uri in ["/auth/oidc/start", "/auth/oidc/callback", "/.well-known/oauth-protected-resource"] {
        assert_eq!(h.get(uri).await.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn account_changes_the_username_with_the_current_password() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/account").await;
    assert!(page.contains("action=\"/account/name\"") && page.contains("action=\"/account/password\""), "{page}");
    assert!(page.contains("value=\"owner\""), "{page}");
    // A wrong current password changes nothing.
    let res = h.post("/account/name", "username=alice&current=wrong-password").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("The current password is wrong."), "{html}");
    assert!(oc_kit::identity::users::by_username(h.store.pool(), "owner").await.unwrap().is_some());
    // A name with a space is refused.
    let form = format!("username=a+b&current={}", urlencode(&h.password));
    let html = text(h.post("/account/name", &form).await).await;
    assert!(html.contains("Use letters a-z, digits"), "{html}");
    // Non-ASCII letters too.
    let form = format!("username=%C3%B6wner&current={}", urlencode(&h.password));
    let html = text(h.post("/account/name", &form).await).await;
    assert!(html.contains("Use letters a-z, digits"), "{html}");
    // A refused rename leaves the name as it was.
    assert!(oc_kit::identity::users::by_username(h.store.pool(), "owner").await.unwrap().is_some());
    // The right one renames the account; sign-in then takes the new name only.
    let form = format!("username=+alice+&current={}", urlencode(&h.password));
    let res = h.post("/account/name", &form).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[header::LOCATION], "/account?changed=name");
    let page = h.page("/account?changed=name").await;
    assert!(page.contains("Username changed.") && page.contains("value=\"alice\""), "{page}");
    assert!(page.contains(">alice</a>"), "the top bar shows the new name: {page}");
    assert!(h.sign_in("owner", &h.password).await.is_none());
    assert!(h.sign_in("alice", &h.password).await.is_some());
    // The CLI reset prints the current name.
    let (name, _) = libreboox::web::reset_owner_password(h.store.pool()).await.unwrap();
    assert_eq!(name, "alice");
}

#[tokio::test]
async fn a_taken_username_is_an_inline_error() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let now = time::OffsetDateTime::now_utc();
    oc_kit::identity::users::create(h.store.pool(), "taken", "Taken", false, None, now).await.unwrap();
    let form = format!("username=taken&current={}", urlencode(&h.password));
    let res = h.post("/account/name", &form).await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("That username is taken."), "{html}");
    assert!(h.sign_in("owner", &h.password).await.is_some(), "the name is unchanged");
}

#[tokio::test]
async fn account_changes_are_rate_limited() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for (uri, form) in
        [("/account/name", "username=x&current=wrong"), ("/account/password", "current=wrong&new=a&repeat=a")]
    {
        let mut codes = Vec::new();
        for _ in 0..8 {
            codes.push(h.post(uri, form).await.status());
        }
        assert_eq!(codes[0], StatusCode::OK, "{uri}");
        assert!(codes.contains(&StatusCode::TOO_MANY_REQUESTS), "{uri}: {codes:?}");
    }
}

#[tokio::test]
async fn account_changes_the_password_and_signs_out_other_browsers() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = harness(dir.path(), &closed_port(), true).await;
    let other = h.sign_in("owner", &h.password.clone()).await.unwrap();
    let file = dir.path().join("data").join(libreboox::web::INITIAL_PASSWORD_FILE);
    std::fs::write(&file, format!("{}\n", h.password)).unwrap();
    let new = "correct horse battery";
    // Wrong current password, too short, or not repeated: nothing changes.
    for (form, says) in [
        (format!("current=wrong&new={0}&repeat={0}", urlencode(new)), "The current password is wrong."),
        (format!("current={}&new=short&repeat=short", urlencode(&h.password)), "Use at least 12 characters."),
        (format!("current={}&new={}&repeat=other+password+1", urlencode(&h.password), urlencode(new)), "differ"),
    ] {
        let res = h.post("/account/password", &form).await;
        assert_eq!(res.status(), StatusCode::OK, "{form}");
        let html = text(res).await;
        assert!(html.contains(says), "{says}: {html}");
    }
    assert!(file.exists());
    assert!(h.sign_in("owner", &h.password.clone()).await.is_some());
    let other_res = h.send(
        Request::get("/devices")
            .header(header::HOST, HOST)
            .header(header::ACCEPT, "text/html")
            .header(header::COOKIE, &other)
            .body(Body::empty())
            .unwrap(),
    );
    assert_eq!(other_res.await.status(), StatusCode::OK, "still signed in before the change");

    let form = format!("current={}&new={1}&repeat={1}", urlencode(&h.password), urlencode(new));
    let res = h.post("/account/password", &form).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[header::LOCATION], "/account?changed=password");
    assert!(!file.exists(), "the first-password file goes with its password");
    // This browser stays signed in; every other one is signed out.
    assert!(h.page("/account?changed=password").await.contains("Password changed."));
    let res = h
        .send(
            Request::get("/devices")
                .header(header::HOST, HOST)
                .header(header::ACCEPT, "text/html")
                .header(header::COOKIE, &other)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert!(res.status().is_redirection(), "{}", res.status());
    assert!(h.sign_in("owner", &h.password.clone()).await.is_none(), "the old password is gone");
    h.password = new.to_owned();
    assert!(h.sign_in("owner", new).await.is_some());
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
    assert_eq!(stored, vec![libreboox::store::token_hash(&code)]);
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
    let principal = libreboox::gateway::principal(&id);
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
    assert!(gateway.contains("oc-status--danger") && gateway.contains(">No.<"), "{gateway}");
    let db = section(&page, "Database configured");
    assert!(db.contains("oc-status--danger") && db.contains(">No.<"), "{db}");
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
    assert!(db.contains(">No.<"), "{db}");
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
    assert!(section(&page, "Gateway admin").contains(">No.<"));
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
    assert_eq!(res.headers()["x-oss-request-id"], "libreboox");
}

// ---- Integrations ----

const APP_PASSWORD: &str = "Zq7:Wörter-9xPLv";

/// A fake WebDAV server: every request needs `ann` / [`APP_PASSWORD`] (else 401); PROPFIND on
/// `Templates/` lists two templates, a text file and a folder.
async fn fake_nextcloud() -> String {
    use axum::extract::Request as Req;
    use axum::response::IntoResponse;
    use base64::Engine;
    const ROOT: &str = "/remote.php/dav/files/ann/";
    async fn handle(req: Req) -> Response {
        let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("ann:{APP_PASSWORD}")));
        if req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let r = |href: &str, props: &str| {
            format!(
                "<d:response><d:href>{ROOT}{href}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            )
        };
        let file = "<d:resourcetype/><d:getcontentlength>3</d:getcontentlength>";
        let dir = "<d:resourcetype><d:collection/></d:resourcetype>";
        let body = [
            r("Templates/", dir),
            r("Templates/Lined.pdf", file),
            r("Templates/Grid.PNG", file),
            r("Templates/readme.txt", file),
            r("Templates/Old/", dir),
        ]
        .concat();
        let xml = format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{body}</d:multistatus>"#);
        (StatusCode::MULTI_STATUS, xml).into_response()
    }
    let app = axum::Router::new().fallback(handle);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}{ROOT}")
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

impl Harness {
    /// Adds a WebDAV account through the page; its id.
    async fn add_account(&self, label: &str, url: &str, password: &str) -> String {
        let res = self
            .post(
                "/integrations/library/picker/account",
                &form(&[("label", label), ("url", url), ("user", "ann"), ("password", password)]),
            )
            .await;
        assert_eq!(res.status(), StatusCode::OK);
        // The whole section comes back, the picker open at the new account.
        assert_eq!(res.headers()["hx-retarget"], "#integrations");
        let html = text(res).await;
        assert!(html.contains(label), "{html}");
        let accounts = self.settings.current().nextcloud.clone();
        accounts.iter().find(|a| a.label == label).expect("account stored").id.clone()
    }

    /// Lists one folder through the picker's batch route (row 0 ticked); the response fragment.
    async fn add_dir(&self, account: &str, path: &str, subfolders: bool) -> String {
        let mut pairs = vec![("account", account), ("path[]", path), ("mode[]", "read_only"), ("pick[]", "0")];
        if subfolders {
            pairs.push(("subfolders[]", "0"));
        }
        self.fragment("/integrations/library/dirs/batch", &form(&pairs)).await
    }

    async fn fragment(&self, uri: &str, form: &str) -> String {
        let res = self.post(uri, form).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{uri}: {findings:?}");
        html
    }
}

#[tokio::test]
async fn integrations_requires_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), false).await;
    let res = h.get("/integrations").await;
    assert!(res.status().is_redirection());
    assert!(res.headers()[header::LOCATION].to_str().unwrap().starts_with("/auth/sign-in"));
    for uri in [
        "/integrations/library/picker/account",
        "/integrations/webdav/x/test",
        "/integrations/webdav/password",
        "/integrations/webdav/x/remove",
        "/integrations/webdav/x/restore",
        "/integrations/templates",
        "/integrations/templates/test",
        "/integrations/tablet",
    ] {
        let res = h.post(uri, "label=a&url=http%3A%2F%2Fx%2F&user=u&password=p&ntp=x").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    assert!(h.settings.current().nextcloud.is_empty());
    assert_eq!(h.settings.current().ntp_override, None);
}

#[tokio::test]
async fn added_account_password_is_never_rendered() {
    let url = fake_nextcloud().await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let empty = h.page("/integrations").await;
    assert!(empty.contains("type=\"password\"") && empty.contains("autocomplete=\"new-password\""), "{empty}");

    let res = h
        .post(
            "/integrations/library/picker/account",
            &form(&[("label", "Home"), ("url", &url), ("user", "ann"), ("password", APP_PASSWORD)]),
        )
        .await;
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    let mut seen = vec![text(res).await];
    let id = h.settings.current().nextcloud[0].id.clone();
    assert_eq!(h.store.secret(&libreboox::webdav::secret_id(&id)).await.unwrap().as_deref(), Some(APP_PASSWORD));
    // The account carries no password; the settings row neither.
    let rows: Vec<String> =
        sqlx::query_scalar!(r#"SELECT value AS "v!" FROM setting"#).fetch_all(h.store.pool()).await.unwrap();
    assert!(rows.iter().all(|r| !r.contains(APP_PASSWORD)), "{rows:?}");

    seen.push(h.page("/integrations").await);
    seen.push(h.fragment(&format!("/integrations/webdav/{id}/test"), "").await);
    seen.push(h.fragment("/integrations/webdav/password", &form(&[("id", &id), ("password", APP_PASSWORD)])).await);
    seen.push(
        h.fragment(
            "/integrations/templates/test",
            &form(&[("source", "webdav"), ("account", &id), ("dir", "Templates")]),
        )
        .await,
    );
    seen.push(h.page("/integrations").await);
    // A failed add (bad address) does not echo the password it was given either.
    seen.push(
        h.fragment(
            "/integrations/library/picker/account",
            &form(&[("label", "B"), ("url", "ftp://x/"), ("user", "u"), ("password", "other-Secret-77")]),
        )
        .await,
    );
    let page = &seen[1];
    assert!(page.contains("Home") && page.contains("ann"), "{page}");
    assert!(seen[2].contains("Working"), "{}", seen[2]);
    assert!(seen[4].contains("2 templates"), "{}", seen[4]);
    for html in &seen {
        assert!(!html.contains(APP_PASSWORD) && !html.contains("Zq7"), "{html}");
        assert!(!html.contains("other-Secret-77"), "{html}");
    }
}

#[tokio::test]
async fn test_button_shows_failing_with_reason() {
    let url = fake_nextcloud().await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let wrong = "wrong:Pässword-42";
    let id = h.add_account("Office", &url, wrong).await;
    assert!(h.page("/integrations").await.contains("Not tested"));

    let html = h.fragment(&format!("/integrations/webdav/{id}/test"), "").await;
    assert!(html.contains("Failing"), "{html}");
    assert!(html.contains("The WebDAV server refused the user name or password."), "{html}");
    assert!(html.contains("2027-01-15 08:00"), "time of the failure: {html}");
    assert!(html.contains("oc-status--danger"), "{html}");
    assert!(!html.contains(wrong) && !html.contains("Pässword"), "{html}");
    // The state survives a reload.
    let page = h.page("/integrations").await;
    assert!(page.contains("Failing") && page.contains("refused the user name"), "{page}");

    // Replacing the password resets the state; a new test then works.
    let html = h.fragment("/integrations/webdav/password", &form(&[("id", &id), ("password", APP_PASSWORD)])).await;
    assert!(html.contains("Not tested"), "{html}");
    let html = h.fragment(&format!("/integrations/webdav/{id}/test"), "").await;
    assert!(html.contains("Working") && !html.contains("Failing"), "{html}");

    // Unreachable: a clear reason too.
    let dead = h.add_account("Dead", &format!("{}/remote.php/dav/files/ann/", closed_port()), APP_PASSWORD).await;
    let html = h.fragment(&format!("/integrations/webdav/{dead}/test"), "").await;
    assert!(html.contains("The WebDAV server could not be reached."), "{html}");
    assert_eq!(h.post("/integrations/webdav/nope/test", "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn remove_then_undo_keeps_secret() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), &closed_port(), true, |st| {
        st.accounts = libreboox::web::Accounts::new(Duration::from_millis(400));
    })
    .await;
    let id = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let secret = libreboox::webdav::secret_id(&id);

    let html = h.fragment(&format!("/integrations/webdav/{id}/remove"), "").await;
    assert!(html.contains("Removed &#39;Home&#39;") && html.contains("Undo"), "{html}");
    assert!(html.contains(&format!("hx-post=\"/integrations/webdav/{id}/restore\"")), "{html}");
    assert!(h.settings.current().nextcloud.is_empty(), "gone from Settings at once");
    assert!(h.store.secret(&secret).await.unwrap().is_some(), "secret kept during the window");

    h.fragment(&format!("/integrations/webdav/{id}/restore"), "").await;
    assert_eq!(h.settings.current().nextcloud.len(), 1);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(h.store.secret(&secret).await.unwrap().is_some(), "Undo keeps the secret");

    // Without Undo the secret goes when the window ends, and Undo is then too late.
    h.fragment(&format!("/integrations/webdav/{id}/remove"), "").await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(h.store.secret(&secret).await.unwrap().is_none());
    let html = h.fragment(&format!("/integrations/webdav/{id}/restore"), "").await;
    assert!(html.contains("Undo is no longer possible"), "{html}");
    assert!(h.settings.current().nextcloud.is_empty());
}

#[tokio::test]
async fn removing_the_template_account_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let id = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.fragment("/integrations/templates", &form(&[("source", "webdav"), ("account", &id), ("dir", "Templates")])).await;
    let html = h.fragment(&format!("/integrations/webdav/{id}/remove"), "").await;
    assert!(html.contains("Used for templates. Change the template source first."), "{html}");
    assert_eq!(h.settings.current().nextcloud.len(), 1);
    // Other settings still save.
    h.fragment("/integrations/tablet", &form(&[("captive", ""), ("ntp", "ntp.example.org")])).await;
    assert_eq!(h.settings.current().ntp_override.as_deref(), Some("ntp.example.org"));
}

#[tokio::test]
async fn a_restart_during_the_undo_window_leaves_no_orphan_secret() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let keep = h.add_account("Keep", &dav_down(), APP_PASSWORD).await;
    let gone = h.add_account("Gone", &dav_down(), APP_PASSWORD).await;
    h.fragment(&format!("/integrations/webdav/{gone}/remove"), "").await;
    // "Restart": the window's task never ran; the next start cleans up.
    let cfg = libreboox::config::load(&dir.path().join("libreboox.toml")).unwrap();
    let st = AppState::open(cfg).await.unwrap();
    assert!(st.store.secret(&libreboox::webdav::secret_id(&gone)).await.unwrap().is_none());
    assert!(st.store.secret(&libreboox::webdav::secret_id(&keep)).await.unwrap().is_some());
}

#[tokio::test]
async fn template_source_switch_applies_to_hub() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let t = dir.path().join("tpl");
    std::fs::create_dir(&t).unwrap();
    std::fs::write(t.join("Weekly.pdf"), b"x").unwrap();
    std::fs::write(t.join("Dots.png"), b"x").unwrap();
    std::fs::write(t.join("notes.txt"), b"x").unwrap();
    let hub = || async {
        let r = Request::get("/templates/hub").header(header::HOST, HOST).body(Body::empty()).unwrap();
        text(h.send(r).await).await
    };
    assert!(!hub().await.contains("Weekly.pdf"));

    let path = t.to_str().unwrap();
    let html = h.fragment("/integrations/templates/test", &form(&[("source", "local"), ("path", path)])).await;
    assert!(html.contains("2 templates"), "{html}");
    h.fragment("/integrations/templates", &form(&[("source", "local"), ("path", path)])).await;
    assert!(hub().await.contains("Weekly.pdf"));
    let page = h.page("/integrations").await;
    assert!(page.contains(path), "the saved folder is shown: {page}");

    h.fragment("/integrations/templates", &form(&[("source", "none")])).await;
    assert!(!hub().await.contains("Weekly.pdf"));
    assert_eq!(h.settings.current().templates, libreboox::settings::TemplateSource::None);
}

#[tokio::test]
async fn invalid_values_are_shown_at_their_field() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let html = h.fragment("/integrations/tablet", &form(&[("captive", "ftp://x.example/"), ("ntp", "")])).await;
    assert!(html.contains("Use an http or https address."), "{html}");
    let html = h.fragment("/integrations/tablet", &form(&[("captive", ""), ("ntp", "ntp.example.org/x")])).await;
    assert!(html.contains("Enter a host name or address"), "{html}");
    let html = h.fragment("/integrations/templates", &form(&[("source", "local"), ("path", "relative/dir")])).await;
    assert!(html.contains("Enter an absolute path"), "{html}");
    let html = h
        .fragment(
            "/integrations/library/picker/account",
            &form(&[("label", "X"), ("url", "not a url"), ("user", "u"), ("password", "p")]),
        )
        .await;
    assert!(html.contains("Use an http or https address."), "{html}");
    assert_eq!(*h.settings.current(), libreboox::settings::Integrations::default());

    // Valid values are saved and shown; the default is named.
    let html = h
        .fragment("/integrations/tablet", &form(&[("captive", "http://portal.example/ok"), ("ntp", "ntp.example.org")]))
        .await;
    assert!(html.contains("Saved."), "{html}");
    let i = h.settings.current();
    assert_eq!(i.captive_portal_url.as_ref().map(url::Url::as_str), Some("http://portal.example/ok"));
    assert_eq!(i.ntp_override.as_deref(), Some("ntp.example.org"));
    let page = h.page("/integrations").await;
    assert!(page.contains("ntp.example.org") && page.contains("ptbtime1.ptb.de"), "{page}");
    // An address with user info is stored without it.
    let down = closed_port();
    h.add_account("Info", &down.replace("http://", "http://ann:pw-in-url@"), "p").await;
    let stored = h.settings.current().nextcloud[0].url.to_string();
    assert_eq!(stored, format!("{down}/"));
}

/// A refused Add shows the address again, but never the user info it carried.
#[tokio::test]
async fn a_refused_add_does_not_echo_url_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for (label, url) in [
        ("", "https://ann:pw-in-url-1@cloud.example/dav/"),
        ("X", "ftp://ann:pw-in-url-2@cloud.example/"),
        ("X", "https://ann:pw-in-url-3@cloud .example/"),
        ("X", "http://ann:pw-in-url-4@cloud.example/"),
    ] {
        let html = h
            .fragment(
                "/integrations/library/picker/account",
                &form(&[("label", label), ("url", url), ("user", "u"), ("password", "p")]),
            )
            .await;
        assert!(!html.contains("pw-in-url"), "{url}: {html}");
        assert!(html.contains("cloud"), "the address is shown again: {html}");
    }
    assert!(h.settings.current().nextcloud.is_empty());
    let html = h
        .fragment(
            "/integrations/library/picker/account",
            &form(&[("label", "X"), ("url", "http://cloud.example/"), ("user", "u"), ("password", "p")]),
        )
        .await;
    assert!(html.contains("Plain http is accepted only for an address on your own network."), "{html}");
}

/// The template folder's files are served to anyone who knows the host name; the page says so.
#[tokio::test]
async fn the_page_says_template_files_are_public() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations").await;
    assert!(page.contains("Files in this folder are public."), "{page}");
}

async fn grant_count(h: &Harness) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM grants").fetch_one(h.store.pool()).await.unwrap()
}

/// Undo restores the device's sync too: its grants stay through the Undo window (inert, as every
/// lookup needs an unrevoked device) and are deleted once the revoke can no longer be undone.
#[tokio::test]
async fn owner_undo_keeps_the_grants_and_a_final_revoke_deletes_them() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let (id, _) = h.enroll().await;
    let far = h.now.load(Ordering::SeqCst) + 86_400;
    sqlx::query("INSERT INTO grants (id, device_id, kind, expires_at) VALUES ('g1', ?, 'oss', ?)")
        .bind(&id)
        .bind(far)
        .execute(h.store.pool())
        .await
        .unwrap();

    assert_eq!(h.post(&format!("/devices/{id}/revoke"), "").await.status(), StatusCode::OK);
    assert_eq!(grant_count(&h).await, 1);
    h.now.fetch_add(5, Ordering::SeqCst);
    assert_eq!(h.store.purge_revoked_grants().await.unwrap(), 0, "purged inside the Undo window");
    assert_eq!(h.post(&format!("/devices/{id}/restore"), "").await.status(), StatusCode::OK);
    assert!(!h.store.list_devices().await.unwrap()[0].revoked);
    assert_eq!(grant_count(&h).await, 1);

    assert_eq!(h.post(&format!("/devices/{id}/revoke"), "").await.status(), StatusCode::OK);
    h.now.fetch_add(11, Ordering::SeqCst);
    assert_eq!(h.store.purge_revoked_grants().await.unwrap(), 1);
    assert_eq!(grant_count(&h).await, 0);
}

/// The first password goes to a file only libreboox can read, never to the log; a reset removes the file.
#[tokio::test]
async fn first_password_goes_to_a_private_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).await.unwrap();
    let file = libreboox::web::ensure_owner_to_file(store.pool(), dir.path()).await.unwrap().expect("first start");
    assert_eq!(file, dir.path().join(libreboox::web::INITIAL_PASSWORD_FILE));
    let meta = std::fs::metadata(&file).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let pw = std::fs::read_to_string(&file).unwrap();
    let pw = pw.trim_end();
    assert_eq!(pw.len(), 20);
    let user = oc_kit::identity::users::by_username(store.pool(), "owner").await.unwrap().unwrap();
    assert!(user.is_admin);
    assert!(oc_kit::identity::users::verify_password(store.pool(), "owner", pw).await.unwrap().is_some());
    // A second start creates nothing and leaves the file alone.
    assert!(libreboox::web::ensure_owner_to_file(store.pool(), dir.path()).await.unwrap().is_none());
    assert!(file.exists());
    // A reset makes the file's password useless, so it removes the file.
    libreboox::web::reset_owner_password_in(store.pool(), dir.path()).await.unwrap();
    assert!(!file.exists());
}

/// A file left by an earlier attempt is never overwritten or trusted: the start fails and no owner is made.
#[tokio::test]
async fn first_password_refuses_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).await.unwrap();
    std::fs::write(dir.path().join(libreboox::web::INITIAL_PASSWORD_FILE), "stale\n").unwrap();
    assert!(libreboox::web::ensure_owner_to_file(store.pool(), dir.path()).await.is_err());
    assert_eq!(oc_kit::identity::users::count(store.pool()).await.unwrap(), 0);
    assert_eq!(std::fs::read_to_string(dir.path().join(libreboox::web::INITIAL_PASSWORD_FILE)).unwrap(), "stale\n");
}

const DISCLAIMER: &str = "libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International.";

#[tokio::test]
async fn every_owner_page_carries_the_disclaimer_in_its_footer() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for path in ["/devices", "/status"] {
        let page = h.page(path).await;
        assert!(page.contains(&format!("<footer><small>{DISCLAIMER}</small></footer>")), "{path}: {page}");
    }
}

// ---- Integrations: Library ----

/// The status fragment, as htmx polls it.
async fn library_status(h: &Harness) -> String {
    let res = h
        .send(
            h.req(Method::GET, "/integrations/library/status")
                .header("hx-request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    let findings = oc_check::check_html_for(&html, ORIGIN);
    assert!(findings.is_empty(), "{findings:?}");
    html
}

/// The Library section of an Integrations page or fragment.
fn library_section(html: &str) -> &str {
    let start = html.find("aria-labelledby=\"library\"").expect("the Library section");
    let rest = &html[start..];
    &rest[..rest.find("aria-labelledby=\"templates\"").unwrap_or(rest.len())]
}

fn book(id: &str, name: &str, state: &str, at: i64) -> libreboox::store::library::BookRow {
    libreboox::store::library::BookRow {
        book_id: id.into(),
        sha256: format!("sha-{id}"),
        fingerprint: format!("fp-{id}"),
        size: 10,
        ext: "epub".into(),
        name: name.into(),
        account: "acc".into(),
        path: name.into(),
        state: state.into(),
        error: None,
        published_at: None,
        created_at: at,
        updated_at: at,
    }
}

#[tokio::test]
async fn library_add_remove_dir() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    // The three spellings are one folder; the form's checkbox is off unless sent.
    let html = h.add_dir(&acc, "/books//", true).await;
    assert!(library_section(&html).contains("Home · "), "{html}");
    let dirs = h.settings.current().library.dirs.clone();
    assert_eq!(dirs.len(), 1);
    assert_eq!((dirs[0].account.as_str(), dirs[0].path.as_str(), dirs[0].subfolders), (acc.as_str(), "books", true));
    assert!(!dirs[0].id.is_empty());
    let again = h.add_dir(&acc, "books", false).await;
    assert!(again.contains("Already listed."), "{again}");
    assert_eq!(h.settings.current().library.dirs.len(), 1);
    // A second folder gets its own id; the checkbox toggles.
    h.add_dir(&acc, "", false).await;
    let dirs = h.settings.current().library.dirs.clone();
    assert_eq!(dirs.len(), 2);
    assert_ne!(dirs[0].id, dirs[1].id);
    let id = dirs[0].id.clone();
    h.fragment(&format!("/integrations/library/dirs/{id}/subfolders"), "").await;
    assert!(!h.settings.current().library.dirs[0].subfolders);
    h.fragment(&format!("/integrations/library/dirs/{id}/subfolders"), &form(&[("subfolders", "on")])).await;
    assert!(h.settings.current().library.dirs[0].subfolders);
    assert_eq!(h.post("/integrations/library/dirs/nope/subfolders", "").await.status(), StatusCode::NOT_FOUND);
    // The account cannot go while a folder uses it.
    let html = h.fragment(&format!("/integrations/webdav/{acc}/remove"), "").await;
    assert!(html.contains("This account is used by a library folder. Remove the folder first."), "{html}");
    assert_eq!(h.settings.current().nextcloud.len(), 1);
    // Removing a folder keeps its books.
    h.store.insert_book(&book("b1", "Dune.epub", "published", 5)).await.unwrap();
    let html = h.fragment(&format!("/integrations/library/dirs/{id}/remove"), "").await;
    assert!(html.contains("Books already in the library stay there."), "{html}");
    assert_eq!(h.settings.current().library.dirs.len(), 1);
    assert_eq!(h.post("/integrations/library/dirs/nope/remove", "").await.status(), StatusCode::NOT_FOUND);
    let books = h.store.recent_books(20).await.unwrap();
    assert_eq!(books.len(), 1);
    let page = h.page("/integrations").await;
    assert!(library_section(&page).contains("Dune.epub"), "{page}");
    assert!(library_section(&page).contains("In library"), "{page}");
}

#[tokio::test]
async fn remove_keep_books_default() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "books", false).await;
    h.add_dir(&acc, "more", false).await;
    h.store.insert_book(&book("b1", "Dune.epub", "published", 5)).await.unwrap();
    let ids: Vec<String> = h.settings.current().library.dirs.iter().map(|d| d.id.clone()).collect();
    // No choice sent, and "keep" sent: the folder goes, its books stay, nothing is queued.
    let html = h.fragment(&format!("/integrations/library/dirs/{}/remove", ids[0]), "").await;
    assert!(html.contains("Books already in the library stay there."), "{html}");
    let html = h.fragment(&format!("/integrations/library/dirs/{}/remove", ids[1]), &form(&[("books", "keep")])).await;
    assert!(html.contains("Books already in the library stay there."), "{html}");
    assert!(h.settings.current().library.dirs.is_empty());
    assert!(h.store.removals().await.unwrap().is_empty());
    assert_eq!(h.store.recent_books(20).await.unwrap().len(), 1);
    assert!(!html.contains("Removing books"), "{html}");
}

#[tokio::test]
async fn web_remove_dialog_two_choices() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "books", true).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let page = h.page("/integrations").await;
    let lib = library_section(&page);
    assert!(lib.contains("Remove folder, keep books"), "{lib}");
    assert!(lib.contains("Remove folder and its books"), "{lib}");
    assert!(
        lib.contains(
            "With its books: they disappear from the tablet's Library and their annotations are deleted. Nothing is deleted on the WebDAV server."
        ),
        "{lib}"
    );
    assert!(lib.contains(r#"name="books" value="keep""#), "{lib}");
    assert!(lib.contains(r#"hx-vals="{&#34;books&#34;:&#34;remove&#34;}""#), "{lib}");
    // Anything else is refused.
    let res = h.post(&format!("/integrations/library/dirs/{id}/remove"), &form(&[("books", "all")])).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(h.settings.current().library.dirs.len(), 1);
    // "remove" queues one removal with the folder's account, path and subfolders.
    let html = h
        .fragment(&format!("/integrations/library/dirs/{id}/remove"), &form(&[("books", "remove"), ("name", "books")]))
        .await;
    assert!(h.settings.current().library.dirs.is_empty());
    let rows = h.store.removals().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].account.as_str(), rows[0].path.as_str(), rows[0].subfolders), (acc.as_str(), "books", true));
    assert!(html.contains("Removing books…"), "{html}");
    let res = h.get("/integrations/library/status").await;
    let status = text(res).await;
    assert!(status.contains("Removing books…"), "{status}");
    assert!(status.contains("hx-trigger=\"every 3s\""), "the status polls until done: {status}");
    // Once the removal is done the note is gone.
    h.store.delete_removal(&rows[0].id).await.unwrap();
    let status = text(h.get("/integrations/library/status").await).await;
    assert!(!status.contains("Removing books"), "{status}");
}

#[tokio::test]
async fn library_rejects_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    for (account, path, status) in [
        ("nope", "books", StatusCode::NOT_FOUND),
        ("", "books", StatusCode::NOT_FOUND),
        (acc.as_str(), "a/../b", StatusCode::BAD_REQUEST),
        (acc.as_str(), "./a", StatusCode::BAD_REQUEST),
    ] {
        let body = form(&[("account", account), ("path[]", path), ("mode[]", "read_only"), ("pick[]", "0")]);
        let res = h.post("/integrations/library/dirs/batch", &body).await;
        assert_eq!(res.status(), status, "{account} {path}");
        assert!(h.settings.current().library.dirs.is_empty());
    }
    for minutes in ["4", "1441", "abc", ""] {
        let html = h.fragment("/integrations/library/interval", &form(&[("minutes", minutes)])).await;
        assert!(html.contains("Enter 5 to 1440 minutes."), "{minutes}: {html}");
        assert_eq!(h.settings.current().library.poll_minutes, 30, "{minutes}");
    }
    let html = h.fragment("/integrations/library/interval", &form(&[("minutes", "60")])).await;
    assert!(!html.contains("Enter 5 to 1440 minutes."));
    assert_eq!(h.settings.current().library.poll_minutes, 60);
}

#[tokio::test]
async fn library_check_now_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = None;
    let h = harness_with(dir.path(), &closed_port(), true, |st| state = Some(st.clone())).await;
    let acc = h.add_account("Dead", &format!("{}/", closed_port()), APP_PASSWORD).await;
    h.add_dir(&acc, "books", false).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let task = tokio::spawn(libreboox::library::run(state.unwrap()));
    let checked =
        async || h.store.dir_statuses().await.unwrap().iter().find(|s| s.dir_id == id).and_then(|s| s.checked_at);
    let wait = async |old: Option<i64>| {
        for _ in 0..200 {
            if let Some(at) = checked().await.filter(|at| Some(*at) != old) {
                return at;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no check happened");
    };
    let first = wait(None).await;
    // The next scheduled pass is 30 minutes away: only the button can start one now.
    h.now.fetch_add(100, Ordering::SeqCst);
    let html = h.fragment("/integrations/library/check", "").await;
    assert!(html.contains("id=\"library-status\""), "{html}");
    assert!(html.contains("Checking"), "{html}");
    let second = wait(Some(first)).await;
    assert!(second > first);
    // The failing listing shows as an error, with its time.
    let html = library_status(&h).await;
    assert!(html.contains("oc-status--danger"), "{html}");
    task.abort();
}

#[tokio::test]
async fn library_status_shows_notes_apart_from_errors_and_skips() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "a", false).await;
    h.add_dir(&acc, "b", false).await;
    h.add_dir(&acc, "c", false).await;
    let ids: Vec<String> = h.settings.current().library.dirs.iter().map(|d| d.id.clone()).collect();
    let limit = libreboox::library::mirror::LIMIT_NOTE;
    h.store
        .set_dir_status(&ids[0], 1_800_000_000_000, Some(&format!("2 subfolder(s) could not be read. {limit}")))
        .await
        .unwrap();
    h.store.set_dir_status(&ids[1], 1_800_000_000_000, Some("The server did not answer.")).await.unwrap();
    h.store.set_dir_status(&ids[2], 1_800_000_000_000, None).await.unwrap();
    let html = library_status(&h).await;
    assert!(html.contains(limit), "{html}");
    assert_eq!(html.matches("oc-status--danger").count(), 1, "{html}");
    assert!(html.contains("The server did not answer."), "{html}");
    // Books, newest first, with the owner's words; skipped files by reason.
    h.store.insert_book(&book("b1", "Old.epub", "published", 1)).await.unwrap();
    h.store.insert_book(&book("b2", "Mid.epub", "record", 2)).await.unwrap();
    h.store.insert_book(&book("b3", "New.pdf", "blocked", 3)).await.unwrap();
    for (name, note) in [("x1", "too_large"), ("x2", "too_large"), ("x3", "invalid"), ("x4", "fingerprint_taken")] {
        let f = libreboox::store::library::FileRow {
            account: acc.clone(),
            path: name.into(),
            size: 1,
            etag: None,
            modified: None,
            sha256: None,
            note: Some(note.into()),
            seen_at: 1,
        };
        h.store.upsert_library_file(&f).await.unwrap();
    }
    // Same bytes as a book: its own file is not a duplicate, a copy elsewhere is.
    for (account, path) in [("acc", "Old.epub"), ("acc", "copy/Old.epub"), (acc.as_str(), "Old.epub")] {
        let f = libreboox::store::library::FileRow {
            account: account.into(),
            path: path.into(),
            size: 10,
            etag: None,
            modified: None,
            sha256: Some("sha-b1".into()),
            note: None,
            seen_at: 1,
        };
        h.store.upsert_library_file(&f).await.unwrap();
    }
    let html = library_status(&h).await;
    let (new, mid, old) =
        (html.find("New.pdf").unwrap(), html.find("Mid.epub").unwrap(), html.find("Old.epub").unwrap());
    assert!(new < mid && mid < old, "{html}");
    assert!(html.contains("Not added: record already used on the tablet"), "{html}");
    assert!(html.contains("Waiting") && html.contains("In library"), "{html}");
    for want in [
        "2 too large",
        "1 not a valid EPUB/PDF",
        "1 same fingerprint as another book",
        "1 record already used on the tablet",
        "2 same content as another book",
    ] {
        assert!(html.contains(want), "{want}: {html}");
    }
}

/// A write-back folder "w" and a read-only folder "r" on one account.
async fn write_back_folders(h: &Harness) -> String {
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let pairs = [
        ("account", acc.as_str()),
        ("path[]", "w"),
        ("mode[]", "write_back"),
        ("pick[]", "0"),
        ("path[]", "r"),
        ("mode[]", "read_only"),
        ("pick[]", "1"),
    ];
    h.fragment("/integrations/library/dirs/batch", &form(&pairs)).await;
    acc
}

fn pdf_copy(account: &str, path: &str) -> libreboox::store::library::FileRow {
    libreboox::store::library::FileRow {
        account: account.into(),
        path: path.into(),
        size: 10,
        etag: Some("e".into()),
        modified: None,
        sha256: Some("sha".into()),
        note: None,
        seen_at: 1,
    }
}

fn write_row(
    account: &str,
    path: &str,
    book: &str,
    state: &str,
    error: Option<&str>,
    at: Option<i64>,
) -> libreboox::store::library::WriteRow {
    libreboox::store::library::WriteRow {
        account: account.into(),
        path: path.into(),
        book_id: book.into(),
        state: state.into(),
        error: error.map(str::to_owned),
        written_sig: None,
        written_at: at,
        pending_sha256: None,
        written_sha256: None,
        attempts: 0,
        retry_at: None,
    }
}

#[tokio::test]
async fn writeback_states_rendered() {
    use libreboox::library::writeback::{CHANGED, NO_ETAG, STAT_PENDING};
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = write_back_folders(&h).await;
    // Each folder card says its mode.
    let page = h.page("/integrations").await;
    assert!(page.contains("<option value=\"write_back\" selected>Annotations go into the file"), "{page}");
    assert!(page.contains("<option value=\"read_only\" selected>Read only"), "{page}");
    let html = library_status(&h).await;
    assert!(!html.contains("Written back"), "{html}");
    let rows = [
        ("w/Done.pdf", "written", None, Some(1_800_000_000_000)),
        ("w/Moved.pdf", "conflict", Some(CHANGED), None),
        ("w/NoTag.pdf", "error", Some(NO_ETAG), None),
        ("w/Busy.pdf", "writing", None, None),
        ("w/Maybe.pdf", "error", Some(STAT_PENDING), Some(1_800_000_000_000)),
        ("r/Old.pdf", "written", None, Some(1_700_000_000_000)),
    ];
    for (i, (path, state, error, at)) in rows.into_iter().enumerate() {
        h.store.upsert_library_file(&pdf_copy(&acc, path)).await.unwrap();
        h.store.upsert_library_write(&write_row(&acc, path, &format!("b{i}"), state, error, at)).await.unwrap();
    }
    let html = library_status(&h).await;
    assert!(html.contains("Done.pdf") && html.contains("Written back 2027-01-15"), "{html}");
    assert!(html.contains("Moved.pdf") && html.contains("Changed on the WebDAV server, not written back."), "{html}");
    assert!(html.contains("NoTag.pdf") && html.contains("Could not write: This server gives no usable ETag"), "{html}");
    assert!(html.contains("Busy.pdf") && html.contains("Writing"), "{html}");
    // A write that landed but is not confirmed yet is not an error.
    assert!(html.contains("Maybe.pdf") && html.contains(STAT_PENDING), "{html}");
    assert!(!html.contains("Could not write: Written;"), "{html}");
    // Only the failure is a danger line; a folder that is read only again shows no write state.
    assert_eq!(html.matches("oc-status--danger").count(), 1, "{html}");
    assert!(!html.contains("Old.pdf"), "{html}");
    assert!(!html.to_lowercase().contains("nextcloud"), "{html}");
}

#[tokio::test]
async fn skipped_stroke_counts_note() {
    use libreboox::store::library::InkNote;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = write_back_folders(&h).await;
    for (i, path) in ["w/A.pdf", "w/B.pdf", "w/C.pdf"].into_iter().enumerate() {
        h.store.upsert_library_file(&pdf_copy(&acc, path)).await.unwrap();
        let w = write_row(&acc, path, &format!("b{i}"), "written", None, Some(1_800_000_000_000));
        h.store.upsert_library_write(&w).await.unwrap();
    }
    h.store.set_ink_note("b0", &InkNote { side_notes: 2, other: 1, unplaced: 3 }).await.unwrap();
    h.store.set_ink_note("b1", &InkNote { side_notes: 0, other: 4, unplaced: 0 }).await.unwrap();
    h.store.set_ink_note("b2", &InkNote::default()).await.unwrap();
    let html = library_status(&h).await;
    assert!(html.contains("Not drawn: 2 on side notes, 1 typed text or shape, 3 not on a page."), "{html}");
    assert!(html.contains("Not drawn: 4 typed text or shape."), "{html}");
    // Nothing skipped, no note; and a note is neutral, never a danger line.
    assert_eq!(html.matches("Not drawn").count(), 2, "{html}");
    assert!(!html.contains("oc-status--danger"), "{html}");
}

#[tokio::test]
async fn removal_waits_visibly_when_gateway_down() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "books", false).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    h.fragment(&format!("/integrations/library/dirs/{id}/remove"), &form(&[("books", "remove"), ("name", "books")]))
        .await;
    let html = library_status(&h).await;
    assert!(html.contains("Removing books…") && !html.contains("Waiting"), "{html}");
    h.library.set_removal_wait(Some(libreboox::library::removal::WAIT_GATEWAY.to_owned()));
    let html = library_status(&h).await;
    assert!(html.contains("Waiting to remove books: Sync Gateway is not answering."), "{html}");
    assert!(html.contains("every minute"), "{html}");
    assert!(!html.contains("Removing books…"), "{html}");
    // Another failing step is named as such, not blamed on Sync Gateway.
    h.library.set_removal_wait(Some(libreboox::library::removal::WAIT_LOCAL.to_owned()));
    let html = library_status(&h).await;
    assert!(html.contains("Waiting to remove books: a step on this server failed, see the log. "), "{html}");
    assert!(!html.contains("Sync Gateway"), "{html}");
}

#[tokio::test]
async fn library_status_store_failure_is_danger() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "a", false).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let text = "1 file(s) could not be read. 2 book(s) could not be stored.";
    h.store.set_dir_status(&id, 1_800_000_000_000, Some(text)).await.unwrap();
    let html = library_status(&h).await;
    assert_eq!(html.matches("oc-status--danger").count(), 1, "{html}");
    assert!(html.contains(text), "{html}");
}

#[tokio::test]
async fn library_page_no_nextcloud() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "books", false).await;
    let page = h.page("/integrations").await;
    let lib = library_section(&page);
    assert!(lib.contains("Include subfolders") && lib.contains("Also read every folder inside it."), "{lib}");
    // Only the address example of the account form names Nextcloud.
    let example = "For example Nextcloud: https&#58;//host/remote.php/dav/files/USER/";
    assert_eq!(lib.matches(example).count(), 1, "{lib}");
    assert!(!lib.replace(example, "").to_lowercase().contains("nextcloud"), "{lib}");
    let status = library_status(&h).await;
    assert!(!status.to_lowercase().contains("nextcloud"), "{status}");
    for uri in [
        "/integrations/library/dirs/batch",
        "/integrations/library/picker/account",
        "/integrations/library/check",
        "/integrations/library/interval",
    ] {
        let r = h
            .send(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_ne!(r.status(), StatusCode::OK, "{uri} needs sign-in");
    }
}

// ---- Integrations: Library picker ----

/// A fake WebDAV server with folders: the root holds `Zeta`, `alpha`, `Books` and `.hidden` (and a
/// file); `Books/` holds `Novels` and `Notes`. Needs `ann` / [`APP_PASSWORD`].
async fn fake_dav_tree() -> String {
    use axum::extract::Request as Req;
    use axum::response::IntoResponse;
    use base64::Engine;
    const ROOT: &str = "/remote.php/dav/files/ann/";
    async fn handle(req: Req) -> Response {
        let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("ann:{APP_PASSWORD}")));
        if req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let (here, kids): (&str, &[&str]) = match req.uri().path().strip_prefix(ROOT) {
            Some("") => ("", &["Zeta/", "alpha/", "Books/", ".hidden/", "top.pdf"]),
            Some("Books/") => ("Books/", &["Novels/", "Notes/"]),
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        let entry = |href: String| {
            let props = if href.ends_with('/') {
                "<d:resourcetype><d:collection/></d:resourcetype>"
            } else {
                "<d:resourcetype/><d:getcontentlength>3</d:getcontentlength>"
            };
            format!(
                "<d:response><d:href>{href}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            )
        };
        let mut body = entry(format!("{ROOT}{here}"));
        for k in kids {
            body.push_str(&entry(format!("{ROOT}{here}{k}")));
        }
        let xml = format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{body}</d:multistatus>"#);
        (StatusCode::MULTI_STATUS, xml).into_response()
    }
    let app = axum::Router::new().fallback(handle);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}{ROOT}")
}

async fn browse(h: &Harness, query: &str) -> Response {
    h.send(
        h.req(Method::GET, &format!("/integrations/library/browse?{query}"))
            .header("hx-request", "true")
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn browse_lists_subfolders_sorted_no_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let res = browse(&h, &format!("account={acc}")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    let findings = oc_check::check_html_for(&html, ORIGIN);
    assert!(findings.is_empty(), "{findings:?}");
    let (a, b, z) = (html.find("alpha").unwrap(), html.find("Books").unwrap(), html.find("Zeta").unwrap());
    assert!(a < b && b < z, "{html}");
    assert!(!html.contains(".hidden") && !html.contains("top.pdf"), "{html}");
    assert!(html.contains("Include subfolders") && html.contains("Read only"), "{html}");
    assert!(html.contains("Annotations go into the file"), "{html}");
    assert!(!html.contains(">Up<"), "the root has no Up: {html}");
    // One level down: its own folders and a way back up.
    let html = text(browse(&h, &format!("account={acc}&path=Books")).await).await;
    assert!(html.contains("Notes") && html.contains("Novels"), "{html}");
    assert!(html.find("Notes").unwrap() < html.find("Novels").unwrap(), "{html}");
    assert!(html.contains(">Up<"), "{html}");
    assert!(!html.contains("alpha"), "{html}");
    // A folder that is already listed cannot be ticked again.
    h.add_dir(&acc, "Books/Notes", false).await;
    let html = text(browse(&h, &format!("account={acc}&path=Books")).await).await;
    assert!(html.contains("Listed"), "{html}");
    // A failing server shows in the picker, not as a page error.
    let res = browse(&h, &format!("account={acc}&path=Missing")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("The WebDAV server has no such file or folder."), "{html}");
    assert!(html.contains("id=\"library-picker\""), "{html}");
}

#[tokio::test]
async fn browse_unknown_account_404() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    assert_eq!(browse(&h, "account=nope").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(browse(&h, "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn browse_path_traversal_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    for path in ["..", ".", "a/../b", "./a", "https://evil.example/x", "ftp://x", "a\\b"] {
        let res = browse(&h, &format!("account={acc}&path={}", urlencode(path))).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{path}");
    }
}

#[tokio::test]
async fn picker_adds_account_inline() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let url = fake_dav_tree().await;
    // Refused input keeps the form and stores nothing.
    let html = h
        .fragment(
            "/integrations/library/picker/account",
            &form(&[("label", ""), ("url", &url), ("user", "ann"), ("password", APP_PASSWORD)]),
        )
        .await;
    assert!(html.contains("Enter a label."), "{html}");
    assert!(h.settings.current().nextcloud.is_empty());
    let body = form(&[("label", "Home"), ("url", &url), ("user", "ann"), ("password", APP_PASSWORD)]);
    let html = h.fragment("/integrations/library/picker/account", &body).await;
    let accounts = h.settings.current().nextcloud.clone();
    assert_eq!(accounts.len(), 1);
    assert_eq!(
        h.store.secret(&libreboox::webdav::secret_id(&accounts[0].id)).await.unwrap().as_deref(),
        Some(APP_PASSWORD)
    );
    // The picker is open at its root.
    assert!(html.contains("id=\"library-picker\"") && html.contains("alpha") && html.contains("Zeta"), "{html}");
    assert!(!html.contains(APP_PASSWORD), "{html}");
    // A wrong password keeps the account and says why, inside the picker.
    let other = fake_dav_tree().await;
    let body = form(&[("label", "Wrong"), ("url", &other), ("user", "ann"), ("password", "nope")]);
    let html = h.fragment("/integrations/library/picker/account", &body).await;
    assert!(html.contains("The WebDAV server refused the user name or password."), "{html}");
    assert_eq!(h.settings.current().nextcloud.len(), 2);
}

fn batch(account: &str, rows: &[(&str, &str)], pick: &[usize], subfolders: &[usize]) -> String {
    let mut pairs: Vec<(String, String)> = vec![("account".into(), account.into())];
    for (path, mode) in rows {
        pairs.push(("path[]".into(), (*path).into()));
        pairs.push(("mode[]".into(), (*mode).into()));
    }
    pairs.extend(pick.iter().map(|i| ("pick[]".to_owned(), i.to_string())));
    pairs.extend(subfolders.iter().map(|i| ("subfolders[]".to_owned(), i.to_string())));
    let refs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    form(&refs)
}

#[tokio::test]
async fn batch_add_with_modes_and_subfolders() {
    use libreboox::settings::LibraryMode::{ReadOnly, WriteBack};
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    // Row 1 is not ticked; paths are normalised.
    let rows = [("/Books//", "read_only"), ("Skipped", "read_only"), ("Notes/Work/", "write_back")];
    let html = h.fragment("/integrations/library/dirs/batch", &batch(&acc, &rows, &[0, 2], &[2])).await;
    assert!(html.contains("Added 2 folders."), "{html}");
    let dirs = h.settings.current().library.dirs.clone();
    let got: Vec<_> = dirs.iter().map(|d| (d.path.as_str(), d.subfolders, d.mode)).collect();
    assert_eq!(got, [("Books", false, ReadOnly), ("Notes/Work", true, WriteBack)]);
    assert!(dirs.iter().all(|d| d.account == acc && !d.id.is_empty()));
    assert_ne!(dirs[0].id, dirs[1].id);
    // The listed folders show their mode, and the write-back hint.
    let page = h.page("/integrations").await;
    let lib = library_section(&page);
    assert!(lib.contains("Annotations go into the file"), "{lib}");
    assert!(
        lib.contains("The PDFs in this folder get your handwriting as annotations. Others with access see it."),
        "{lib}"
    );
    // Nothing ticked, an unknown mode and an index out of range are refused.
    let html = h.fragment("/integrations/library/dirs/batch", &batch(&acc, &rows, &[], &[])).await;
    assert!(html.contains("Tick at least one folder."), "{html}");
    for bad in [batch(&acc, &[("X", "sideways")], &[0], &[]), batch(&acc, &[("X", "read_only")], &[3], &[])] {
        assert_eq!(h.post("/integrations/library/dirs/batch", &bad).await.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(h.settings.current().library.dirs.len(), 2);
}

#[tokio::test]
async fn batch_add_skips_existing() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let other = h.add_account("Work", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "Books", true).await;
    let rows = [("Books", "write_back"), ("Comics", "read_only"), ("Comics/", "read_only")];
    let html = h.fragment("/integrations/library/dirs/batch", &batch(&acc, &rows, &[0, 1, 2], &[0, 1])).await;
    assert!(html.contains("Added 1 folder."), "{html}");
    let dirs = h.settings.current().library.dirs.clone();
    assert_eq!(dirs.len(), 2);
    // The listed folder keeps its settings.
    assert!(dirs[0].subfolders && dirs[0].mode == libreboox::settings::LibraryMode::ReadOnly);
    assert_eq!(dirs[1].path, "Comics");
    // The same path on another account is another folder.
    h.add_dir(&other, "Books", false).await;
    assert_eq!(h.settings.current().library.dirs.len(), 3);
    let html = h.fragment("/integrations/library/dirs/batch", &batch(&acc, &rows, &[0, 1], &[])).await;
    assert!(html.contains("Already listed."), "{html}");
    assert_eq!(h.settings.current().library.dirs.len(), 3);
}

#[tokio::test]
async fn mode_toggle_persists() {
    use libreboox::settings::LibraryMode::{ReadOnly, WriteBack};
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "Books", true).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let uri = format!("/integrations/library/dirs/{id}/mode");
    let html = h.fragment(&uri, &form(&[("mode", "write_back")])).await;
    assert_eq!(h.settings.current().library.dirs[0].mode, WriteBack);
    assert!(html.contains("The PDFs in this folder get your handwriting as annotations."), "{html}");
    // It survives a reload of the settings, and the other fields are untouched.
    let d = h.settings.current().library.dirs[0].clone();
    assert!(d.subfolders && d.path == "Books");
    let html = h.fragment(&uri, &form(&[("mode", "read_only")])).await;
    assert_eq!(h.settings.current().library.dirs[0].mode, ReadOnly);
    assert!(!html.contains("The PDFs in this folder get your handwriting"), "{html}");
    assert_eq!(h.post(&uri, &form(&[("mode", "sideways")])).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        h.post("/integrations/library/dirs/nope/mode", &form(&[("mode", "read_only")])).await.status(),
        StatusCode::NOT_FOUND
    );
    // The hint the picker shows when a row's mode changes.
    let res = h
        .send(h.req(Method::GET, "/integrations/library/mode-hint?mode%5B%5D=write_back").body(Body::empty()).unwrap())
        .await;
    assert!(text(res).await.contains("Others with access see it."));
    let res = h
        .send(h.req(Method::GET, "/integrations/library/mode-hint?mode%5B%5D=read_only").body(Body::empty()).unwrap())
        .await;
    assert!(!text(res).await.contains("handwriting"));
}

// ---- Integrations: one way to add an account, duplicates, retries ----

/// The page has one form that adds a WebDAV account: the picker's. The WebDAV section opens it.
#[tokio::test]
async fn one_form_adds_webdav_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations").await;
    assert_eq!(page.matches("hx-post=\"/integrations/library/picker/account\"").count(), 1, "{page}");
    assert!(!page.contains("hx-post=\"/integrations/webdav\""), "{page}");
    assert_eq!(page.matches("autocomplete=\"new-password\"").count(), 1, "{page}");
    // Once there are accounts, the WebDAV section's button opens the picker with that form, ready
    // to type in.
    h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let page = h.page("/integrations").await;
    assert_eq!(page.matches("hx-post=\"/integrations/library/picker/account\"").count(), 1, "{page}");
    assert!(page.contains("hx-get=\"/integrations/library/picker?new=1\""), "{page}");
    let res = h
        .send(
            h.req(Method::GET, "/integrations/library/picker?new=1")
                .header("hx-request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("id=\"library-picker\"") && html.contains("<details open>"), "{html}");
    assert!(html.contains("id=\"pk-label\"") && html.contains("autofocus"), "{html}");
    // The route is gone with its form.
    let res = h.post("/integrations/webdav", &form(&[("label", "X"), ("url", "https://x.example/")])).await;
    assert!(
        res.status() == StatusCode::NOT_FOUND || res.status() == StatusCode::METHOD_NOT_ALLOWED,
        "{}",
        res.status()
    );
}

#[tokio::test]
async fn the_same_webdav_account_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let url = dav_down();
    h.add_account("Home", &url, APP_PASSWORD).await;
    let body =
        form(&[("label", "Again"), ("url", url.trim_end_matches('/')), ("user", "ann"), ("password", APP_PASSWORD)]);
    let html = h.fragment("/integrations/library/picker/account", &body).await;
    assert!(html.contains("This WebDAV account is added already."), "{html}");
    assert_eq!(h.settings.current().nextcloud.len(), 1);
    // No app password is left behind for the refused one.
    let secrets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secret WHERE id LIKE 'nextcloud:%'")
        .fetch_one(h.store.pool())
        .await
        .unwrap();
    assert_eq!(secrets, 1);
}

/// After the owner fixes an account (a new password) or presses Check now, copies that wait after a
/// failed upload or a refused write are tried at the next minute.
#[tokio::test]
async fn a_new_password_or_check_now_retries_waiting_copies() {
    use libreboox::library::writeback::FORBIDDEN;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = write_back_folders(&h).await;
    let other = h.add_account("Work", &dav_down(), APP_PASSWORD).await;
    let waiting = |account: &str, path: &str, error: &str, retry: Option<i64>| {
        let mut w = write_row(account, path, "b1", "error", Some(error), None);
        w.written_sig = Some("sig".into());
        w.attempts = 3;
        w.retry_at = retry;
        w
    };
    let later = Some(1_800_000_000_000 + 3_600_000);
    let rows = [
        waiting(&acc, "w/Net.pdf", "The WebDAV server could not be reached.", later),
        waiting(&acc, "w/Denied.pdf", FORBIDDEN, None),
        waiting(&other, "x/Net.pdf", "The WebDAV server could not be reached.", later),
        waiting(&other, "x/Denied.pdf", FORBIDDEN, None),
    ];
    for w in &rows {
        h.store.upsert_library_write(w).await.unwrap();
    }
    let row = async |account: &str, path: &str| h.store.library_write(account, path).await.unwrap().unwrap();
    // Waiting for a time: no wait left. Refused: no longer tied to the ink it was refused for.
    let ready = |w: &libreboox::store::library::WriteRow| {
        w.attempts == 0 && w.retry_at.is_none() && (w.error.as_deref() != Some(FORBIDDEN) || w.written_sig.is_none())
    };

    h.fragment("/integrations/webdav/password", &form(&[("id", &acc), ("password", "new-pw")])).await;
    assert!(ready(&row(&acc, "w/Net.pdf").await));
    assert!(ready(&row(&acc, "w/Denied.pdf").await));
    // Another account's copies keep waiting; the reason stays shown until the next try.
    assert!(!ready(&row(&other, "x/Net.pdf").await));
    assert!(!ready(&row(&other, "x/Denied.pdf").await));
    assert_eq!(row(&acc, "w/Net.pdf").await.error.as_deref(), Some("The WebDAV server could not be reached."));

    h.fragment("/integrations/library/check", "").await;
    assert!(ready(&row(&other, "x/Net.pdf").await));
    assert!(ready(&row(&other, "x/Denied.pdf").await));
}

/// A copy waiting after a failed upload says when it is tried next.
#[tokio::test]
async fn a_waiting_copy_names_its_next_try() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = write_back_folders(&h).await;
    h.store.upsert_library_file(&pdf_copy(&acc, "w/Net.pdf")).await.unwrap();
    let mut w = write_row(&acc, "w/Net.pdf", "b1", "error", Some("The WebDAV server could not be reached."), None);
    w.attempts = 2;
    // 1_800_000_000 is 2027-01-15 08:00 UTC; five minutes later.
    w.retry_at = Some(1_800_000_300_000);
    h.store.upsert_library_write(&w).await.unwrap();
    let html = library_status(&h).await;
    assert!(
        html.contains("Could not write: The WebDAV server could not be reached. Next try 2027-01-15 08:05 UTC."),
        "{html}"
    );
    // Once that time has passed, no time in the past is shown.
    h.now.fetch_add(600, Ordering::SeqCst);
    let html = library_status(&h).await;
    assert!(html.contains("Could not write: The WebDAV server could not be reached."), "{html}");
    assert!(!html.contains("Next try"), "{html}");
}

/// A folder the settings refuse is reported inside the picker.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_folder_shows_in_the_picker() {
    let dir = tempfile::tempdir().unwrap();
    // Stored settings an older release could have left: a folder of an account that is gone. Every
    // change to the folders is refused until it is removed.
    let h = harness_with(dir.path(), &closed_port(), true, |st| {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let nc = r#"[{"id":"acc","label":"Home","url":"http://127.0.0.1:1/","user":"ann"}]"#;
                let lib = r#"{"dirs":[{"id":"d1","account":"gone","path":"old"}],"poll_minutes":30}"#;
                for (k, v) in [("nextcloud", nc), ("library", lib)] {
                    sqlx::query("INSERT OR REPLACE INTO setting (key, value, updated_at) VALUES (?, ?, 0)")
                        .bind(k)
                        .bind(v)
                        .execute(st.store.pool())
                        .await
                        .unwrap();
                }
                st.settings = libreboox::settings::Settings::load(&st.store).await.unwrap();
            });
        });
    })
    .await;
    let html =
        h.fragment("/integrations/library/dirs/batch", &batch("acc", &[("Books", "read_only")], &[0], &[])).await;
    let picker = &html[html.find("id=\"library-picker\"").expect(&html)..];
    let picker = &picker[..picker.find("id=\"library-checks\"").unwrap_or(picker.len())];
    assert!(picker.contains("Choose a WebDAV account and a folder that is not listed yet."), "{html}");
}

/// Changing a listed folder's mode or subfolders answers the folder list and the status only, so a
/// half-chosen browse in the picker stays.
#[tokio::test]
async fn changing_a_listed_folder_keeps_the_picker() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "Books", false).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let page = h.page("/integrations").await;
    assert!(page.contains(&format!("hx-post=\"/integrations/library/dirs/{id}/mode\"")), "{page}");
    assert!(page.contains("hx-target=\"#library-dirs\""), "{page}");
    for (uri, body) in [
        (format!("/integrations/library/dirs/{id}/mode"), form(&[("mode", "write_back")])),
        (format!("/integrations/library/dirs/{id}/subfolders"), form(&[("subfolders", "on")])),
    ] {
        let html = h.fragment(&uri, &body).await;
        assert!(html.trim_start().starts_with("<ul id=\"library-dirs\""), "{html}");
        assert!(!html.contains("id=\"library-picker\"") && !html.contains("id=\"integrations\""), "{html}");
        assert!(html.contains("id=\"library-status\"") && html.contains("hx-swap-oob=\"true\""), "{html}");
    }
    let html = h.fragment(&format!("/integrations/library/dirs/{id}/mode"), &form(&[("mode", "read_only")])).await;
    assert!(html.contains("<option value=\"read_only\" selected>"), "the list follows: {html}");
}

/// Each block of the Library section has its heading; the picker names what Include subfolders
/// changes.
#[tokio::test]
async fn library_blocks_have_headings_and_the_picker_explains_subfolders() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let page = h.page("/integrations").await;
    let lib = library_section(&page);
    for heading in ["Folders", "Checks", "Books"] {
        assert!(lib.contains(&format!("\">{heading}</h3>")), "{heading}: {lib}");
    }
    let html = text(browse(&h, &format!("account={acc}")).await).await;
    assert!(!html.contains("(everything)"), "{html}");
    assert!(html.contains("This folder"), "{html}");
    assert!(html.contains("Without Include subfolders, only the files directly in a folder are read."), "{html}");
    // A browse can be left without adding anything.
    assert!(html.contains("hx-get=\"/integrations/library/picker\"") && html.contains(">Cancel<"), "{html}");
}

/// Each status line says what to do when Sync Gateway is not ready.
#[tokio::test]
async fn status_says_what_to_do_when_sync_gateway_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/status").await;
    assert!(
        section(&page, "Gateway admin").contains("Sync Gateway does not answer. See the deployment guide, section 2.")
    );
    assert!(section(&page, "Database configured").contains("Needs Sync Gateway first."), "{page}");
    let fake = FakeGateway::start("neocloud").await;
    fake.state.lock().unwrap().sync = "function(doc){}".into();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url, true).await;
    let db = section(&h.page("/status").await, "Database configured").to_owned();
    assert!(db.contains(">No.<") && db.contains("See the deployment guide, section 2."), "{db}");
}

/// The owner pages' own stylesheet, as the page links it.
async fn owner_css(h: &Harness) -> String {
    let page = h.page("/status").await;
    let href = page
        .split("href=\"")
        .skip(1)
        .map(|rest| &rest[..rest.find('"').unwrap()])
        .find(|href| href.contains("owner") && href.contains(".css"))
        .expect("the owner stylesheet");
    let href = href.to_owned();
    text(h.get(&href).await).await
}

/// "No." is a sentence of its own; what to do follows on its own line.
#[tokio::test]
async fn status_no_is_followed_by_its_hint_on_its_own_line() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/status").await;
    let gateway = section(&page, "Gateway admin");
    assert!(gateway.starts_with("<dt>Gateway admin</dt>\n<dd class=\"lb-lines\">"), "{gateway}");
    assert!(
        gateway.contains("<span>No.</span></span><span class=\"oc-secondary\">Sync Gateway does not answer."),
        "{gateway}"
    );
    let css = owner_css(&h).await;
    assert!(css.contains(".oc-facts > dd.lb-lines"), "{css}");
}

/// With nothing set up, each block says what is true now, and there is one way to add an account.
#[tokio::test]
async fn empty_integrations_say_where_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations").await;
    let webdav =
        &page[page.find("aria-labelledby=\"webdav\"").unwrap()..page.find("aria-labelledby=\"library\"").unwrap()];
    assert!(webdav.contains("<p>No WebDAV account yet. Add one under Library.</p>"), "{webdav}");
    assert!(!webdav.contains("<button"), "{webdav}");
    let lib = library_section(&page);
    assert!(lib.contains("No folders yet. Add a WebDAV account below, then choose its folders."), "{lib}");
    assert!(!lib.contains("Choose them below."), "{lib}");
    assert_eq!(page.matches(">Add account<").count(), 1, "{page}");
    // With an account, the folders can be chosen; the WebDAV list offers Add account, which hides
    // while the account form is open.
    h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let page = h.page("/integrations").await;
    assert!(library_section(&page).contains("No folders yet. Choose them below."), "{page}");
    assert!(page.contains("class=\"oc-form__actions lb-add-account\""), "{page}");
    let css = owner_css(&h).await;
    assert!(css.contains("#integrations:has(#library-picker details[open]) .lb-add-account"), "{css}");
}

/// The picker's browse is a block of its own under its heading.
#[tokio::test]
async fn the_browse_block_has_its_own_heading() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let html = text(browse(&h, &format!("account={acc}")).await).await;
    assert!(html.starts_with("<div id=\"library-picker\" class=\"oc-stack lb-panel\">"), "{html}");
    let heading = html.find(">Choose folders</h4>").expect(&html);
    assert!(heading < html.find("Home · ").expect(&html), "{html}");
}

/// No empty box under Books.
#[tokio::test]
async fn no_books_is_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let html = library_status(&h).await;
    assert!(html.contains("<p class=\"oc-secondary\">No books yet.</p>"), "{html}");
}

/// Each folder card says when it was checked and what went wrong; the status has no folder lines.
#[tokio::test]
async fn each_folder_card_shows_its_check() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "a", false).await;
    h.add_dir(&acc, "b", false).await;
    let ids: Vec<String> = h.settings.current().library.dirs.iter().map(|d| d.id.clone()).collect();
    let card = |page: &str, id: &str| {
        let start = page.find(&format!("id=\"lib-dir-state-{id}\"")).expect(page);
        let rest = &page[start..];
        rest[..rest.find("</span>\n").unwrap_or(rest.len())].to_owned()
    };
    let page = h.page("/integrations").await;
    assert!(card(&page, &ids[0]).contains("Not checked yet"), "{page}");
    h.store.set_dir_status(&ids[1], 1_800_000_000_000, Some("The server did not answer.")).await.unwrap();
    let page = h.page("/integrations").await;
    let b = card(&page, &ids[1]);
    assert!(
        b.contains("Checked 2027-01-15") && b.contains("oc-status--danger") && b.contains("The server did not answer."),
        "{b}"
    );
    // The status, as Check now and the poll answer it, brings each card's line out of band.
    let html = library_status(&h).await;
    let status = &html[..html.find("<span id=\"lib-dir-state-").expect(&html)];
    assert!(!status.contains("Not checked yet") && !status.contains("Read only ·"), "{status}");
    for id in &ids {
        assert!(
            html.contains(&format!("<span id=\"lib-dir-state-{id}\" class=\"lb-break\" hx-swap-oob=\"true\">")),
            "{html}"
        );
    }
}

/// Removing a folder with its books cannot be undone: the folder's name is typed first (INT-02).
#[tokio::test]
async fn removing_a_folder_with_its_books_asks_for_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "Comics/Old", false).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let page = h.page("/integrations").await;
    let lib = library_section(&page);
    assert!(lib.contains(&format!("data-oc-dialog-open=\"lib-purge-{id}\"")), "{lib}");
    let purge = &lib[lib.find(&format!("<dialog id=\"lib-purge-{id}\"")).expect(lib)..];
    let purge = &purge[..purge.find("</dialog>").unwrap()];
    assert!(purge.contains("data-oc-confirm-name=\"Old\"") && purge.contains("Type Old to confirm"), "{purge}");
    assert!(purge.contains("hx-vals=\"{&#34;books&#34;:&#34;remove&#34;}\""), "{purge}");
    assert!(purge.contains(" disabled>Remove folder and its books</button>"), "{purge}");
    // Keeping the books needs no name.
    let keep = &lib[lib.find(&format!("<dialog id=\"lib-remove-{id}\"")).unwrap()..];
    assert!(!keep[..keep.find("</dialog>").unwrap()].contains("data-oc-confirm-name"), "{keep}");
    // Without the name, or with another, nothing is removed.
    let uri = format!("/integrations/library/dirs/{id}/remove");
    for name in ["", "old", "Comics/Old"] {
        let res = h.post(&uri, &form(&[("books", "remove"), ("name", name)])).await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert!(text(res).await.contains("Type Old to confirm."));
        assert_eq!(h.settings.current().library.dirs.len(), 1);
        assert!(h.store.removals().await.unwrap().is_empty());
    }
    let res = h.post(&uri, &form(&[("books", "remove"), ("name", "Old")])).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["hx-retarget"], "#integrations");
    assert!(h.settings.current().library.dirs.is_empty());
    assert_eq!(h.store.removals().await.unwrap().len(), 1);
}

/// Browsers ask every site for `/favicon.ico` on their own, the sign-in page included: it is the
/// logo, served to anyone, and not recorded as an unknown request.
#[tokio::test]
async fn the_favicon_is_the_logo() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), false).await;
    let res = h.get("/favicon.ico").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "image/x-icon");
    assert!(res.headers().contains_key(header::CACHE_CONTROL));
    let body = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    assert!(body.starts_with(&[0, 0, 1, 0]), "an ICO file");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM unknown_request").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(n, 0);
}

/// The picker's start (account and Choose folders) has its own small heading, like the other
/// Library blocks.
#[tokio::test]
async fn the_picker_start_has_its_own_heading() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    assert!(!library_section(&h.page("/integrations").await).contains(">Add folders</h4>"));
    h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let page = h.page("/integrations").await;
    let lib = library_section(&page);
    let heading = lib.find("<h4 class=\"oc-label\" id=\"library-add\">Add folders</h4>").expect(lib);
    assert!(heading < lib.find("id=\"pick-account\"").expect(lib), "{lib}");
}
