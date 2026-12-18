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
    for uri in ["/devices/abc/remove", "/devices/abc/restore"] {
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
async fn devices_page_offers_set_up_tablet_and_no_manual_enrollment() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/devices").await;
    assert_eq!(page.matches("oc-btn--primary").count(), 1, "one primary: {page}");
    assert!(
        page.contains("<form method=\"get\" action=\"/setup\"><button type=\"submit\" class=\"oc-btn oc-btn--primary\">Set up tablet</button></form>"),
        "{page}"
    );
    assert!(!page.contains("/devices/code") && !page.contains("enrollment code"), "{page}");
    let res = h.post("/devices/code", "").await;
    assert!(matches!(res.status(), StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED), "{}", res.status());
    let codes = sqlx::query_scalar!("SELECT COUNT(*) FROM enrollment").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(codes, 0);
}

#[tokio::test]
async fn integrations_links_the_block_list() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations/tablet").await;
    assert!(page.contains("The companion blocks these hosts with its filter"), "{page}");
    assert!(page.contains("href=\"/blocklist.txt\"") && page.contains("href=\"/blocklist-hosts.txt\""), "{page}");
}

/// The reference keeps its config keys, as code, and says once what the cluster entry is.
#[tokio::test]
async fn the_tablet_page_shows_code_not_backticks() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations/tablet").await;
    assert!(!page.contains('`'), "{page}");
    assert!(page.contains("<code class=\"oc-mono\">data_dir</code>"), "{page}");
    assert!(
        page.contains("The cluster entry is the tablet setting from which the BOOX apps take their server addresses.")
    );
}

#[tokio::test]
async fn overview_lists_four_areas_with_status() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations").await;
    let links = ["/integrations/library", "/integrations/templates", "/integrations/ai", "/integrations/tablet"];
    let mut at = 0;
    for l in links {
        let i = page.find(&format!("href=\"{l}\"")).unwrap_or_else(|| panic!("{l}: {page}"));
        assert!(i > at, "{l} in order: {page}");
        at = i;
    }
    assert!(page.contains(">0 books<"), "no folders: the Library line is the count alone: {page}");
    assert!(!page.contains("WebDAV folders"), "{page}");
    assert!(page.contains("No templates yet"), "{page}");
    assert!(page.contains("Off"), "the AI state: {page}");
    assert!(page.contains("companion not bundled · block list"), "{page}");
    assert!(!page.contains("Time server"), "{page}");
    // Forms live on the sub-pages now.
    let main = &page[page.find("id=\"integrations\"").unwrap()..];
    assert!(!main.contains("<form") && !main.contains("tab-ntp"), "{main}");

    // With a folder: the folder count and the last check.
    let id = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.settings
        .update(&h.store, |i| {
            i.library.dirs.push(libreboox::settings::LibraryDir {
                id: "d1".into(),
                account: id.clone(),
                path: "Books".into(),
                subfolders: false,
            })
        })
        .await
        .unwrap();
    let page = h.page("/integrations").await;
    assert!(page.contains("0 books · 1 WebDAV folder"), "{page}");
}

#[tokio::test]
/// The tablet keeps BOOX's time server and connectivity check (owner, 2026-12-14): the Tablet page
/// has no time server or connectivity check setting (its only form is the custom blocked hosts).
async fn tablet_page_has_nothing_to_set() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations/tablet").await;
    let main = &page[page.find("id=\"tablet\"").unwrap()..];
    assert!(!main.contains("tab-ntp") && !main.contains("tab-captive"), "{main}");
    assert!(page.contains("href=\"/integrations/apps\""), "{page}");
    let res = h.post("/integrations/tablet", "captive=&ntp=ntp.example.org").await;
    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn sub_pages_show_breadcrumb() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for (uri, name) in [
        ("/integrations/library", "Library"),
        ("/integrations/templates", "Templates"),
        ("/integrations/ai", "AI"),
        ("/integrations/tablet", "Tablet"),
        ("/integrations/apps", "<a href=\"/integrations/tablet\">Tablet</a> › Tablet apps"),
    ] {
        let page = h.page(uri).await;
        let crumb = format!("<a href=\"/integrations\">Integrations</a> › {name}</nav>");
        assert!(page.contains(&crumb), "{uri}: {page}");
    }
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
async fn devices_page_lists_model_and_last_sign_in_without_the_internal_account() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    assert!(h.page("/devices").await.contains("No devices yet."));
    let (_, p) = h.enroll().await;
    let account = p["account"]["account"].as_str().unwrap().to_owned();
    let page = h.page("/devices").await;
    // The per-device account is libreboox's own, meaningless to the owner: not shown.
    assert!(page.contains("Go 10.3") && !page.contains(&account), "{page}");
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
async fn remove_then_undo_restores_device() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url, true).await;
    let (id, p) = h.enroll().await;
    let companion = p["companionToken"].as_str().unwrap().to_owned();

    let res = h.post(&format!("/devices/{id}/remove"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(
        html.contains("Removed &#39;Go 10.3&#39;")
            && html.contains("can no longer reach this server")
            && html.contains("Undo"),
        "{html}"
    );
    assert!(html.contains(&format!("hx-post=\"/devices/{id}/restore\"")), "{html}");
    assert!(html.contains("data-oc-autohide"), "{html}");
    assert!(h.store.list_devices().await.unwrap()[0].revoked);
    // Revoked at once: the companion token no longer works, and the Gateway sessions were ended
    // by the same code path the companion's own revoke uses.
    let (s, _) = h.json(Method::GET, "/api/v1/companion/endpoints", Some(&companion), None).await;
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
    assert!(h.page("/devices").await.contains(">Removed<"));

    h.now.fetch_add(9, Ordering::SeqCst);
    let res = h.post(&format!("/devices/{id}/restore"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(!h.store.list_devices().await.unwrap()[0].revoked);
    let (s, _) = h.json(Method::GET, "/api/v1/companion/endpoints", Some(&companion), None).await;
    assert_eq!(s, StatusCode::OK);

    // Undo is offered for 10 s only.
    assert_eq!(h.post(&format!("/devices/{id}/remove"), "").await.status(), StatusCode::OK);
    h.now.fetch_add(11, Ordering::SeqCst);
    let res = h.post(&format!("/devices/{id}/restore"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(text(res).await.contains("Undo is no longer possible"));
    assert!(h.store.list_devices().await.unwrap()[0].revoked);

    // Revoking a revoked device changes nothing and offers no Undo.
    let res = h.post(&format!("/devices/{id}/remove"), "").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("Already removed.") && !html.contains("/restore"), "{html}");
    assert_eq!(h.post(&format!("/devices/{id}/restore"), "").await.status(), StatusCode::OK);
    assert!(h.store.list_devices().await.unwrap()[0].revoked);

    assert_eq!(h.post("/devices/nope/remove", "").await.status(), StatusCode::NOT_FOUND);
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
    let res = h.post(&format!("/devices/{id}/remove"), "").await;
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
    let empty = h.page("/requests?category=telemetry").await;
    assert!(empty.contains("No requests match this filter.") && !empty.contains("Nothing recorded"), "{empty}");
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
    // Rows exist, but none in this category: the filter is what is empty.
    sqlx::query("DELETE FROM unknown_request WHERE category = 'telemetry'").execute(h.store.pool()).await.unwrap();
    let telemetry = h.page("/requests?category=telemetry").await;
    assert!(telemetry.contains("No requests match this filter."), "{telemetry}");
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
    let gateway = section(&page, "Sync service (Sync Gateway)");
    assert!(gateway.contains("oc-status--danger") && gateway.contains(">Not reachable.<"), "{gateway}");
    let db = section(&page, "Sync database");
    assert!(db.contains("oc-status--danger") && db.contains(">Not set up for libreboox.<"), "{db}");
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
    let gateway = section(&page, "Sync service (Sync Gateway)");
    assert!(gateway.contains("oc-status--success") && gateway.contains(">Reachable<"), "{gateway}");
    let db = section(&page, "Sync database");
    assert!(db.contains("oc-status--success") && db.contains(">Set up for libreboox<"), "{db}");
    assert!(section(&page, "Stored objects").contains(">2<"), "{page}");
    assert!(section(&page, "Stored bytes").contains("2.4 MiB"), "{page}");

    fake.state.lock().unwrap().sync = "function(doc){}".into();
    let db = section(&h.page("/status").await, "Sync database").to_owned();
    assert!(db.contains(">Not set up for libreboox.<"), "{db}");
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
    assert!(section(&page, "Sync service (Sync Gateway)").contains(">Not reachable.<"));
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

/// The picker at `path` of `account`, with the selection `sel` (account, path).
async fn picker(h: &Harness, account: &str, path: &str, sel: &[(&str, &str)]) -> String {
    let mut pairs: Vec<(String, String)> = vec![("account".into(), account.into()), ("path".into(), path.into())];
    pairs.extend(sel.iter().map(|(a, p)| ("sel[]".to_owned(), format!("{a}\n{p}"))));
    let q: String = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(&pairs).finish();
    let res = h
        .send(
            h.req(Method::GET, &format!("/integrations/library/picker?{q}"))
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

/// The batch form: the selection and Include subfolders.
fn picked(sel: &[(&str, &str)], subfolders: bool) -> String {
    let mut pairs: Vec<(String, String)> = sel.iter().map(|(a, p)| ("sel[]".to_owned(), format!("{a}\n{p}"))).collect();
    pairs.push(("subfolders".into(), if subfolders { "on" } else { "off" }.into()));
    url::form_urlencoded::Serializer::new(String::new()).extend_pairs(&pairs).finish()
}

#[tokio::test]
async fn picker_shows_one_level_with_breadcrumb() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let html = picker(&h, &acc, "Books", &[]).await;
    assert!(html.contains("Notes") && html.contains("Novels"), "{html}");
    assert!(!html.contains("SciFi") && !html.contains("alpha"), "one level only: {html}");
    assert!(html.contains("This folder"), "{html}");
    assert_eq!(html.matches("class=\"lb-folder\"").count(), 2, "one open button per subfolder: {html}");
    let crumbs = &html[html.find("aria-label=\"Folder path\"").expect(&html)..];
    let crumbs = &crumbs[..crumbs.find("</nav>").unwrap()];
    let (home, books) = (crumbs.find("Home").expect(crumbs), crumbs.find("Books").expect(crumbs));
    assert!(home < books && crumbs.contains(">›</span>"), "{crumbs}");
    // Include subfolders once; nothing ticked: Add is disabled.
    assert_eq!(html.matches("name=\"subfolders\"").count(), 1, "{html}");
    assert!(html.contains("Add 0 folders</button>") && html.contains(" disabled>"), "{html}");
}

/// The `<li>` of the picker row whose text contains `name`.
fn picker_row<'a>(html: &'a str, name: &str) -> &'a str {
    let at = html.find(name).unwrap_or_else(|| panic!("{name} missing: {html}"));
    let start = html[..at].rfind("<li").expect(html);
    let end = at + html[at..].find("</li>").expect(html);
    &html[start..end]
}

#[tokio::test]
async fn picker_rows_open_folders_and_tick_apart() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    h.add_dir(&acc, "Books/Notes", false).await;
    let html = picker(&h, &acc, "Books", &[]).await;
    // A subfolder row: the checkbox, then a button that opens the folder.
    let novels = picker_row(&html, ">Novels<");
    let (tick, open) =
        (novels.find("<input type=\"checkbox\"").expect(novels), novels.find("class=\"lb-folder\"").expect(novels));
    assert!(tick < open, "{novels}");
    let button = &novels[novels[..open].rfind("<button").expect(novels)..];
    assert!(button.starts_with("<button type=\"button\" class=\"lb-folder\""), "{novels}");
    assert!(
        button.contains("data-lb-keep-open") && button.contains("hx-get=\"/integrations/library/picker?"),
        "{novels}"
    );
    assert!(button.contains("data-icon=\"folder\""), "{novels}");
    assert!(
        !button[..button.find("</button>").unwrap()].contains("<input"),
        "the checkbox is not in the button: {novels}"
    );
    // This folder: a tick, no folder icon, nothing to open.
    let here = picker_row(&html, "This folder");
    assert!(!here.contains("lb-folder\"") && !here.contains("data-icon=\"folder\""), "{here}");
    // Already listed: muted note, disabled tick, still opens.
    let notes = picker_row(&html, ">Notes<");
    assert!(notes.contains("already listed") && notes.contains(" disabled"), "{notes}");
    assert!(notes.contains("class=\"lb-folder\""), "{notes}");
    // The path starts at the account root with a home icon.
    let crumbs = &html[html.find("aria-label=\"Folder path\"").expect(&html)..];
    let crumbs = &crumbs[..crumbs.find("</nav>").unwrap()];
    assert!(crumbs.find("data-icon=\"home\"").expect(crumbs) < crumbs.find("Home").unwrap(), "{crumbs}");
    // Nothing ticked: no Selected line.
    assert!(!html.contains("Selected") && !html.contains("lb-tray"), "{html}");
    // A folder without subfolders says so.
    let empty = picker(&h, &acc, "Books/Novels/SciFi", &[]).await;
    assert!(empty.contains("No subfolders here."), "{empty}");
}

#[tokio::test]
async fn ticks_survive_moving_between_levels() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let sel = [(acc.as_str(), "Books"), (acc.as_str(), "Books/Novels/SciFi")];
    let html = picker(&h, &acc, "Books/Novels", &sel).await;
    assert!(html.contains("Selected (2)"), "{html}");
    let tray = &html[html.find("Selected (2)").unwrap()..];
    assert!(tray.contains("/Books/Novels/SciFi") && tray.contains("/Books<"), "{tray}");
    // The tick at this level shows; the other one is carried along.
    let sci = &html[..html.find(">SciFi").expect(&html)];
    assert!(sci[sci.rfind("<input").unwrap()..].contains(" checked"), "{html}");
    assert!(html.contains(&format!("type=\"hidden\" name=\"sel[]\" value=\"{acc}&#10;Books\"")), "{html}");
    assert!(html.contains("Add 2 folders</button>"), "{html}");
    // Each chip removes its folder.
    assert!(html.contains("drop="), "{html}");
    let html = h.fragment("/integrations/library/dirs/batch", &picked(&sel, false)).await;
    assert!(html.contains("Added 2 folders."), "{html}");
    let dirs = h.settings.current().library.dirs.clone();
    let paths: Vec<&str> = dirs.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(paths, ["Books", "Books/Novels/SciFi"]);
}

#[tokio::test]
async fn already_listed_folder_cannot_be_ticked() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    h.add_dir(&acc, "Books/Notes", false).await;
    let html = picker(&h, &acc, "Books", &[]).await;
    let notes = &html[..html.find(">Notes").expect(&html)];
    assert!(notes[notes.rfind("<input").unwrap()..].contains(" disabled"), "{html}");
    assert!(html.contains("already listed"), "{html}");
    // Posted anyway: nothing new.
    let html = h.fragment("/integrations/library/dirs/batch", &picked(&[(&acc, "Books/Notes")], false)).await;
    assert!(html.contains("Already listed."), "{html}");
    assert_eq!(h.settings.current().library.dirs.len(), 1);
}

#[tokio::test]
async fn batch_applies_subfolders_to_all() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let other = h.add_account("Office", &dav_down(), APP_PASSWORD).await;
    let sel = [(acc.as_str(), "alpha"), (other.as_str(), "/Comics/"), (acc.as_str(), "alpha")];
    h.fragment("/integrations/library/dirs/batch", &picked(&sel, true)).await;
    let dirs = h.settings.current().library.dirs.clone();
    assert_eq!(dirs.len(), 2, "{dirs:?}");
    assert!(dirs.iter().all(|d| d.subfolders), "{dirs:?}");
    assert_eq!(dirs[1].path, "Comics", "normalized");
    assert_eq!(dirs[1].account, other);
    // Nothing ticked; an unknown account; a path that climbs out.
    let html = h.fragment("/integrations/library/dirs/batch", &picked(&[], false)).await;
    assert!(html.contains("Tick at least one folder."), "{html}");
    let res = h.post("/integrations/library/dirs/batch", &picked(&[("nope", "x")], false)).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = h.post("/integrations/library/dirs/batch", &picked(&[(&acc, "a/../b")], false)).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(h.settings.current().library.dirs.len(), 2);
}

#[tokio::test]
async fn picker_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let (url, calls) = fake_dav_tree_recorded().await;
    let acc = h.add_account("Home", &url, APP_PASSWORD).await;
    picker(&h, &acc, "", &[]).await;
    picker(&h, &acc, "Books/Novels", &[(&acc, "Books")]).await;
    // A folder that does not exist is reported, not created.
    let html = picker(&h, &acc, "Nowhere", &[]).await;
    assert!(html.contains("oc-notice--danger"), "{html}");
    h.fragment("/integrations/library/dirs/batch", &picked(&[(&acc, "Books")], false)).await;
    let calls = calls.lock().unwrap().clone();
    assert!(!calls.is_empty() && calls.iter().all(|m| m == "PROPFIND"), "{calls:?}");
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
        self.fragment("/integrations/library/dirs/batch", &picked(&[(account, path)], subfolders)).await
    }

    /// A refused form's answer (422, swapped by htmx, its dialog stays open).
    async fn refused(&self, uri: &str, form: &str) -> String {
        let res = self.post(uri, form).await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{uri}");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{uri}: {findings:?}");
        html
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
        "/integrations/templates/upload",
        "/integrations/templates/x.pdf/remove",
    ] {
        let res = h.post(uri, "label=a&url=http%3A%2F%2Fx%2F&user=u&password=p&ntp=x").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    assert!(h.settings.current().nextcloud.is_empty());
}

#[tokio::test]
async fn added_account_password_is_never_rendered() {
    let url = fake_nextcloud().await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let empty = h.page("/integrations/library").await;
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

    seen.push(h.page("/integrations/library").await);
    seen.push(h.fragment(&format!("/integrations/webdav/{id}/test"), "").await);
    seen.push(h.fragment("/integrations/webdav/password", &form(&[("id", &id), ("password", APP_PASSWORD)])).await);
    seen.push(h.page("/integrations/library").await);
    // A failed add (bad address) does not echo the password it was given either.
    seen.push(
        h.refused(
            "/integrations/library/picker/account",
            &form(&[("label", "B"), ("url", "ftp://x/"), ("user", "u"), ("password", "other-Secret-77")]),
        )
        .await,
    );
    let page = &seen[1];
    assert!(page.contains("Home") && page.contains("ann"), "{page}");
    assert!(seen[2].contains("Working"), "{}", seen[2]);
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
    assert!(h.page("/integrations/library").await.contains("Not tested"));

    let html = h.fragment(&format!("/integrations/webdav/{id}/test"), "").await;
    assert!(html.contains("Failing"), "{html}");
    assert!(html.contains("The WebDAV server refused the user name or password."), "{html}");
    assert!(html.contains("2027-01-15 08:00"), "time of the failure: {html}");
    assert!(html.contains("oc-status--danger"), "{html}");
    assert!(!html.contains(wrong) && !html.contains("Pässword"), "{html}");
    // The state survives a reload.
    let page = h.page("/integrations/library").await;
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
async fn invalid_values_are_shown_at_their_field() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let html = h
        .refused(
            "/integrations/library/picker/account",
            &form(&[("label", "X"), ("url", "not a url"), ("user", "u"), ("password", "p")]),
        )
        .await;
    assert!(html.contains("Use an http or https address."), "{html}");
    assert_eq!(*h.settings.current(), libreboox::settings::Integrations::default());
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
            .refused(
                "/integrations/library/picker/account",
                &form(&[("label", label), ("url", url), ("user", "u"), ("password", "p")]),
            )
            .await;
        assert!(!html.contains("pw-in-url"), "{url}: {html}");
        assert!(html.contains("cloud"), "the address is shown again: {html}");
    }
    assert!(h.settings.current().nextcloud.is_empty());
    let html = h
        .refused(
            "/integrations/library/picker/account",
            &form(&[("label", "X"), ("url", "http://cloud.example/"), ("user", "u"), ("password", "p")]),
        )
        .await;
    assert!(html.contains("Plain http is accepted only for an address on your own network."), "{html}");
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

    assert_eq!(h.post(&format!("/devices/{id}/remove"), "").await.status(), StatusCode::OK);
    assert_eq!(grant_count(&h).await, 1);
    h.now.fetch_add(5, Ordering::SeqCst);
    assert_eq!(h.store.purge_revoked_grants().await.unwrap(), 0, "purged inside the Undo window");
    assert_eq!(h.post(&format!("/devices/{id}/restore"), "").await.status(), StatusCode::OK);
    assert!(!h.store.list_devices().await.unwrap()[0].revoked);
    assert_eq!(grant_count(&h).await, 1);

    assert_eq!(h.post(&format!("/devices/{id}/remove"), "").await.status(), StatusCode::OK);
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

/// The books list fragment (`#library-books`).
async fn library_books(h: &Harness) -> String {
    let res = h
        .send(
            h.req(Method::GET, "/integrations/library/books").header("hx-request", "true").body(Body::empty()).unwrap(),
        )
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    text(res).await
}

/// The Import from WebDAV section of the Library page or a fragment of it.
fn library_section(html: &str) -> &str {
    let start = html.find("aria-labelledby=\"import\"").expect("the Import section");
    &html[start..]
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
    assert!(html.contains("Its books stay in the library until deleted one by one."), "{html}");
    assert_eq!(h.settings.current().library.dirs.len(), 1);
    assert_eq!(h.post("/integrations/library/dirs/nope/remove", "").await.status(), StatusCode::NOT_FOUND);
    let books = h.store.recent_books(20).await.unwrap();
    assert_eq!(books.len(), 1);
    let page = h.page("/integrations/library").await;
    let books = &page[..page.find("aria-labelledby=\"import\"").unwrap()];
    assert!(books.contains("Dune.epub"), "in the books list: {page}");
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
    assert!(html.contains("Its books stay in the library until deleted one by one."), "{html}");
    let html = h.fragment(&format!("/integrations/library/dirs/{}/remove", ids[1]), &form(&[("books", "keep")])).await;
    assert!(html.contains("Its books stay in the library until deleted one by one."), "{html}");
    assert!(h.settings.current().library.dirs.is_empty());
    assert!(h.store.removals().await.unwrap().is_empty());
    assert_eq!(h.store.recent_books(20).await.unwrap().len(), 1);
    assert!(!html.contains("Removing books"), "{html}");
}

/// "Remove folder, keep books" has Undo: the folder comes back where it was, for 10 s.
#[tokio::test]
async fn remove_folder_keep_books_can_be_undone() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "books", true).await;
    h.add_dir(&acc, "more", false).await;
    let ids: Vec<String> = h.settings.current().library.dirs.iter().map(|d| d.id.clone()).collect();
    let html = h.fragment(&format!("/integrations/library/dirs/{}/remove", ids[0]), "").await;
    let undo = format!("hx-post=\"/integrations/library/dirs/{}/restore\"", ids[0]);
    assert!(html.contains(&undo) && html.contains(">Undo<"), "{html}");
    assert_eq!(h.settings.current().library.dirs.len(), 1);
    h.now.fetch_add(9, Ordering::SeqCst);
    h.fragment(&format!("/integrations/library/dirs/{}/restore", ids[0]), "").await;
    let dirs = h.settings.current().library.dirs.clone();
    assert_eq!(dirs.iter().map(|d| d.id.clone()).collect::<Vec<_>>(), ids, "back in its place");
    assert!(dirs[0].subfolders && dirs[0].path == "books");
    // Once only, and not after 10 s.
    let html = h.fragment(&format!("/integrations/library/dirs/{}/restore", ids[0]), "").await;
    assert!(!html.contains("no longer possible"), "still listed: {html}");
    h.fragment(&format!("/integrations/library/dirs/{}/remove", ids[1]), "").await;
    h.now.fetch_add(11, Ordering::SeqCst);
    let html = h.fragment(&format!("/integrations/library/dirs/{}/restore", ids[1]), "").await;
    assert!(html.contains("Undo is no longer possible. Add the folder again."), "{html}");
    assert_eq!(h.settings.current().library.dirs.len(), 1);
}

#[tokio::test]
async fn web_remove_dialog_two_choices() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "books", true).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let page = h.page("/integrations/library").await;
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
        let res = h.post("/integrations/library/dirs/batch", &picked(&[(account, path)], false)).await;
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
    for (name, note) in
        [("a/x1", "too_large"), ("a/x2", "too_large"), ("a/x3", "invalid"), ("b/x4", "fingerprint_taken")]
    {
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
    // Same bytes as a book in two files of folder c: one book there, one copy skipped.
    for path in ["c/Old.epub", "c/copy/Old.epub"] {
        let f = libreboox::store::library::FileRow {
            account: acc.clone(),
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
    h.settings.update(&h.store, |i| i.library.dirs[2].subfolders = true).await.unwrap();
    let html = library_books(&h).await;
    let (new, mid, old) =
        (html.find("New.pdf").unwrap(), html.find("Mid.epub").unwrap(), html.find("Old.epub").unwrap());
    assert!(new < mid && mid < old, "{html}");
    assert!(html.contains("Not added: record already used on the tablet"), "{html}");
    assert!(html.contains("Waiting"), "{html}");
    assert!(!html.contains("In library"), "the plain state is not repeated: {html}");
    assert!(!html.contains("Skipped"), "skipped files are named on their folder: {html}");
    // Each folder card names what it skipped.
    let html = library_status(&h).await;
    let card = |id: &str| {
        let start = html.find(&format!("id=\"lib-dir-state-{id}\"")).expect(&html);
        let rest = &html[start..];
        rest[..rest.find("</span><span id=").unwrap_or(rest.len())].to_owned()
    };
    let a = card(&ids[0]);
    assert!(a.contains("Skipped: 2 larger than 512 MiB (x1, x2) · 1 not a valid EPUB/PDF (x3)"), "{a}");
    let b = card(&ids[1]);
    assert!(b.contains("Skipped: 1 same fingerprint as another book (x4)"), "{b}");
    let c = card(&ids[2]);
    assert!(c.contains("1 book ·") && c.contains("Skipped: 1 same content as another file"), "{c}");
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
    assert!(
        html.contains(
            "Waiting to remove books. The sync service (Sync Gateway) is not answering; removals wait until it is back."
        ),
        "{html}"
    );
    assert!(html.contains("every 30s"), "the poll backs off: {html}");
    assert!(!html.contains("Removing books…"), "{html}");
    // Another failing step is named as such, not blamed on Sync Gateway.
    h.library.set_removal_wait(Some(libreboox::library::removal::WAIT_LOCAL.to_owned()));
    let html = library_status(&h).await;
    assert!(html.contains("Waiting to remove books. A step on this server failed (see the log); removals are tried again every minute."), "{html}");
    assert!(html.contains("every 3s"), "{html}");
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
    let page = h.page("/integrations/library").await;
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
/// file); `Books/` holds `Novels` and `Notes`; `Books/Novels/` holds `SciFi`. Needs `ann` /
/// [`APP_PASSWORD`].
async fn fake_dav_tree() -> String {
    fake_dav_tree_recorded().await.0
}

/// [`fake_dav_tree`], and the methods it was asked for.
async fn fake_dav_tree_recorded() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::extract::Request as Req;
    use axum::response::IntoResponse;
    use base64::Engine;
    const ROOT: &str = "/remote.php/dav/files/ann/";
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    async fn handle(req: Req) -> Response {
        let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("ann:{APP_PASSWORD}")));
        if req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let (here, kids): (&str, &[&str]) = match req.uri().path().strip_prefix(ROOT) {
            Some("") => ("", &["Zeta/", "alpha/", "Books/", ".hidden/", "top.pdf"]),
            Some("Books/") => ("Books/", &["Novels/", "Notes/"]),
            Some("Books/Novels/") => ("Books/Novels/", &["SciFi/"]),
            Some("Books/Novels/SciFi/") => ("Books/Novels/SciFi/", &[]),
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
    let seen = calls.clone();
    let app = axum::Router::new().fallback(move |req: Req| {
        seen.lock().unwrap().push(req.method().to_string());
        handle(req)
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}{ROOT}"), calls)
}

async fn browse(h: &Harness, query: &str) -> Response {
    h.send(
        h.req(Method::GET, &format!("/integrations/library/picker?{query}"))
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
    assert!(html.contains("Include subfolders"), "{html}");
    assert!(!html.contains("Annotations go into the file") && !html.contains("mode[]"), "no mode: {html}");
    assert!(!html.contains("class=\"lb-link\""), "the root crumb is the only one: {html}");
    // One level down: its own folders and a way back up.
    let html = text(browse(&h, &format!("account={acc}&path=Books")).await).await;
    assert!(html.contains("Notes") && html.contains("Novels"), "{html}");
    assert!(html.find("Notes").unwrap() < html.find("Novels").unwrap(), "{html}");
    assert!(html.contains("class=\"lb-link\"") && html.contains("?to=\""), "{html}");
    assert!(!html.contains("alpha"), "{html}");
    // A folder that is already listed cannot be ticked again.
    h.add_dir(&acc, "Books/Notes", false).await;
    let html = text(browse(&h, &format!("account={acc}&path=Books")).await).await;
    assert!(html.contains("already listed"), "{html}");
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
    // No account at all: the picker has nothing to browse.
    let res = browse(&h, "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(!text(res).await.contains("lib-pick-form"));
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
        .refused(
            "/integrations/library/picker/account",
            &form(&[("label", ""), ("url", &url), ("user", "ann"), ("password", APP_PASSWORD)]),
        )
        .await;
    assert!(html.contains("Enter a label."), "{html}");
    assert!(html.contains("id=\"lib-account-form\""), "the form again, in its dialog: {html}");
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

#[tokio::test]
async fn batch_add_with_subfolders() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    // Paths are normalised.
    let html = h
        .fragment("/integrations/library/dirs/batch", &picked(&[(&acc, "/Books//"), (&acc, "Notes/Work/")], false))
        .await;
    assert!(html.contains("Added 2 folders."), "{html}");
    let dirs = h.settings.current().library.dirs.clone();
    let got: Vec<_> = dirs.iter().map(|d| (d.path.as_str(), d.subfolders)).collect();
    assert_eq!(got, [("Books", false), ("Notes/Work", false)]);
    assert!(dirs.iter().all(|d| d.account == acc && !d.id.is_empty()));
    assert_ne!(dirs[0].id, dirs[1].id);
    // No folder offers a mode: WebDAV is read only.
    let page = h.page("/integrations/library").await;
    let lib = library_section(&page);
    assert!(!lib.contains("Annotations go into the file"), "{lib}");
    assert!(!lib.contains("handwriting"), "{lib}");
    // A choice without its line feed is refused.
    let bad = form(&[("sel[]", "Books")]);
    assert_eq!(h.post("/integrations/library/dirs/batch", &bad).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(h.settings.current().library.dirs.len(), 2);
}

#[tokio::test]
async fn batch_add_skips_existing() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let other = h.add_account("Work", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "Books", true).await;
    let rows = [(acc.as_str(), "Books"), (acc.as_str(), "Comics"), (acc.as_str(), "Comics/")];
    let html = h.fragment("/integrations/library/dirs/batch", &picked(&rows, false)).await;
    assert!(html.contains("Added 1 folder."), "{html}");
    let dirs = h.settings.current().library.dirs.clone();
    assert_eq!(dirs.len(), 2);
    // The listed folder keeps its settings.
    assert!(dirs[0].subfolders);
    assert_eq!(dirs[1].path, "Comics");
    // The same path on another account is another folder.
    h.add_dir(&other, "Books", false).await;
    assert_eq!(h.settings.current().library.dirs.len(), 3);
    let html = h.fragment("/integrations/library/dirs/batch", &picked(&rows[..2], false)).await;
    assert!(html.contains("Already listed."), "{html}");
    assert_eq!(h.settings.current().library.dirs.len(), 3);
}

// ---- Integrations: one way to add an account, duplicates, retries ----

/// The page has one form that adds a WebDAV account, in the `lib-account` dialog; both Add account
/// buttons open it.
#[tokio::test]
async fn one_form_adds_webdav_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for accounts in [false, true] {
        if accounts {
            h.add_account("Home", &dav_down(), APP_PASSWORD).await;
        }
        let page = h.page("/integrations/library").await;
        assert_eq!(page.matches("hx-post=\"/integrations/library/picker/account\"").count(), 1, "{page}");
        assert!(!page.contains("hx-post=\"/integrations/webdav\""), "{page}");
        let form = &page[page.find("<dialog id=\"lib-account\"").unwrap()..];
        assert!(form.contains("id=\"pk-label\""), "{form}");
        assert_eq!(page.matches("data-oc-dialog-open=\"lib-account\"").count(), 1, "{page}");
    }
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
    let html = h.refused("/integrations/library/picker/account", &body).await;
    assert!(html.contains("This WebDAV account is added already."), "{html}");
    assert_eq!(h.settings.current().nextcloud.len(), 1);
    // No app password is left behind for the refused one.
    let secrets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secret WHERE id LIKE 'nextcloud:%'")
        .fetch_one(h.store.pool())
        .await
        .unwrap();
    assert_eq!(secrets, 1);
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
    let html = h.fragment("/integrations/library/dirs/batch", &picked(&[("acc", "Books")], false)).await;
    let picker = dialog(&html, "lib-picker");
    assert!(picker.contains("Choose a WebDAV account and a folder that is not listed yet."), "{html}");
    assert!(picker.contains(" data-lb-show"), "the dialog opens with the answer: {picker}");
}

/// Changing a listed folder's subfolders answers the folder list and the status only, so a
/// half-chosen browse in the picker stays.
#[tokio::test]
async fn changing_a_listed_folder_keeps_the_picker() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "Books", false).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let page = h.page("/integrations/library").await;
    assert!(page.contains("hx-target=\"#library-dirs\""), "{page}");
    for (uri, body) in [(format!("/integrations/library/dirs/{id}/subfolders"), form(&[("subfolders", "on")]))] {
        let html = h.fragment(&uri, &body).await;
        assert!(html.trim_start().starts_with("<ul id=\"library-dirs\""), "{html}");
        assert!(!html.contains("id=\"library-picker\"") && !html.contains("id=\"integrations\""), "{html}");
        assert!(html.contains("id=\"library-status\"") && html.contains("hx-swap-oob=\"true\""), "{html}");
    }
    // The mode route is gone: WebDAV is read only.
    let res = h.post(&format!("/integrations/library/dirs/{id}/mode"), &form(&[("mode", "write_back")])).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

/// Each block of the Library section has its heading; the picker names what Include subfolders
/// changes.
#[tokio::test]
async fn library_blocks_have_headings_and_the_picker_explains_subfolders() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let page = h.page("/integrations/library").await;
    assert!(page.contains("\">Books</h2>"), "{page}");
    let lib = library_section(&page);
    for heading in ["Folders", "WebDAV accounts"] {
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
    assert!(section(&page, "Sync service (Sync Gateway)").contains(
        "Check that sync-gateway is running (systemctl status sync-gateway). See the deployment guide, section 2."
    ));
    assert!(section(&page, "Sync database").contains("The sync service has to be reachable first."), "{page}");
    let fake = FakeGateway::start("neocloud").await;
    fake.state.lock().unwrap().sync = "function(doc){}".into();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake.url, true).await;
    let db = section(&h.page("/status").await, "Sync database").to_owned();
    assert!(db.contains(">Not set up for libreboox.<") && db.contains("See the deployment guide, section 2."), "{db}");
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

/// "Not reachable." is a sentence of its own; what to do follows on its own line.
#[tokio::test]
async fn status_no_is_followed_by_its_hint_on_its_own_line() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/status").await;
    let gateway = section(&page, "Sync service (Sync Gateway)");
    assert!(gateway.starts_with("<dt>Sync service (Sync Gateway)</dt>\n<dd class=\"lb-lines\">"), "{gateway}");
    assert!(
        gateway.contains(
            "<span>Not reachable.</span></span><span class=\"oc-secondary\">Check that sync-gateway is running"
        ),
        "{gateway}"
    );
    let css = owner_css(&h).await;
    assert!(css.contains(".oc-facts > dd.lb-lines"), "{css}");
}

/// With nothing set up, the import is one line with one way to add an account.
#[tokio::test]
async fn empty_integrations_say_where_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let page = h.page("/integrations/library").await;
    let lib = library_section(&page);
    assert!(lib.contains("Import books from a WebDAV server."), "{lib}");
    assert!(!lib.contains("No folders yet"), "{lib}");
    assert_eq!(page.matches(">Add account<").count(), 2, "the button and the dialog's submit: {page}");
    // With an account, the folders can be chosen.
    h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let page = h.page("/integrations/library").await;
    assert!(library_section(&page).contains("No folders yet. Add folders to import their books."), "{page}");
}

/// The picker lives in its own dialog, titled Add folders, opened from the Folders heading.
#[tokio::test]
async fn the_browse_block_has_its_own_heading() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let page = h.page("/integrations/library").await;
    let picker = dialog(&page, "lib-picker");
    assert!(picker.contains(">Add folders</h2>") && picker.contains("id=\"library-picker\""), "{picker}");
    assert!(page.contains("data-oc-dialog-open=\"lib-picker\" hx-get=\"/integrations/library/picker\""), "{page}");
    // Browsing keeps the dialog open (owner.js).
    let src = page
        .split("src=\"")
        .skip(1)
        .map(|r| &r[..r.find('"').unwrap()])
        .find(|s| s.contains("owner") && s.contains(".js"));
    let js = text(h.get(src.expect("the owner script")).await).await;
    assert!(js.contains("data-lb-keep-open") && js.contains("stopImmediatePropagation"), "{js}");
    // Only a successful request is kept from closing it; a failed one reaches oc-kit (busy state). The
    // sender is requestConfig.elt: htmx fires the event again on the dialog once the swap removed it
    // (tests/js/owner.test.mjs checks keepOpen itself).
    assert!(js.contains("if (keepOpen(e.detail)) e.stopImmediatePropagation()"), "{js}");
    assert!(js.contains("detail.requestConfig?.elt ?? detail.elt"), "{js}");
}

/// No empty box under Books.
#[tokio::test]
async fn no_books_is_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let html = library_books(&h).await;
    let list = &html[..html.find("<div id=\"lib-summary\"").expect(&html)];
    assert_eq!(list.matches("No books yet.").count(), 1, "{html}");
    assert!(!html.contains("<ul"), "{html}");
    // The page's Books line says it once too, without a Browse books button.
    let page = h.page("/integrations/library").await;
    let summary = &page[page.find("id=\"lib-summary\"").unwrap()..];
    let summary = &summary[..summary.find("</div>").unwrap()];
    assert!(summary.contains("No books yet.") && !summary.contains("Browse books"), "{summary}");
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
    let page = h.page("/integrations/library").await;
    assert!(card(&page, &ids[0]).contains("Not checked yet"), "{page}");
    h.store.set_dir_status(&ids[1], 1_800_000_000_000, Some("The server did not answer.")).await.unwrap();
    let page = h.page("/integrations/library").await;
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
            html.contains(&format!(
                "<span id=\"lib-dir-state-{id}\" class=\"oc-stack lb-tight\" hx-swap-oob=\"true\">"
            )),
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
    let page = h.page("/integrations/library").await;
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

/// Without an account there is nothing to pick; with one, the Folders heading offers Add folders.
#[tokio::test]
async fn the_picker_start_has_its_own_heading() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    assert!(!h.page("/integrations/library").await.contains("lib-picker"));
    h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let page = h.page("/integrations/library").await;
    let lib = library_section(&page);
    let heading = lib.find(">Folders</h3>").expect(lib);
    assert!(heading < lib.find(">Add folders</span>").expect(lib), "{lib}");
}

/// `<dialog id="{id}" …>…</dialog>` in `html`.
fn dialog<'a>(html: &'a str, id: &str) -> &'a str {
    let start = html.find(&format!("<dialog id=\"{id}\"")).unwrap_or_else(|| panic!("{id}: {html}"));
    let end = start + html[start..].find("</dialog>").unwrap();
    &html[start..end]
}

#[tokio::test]
async fn folder_edit_dialog_has_no_mode() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    h.add_dir(&acc, "Books", true).await;
    let id = h.settings.current().library.dirs[0].id.clone();
    let page = h.page("/integrations/library").await;
    let edit = dialog(&page, &format!("lib-edit-{id}"));
    assert!(edit.contains("Include subfolders") && edit.contains(" checked"), "{edit}");
    assert!(edit.contains(&format!("data-oc-dialog-open=\"lib-remove-{id}\"")), "Remove opens today's dialog: {edit}");
    for gone in ["mode", "Read only", "Annotations go into the file"] {
        assert!(!edit.contains(gone), "{gone}: {edit}");
    }
    // The folder row: name, account · path, With subfolders, Edit.
    assert!(page.contains("With subfolders"), "{page}");
    assert!(page.contains(&format!("data-oc-dialog-open=\"lib-edit-{id}\"")), "{page}");
    // The header line: interval with a change dialog, and Check now.
    assert!(page.contains("every 30 minutes"), "{page}");
    let interval = dialog(&page, "lib-interval");
    assert!(interval.contains("hx-post=\"/integrations/library/interval\""), "{interval}");
    assert!(page.contains("Check now"), "{page}");
}

#[tokio::test]
async fn account_edit_dialog_has_test_replace_remove() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let id = h.add_account("Home", &dav_down(), APP_PASSWORD).await;
    let page = h.page("/integrations/library").await;
    let edit = dialog(&page, &format!("lib-account-edit-{id}"));
    assert!(edit.contains(&format!("hx-post=\"/integrations/webdav/{id}/test\"")), "{edit}");
    assert!(edit.contains("hx-post=\"/integrations/webdav/password\""), "{edit}");
    assert!(edit.contains(&format!("hx-post=\"/integrations/webdav/{id}/remove\"")), "{edit}");
    assert!(
        page.contains("libreboox only reads from these folders. It never writes, moves or deletes there."),
        "{page}"
    );
    // The add form lives in its own dialog, once.
    assert_eq!(page.matches("<dialog id=\"lib-account\"").count(), 1, "{page}");
}

#[tokio::test]
async fn tablet_pages_link_the_usb_setup_and_setup_leads_back_to_devices() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let tablet = h.page("/integrations/tablet").await;
    assert!(tablet.contains("<a href=\"/setup\">USB setup</a>"), "{tablet}");
    let apps = h.page("/integrations/apps").await;
    assert!(apps.contains("<a href=\"/setup\">USB setup</a>"), "{apps}");
    assert!(
        apps.contains(
            "<a href=\"/integrations\">Integrations</a> › <a href=\"/integrations/tablet\">Tablet</a> › Tablet apps"
        ),
        "{apps}"
    );
    let setup = h.page("/setup").await;
    assert!(setup.contains("<a href=\"/devices\">Devices</a> › Set up tablet"), "{setup}");
}

/// The poll answers 204 while nothing changed and asks the books list to reload only when books
/// changed.
#[tokio::test]
async fn status_poll_sends_only_changes() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    // A waiting removal keeps the status polling.
    h.store.insert_book(&book("b0", "Gone.epub", "published", 4)).await.unwrap();
    h.store.request_book_removal("b0", 0).await.unwrap();
    let html = library_status(&h).await;
    let url = &html[html.find("hx-get=\"").expect(&html) + 8..];
    let url = url[..url.find('"').unwrap()].replace("&amp;", "&");
    assert!(url.contains("v=") && url.contains("&b="), "{url}");
    let get = |u: String| {
        let h = &h;
        async move { h.send(h.req(Method::GET, &u).header("hx-request", "true").body(Body::empty()).unwrap()).await }
    };
    assert_eq!(get(url.clone()).await.status(), StatusCode::NO_CONTENT);
    h.store.insert_book(&book("b1", "Dune.epub", "published", 5)).await.unwrap();
    let res = get(url.clone()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["hx-trigger"], "lb-books");
    let html = text(res).await;
    assert!(html.contains("Removing books…"), "{html}");
    assert!(!html.contains("role=\"status\""), "the status line is not re-announced: {html}");
    // Only the status changed (removals now wait): no books reload.
    let url = &html[html.find("hx-get=\"").unwrap() + 8..];
    let url = url[..url.find('"').unwrap()].replace("&amp;", "&");
    h.library.set_removal_wait(Some(libreboox::library::removal::WAIT_LOCAL.to_owned()));
    let res = get(url.clone()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().get("hx-trigger").is_none());
    let html = text(res).await;
    assert!(html.contains("role=\"status\""), "the wait reason is announced: {html}");
}

#[tokio::test]
async fn picker_offers_no_unlistable_folder_and_counts_one_folder() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let acc = h.add_account("Home", &fake_dav_tree().await, APP_PASSWORD).await;
    let html = picker(&h, &acc, "Missing", &[]).await;
    assert!(!html.contains("This folder"), "a folder that cannot be listed cannot be ticked: {html}");
    let html = picker(&h, &acc, "Books", &[(acc.as_str(), "Books/Notes")]).await;
    assert!(html.contains("Add 1 folder</button>"), "{html}");
}

/// Every form that posts through htmx disables its submit button while it waits; an upload box
/// sends on change and shows its progress instead.
#[test]
fn owner_forms_show_that_they_are_busy() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
    let mut forms = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let html = std::fs::read_to_string(&path).unwrap();
        for tag in html.split("<form").skip(1).map(|rest| &rest[..rest.find('>').unwrap()]) {
            if !tag.contains("hx-post") {
                continue;
            }
            forms += 1;
            let upload = tag.contains("lb-drop") && tag.contains("data-lb-progress=");
            assert!(upload || tag.contains("hx-disabled-elt="), "{}: <form{tag}>", path.display());
        }
    }
    assert!(forms > 10, "{forms}");
}

#[tokio::test]
async fn upload_boxes_have_a_progress_bar() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for (page, id) in [("/integrations/templates", "tpl-progress"), ("/integrations/library", "lib-progress")] {
        let html = h.page(page).await;
        assert!(html.contains(&format!("data-lb-progress=\"{id}\"")), "{page}");
        let bar = &html[html.find(&format!("id=\"{id}\" hidden")).expect(page)..];
        assert!(
            bar.contains("<progress max=\"100\" value=\"0\"") && bar.contains("The upload did not finish."),
            "{bar}"
        );
    }
}

fn textarea(page: &str) -> &str {
    let at = page.find("name=\"entries\"").expect("the entries textarea");
    let body = &page[at..];
    let start = body.find('>').unwrap() + 1;
    &body[start..start + body[start..].find("</textarea>").unwrap()]
}

#[tokio::test]
async fn filter_entries_are_normalized_stored_and_shown() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let res = h.post("/integrations/tablet/blocked", "entries=ads.example.com%0A%23+note%0A%0A*.Tracker.net.").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[header::LOCATION], "/integrations/tablet?saved=1");
    assert_eq!(h.settings.current().filter.custom, ["ads.example.com", "*.tracker.net"]);
    let page = h.page("/integrations/tablet").await;
    let area = textarea(&page);
    assert!(area.contains("ads.example.com") && area.contains("*.tracker.net"), "{area}");
    let list = text(h.get("/blocklist.txt").await).await;
    assert!(!list.contains("ads.example.com") && !list.contains("tracker.net"), "{list}");
}

#[tokio::test]
async fn filter_drops_duplicates_keeping_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    h.post("/integrations/tablet/blocked", "entries=b.example%0Aa.example%0AB.example.%0Aa.example").await;
    assert_eq!(h.settings.current().filter.custom, ["b.example", "a.example"]);
}

#[tokio::test]
async fn filter_rejects_what_is_not_a_host_name() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    let res = h.post("/integrations/tablet/blocked", "entries=1.2.3.4").await;
    let page = text(res).await;
    assert!(page.contains("1.2.3.4") && page.contains("not a host name"), "{page}");
    assert!(h.settings.current().filter.custom.is_empty());
}

#[tokio::test]
async fn filter_rejects_own_host() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &closed_port(), true).await;
    for e in ["libreboox.test", "*.libreboox.test", "Test.", "*.test"] {
        let res = h.post("/integrations/tablet/blocked", &format!("entries=ads.example%0A{}", urlencode(e))).await;
        let page = text(res).await;
        assert!(page.contains("would block this server"), "{e}: {page}");
        assert!(h.settings.current().filter.custom.is_empty(), "{e}");
    }
    // A sibling host is fine.
    let res = h.post("/integrations/tablet/blocked", "entries=other.test").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
}
