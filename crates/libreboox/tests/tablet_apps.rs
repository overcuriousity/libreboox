#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → Tablet apps: uploading, replacing and removing the companion and RethinkDNS APKs,
//! through the finished app (security stack and body limits included).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::tablet_apps::{AppKind, TabletApps};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const DEBUG_CERT: &str = "d76eaed807a0094d78d858b0eaf723d3b34eb60aeaea13e911078fc9f75c4aa4";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

struct Harness {
    app: axum::Router,
    apps: TabletApps,
    data: PathBuf,
    cookie: String,
}

fn write_config(dir: &Path) -> PathBuf {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    path
}

async fn harness(dir: &Path, undo: Duration) -> Harness {
    let cfg = libreboox::config::load(&write_config(dir)).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    st.tablet_apps = st.tablet_apps.clone().with_undo(undo);
    let apps = st.tablet_apps.clone();
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness { app, apps, data: dir.join("data"), cookie: String::new() };
    let pw: String = url::form_urlencoded::byte_serialize(password.as_bytes()).collect();
    let res = h.post("/auth/sign-in", &format!("username=owner&password={pw}&next=/")).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    h.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    h
}

const BOUNDARY: &str = "----libreboox-test-boundary";

fn multipart(filename: &str, bytes: &[u8]) -> Vec<u8> {
    let mut b = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"apk\"; filename=\"{filename}\"\r\nContent-Type: application/vnd.android.package-archive\r\n\r\n"
    )
    .into_bytes();
    b.extend_from_slice(bytes);
    b.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    b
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

    async fn post(&self, uri: &str, form: &str) -> Response {
        let r = self
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("hx-request", "true")
            .body(Body::from(form.to_owned()))
            .unwrap();
        self.send(r).await
    }

    async fn upload(&self, kind: &str, filename: &str, bytes: &[u8]) -> Response {
        let r = self
            .req(Method::POST, &format!("/integrations/apps/upload/{kind}"))
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
            .body(Body::from(multipart(filename, bytes)))
            .unwrap();
        self.send(r).await
    }

    /// The page's HTML, after checking it is a 200 that passes `oc-check`.
    async fn page(&self) -> String {
        let res = self.send(self.req(Method::GET, "/integrations/apps").body(Body::empty()).unwrap()).await;
        assert_eq!(res.status(), StatusCode::OK);
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{findings:?}");
        html
    }

    /// Every file in `data/apks`, sorted.
    fn stored(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.data.join("apks"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

#[tokio::test]
async fn page_requires_sign_in_and_lists_both_apps() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = harness(dir.path(), TabletApps::UNDO).await;
    let html = h.page().await;
    assert!(html.contains("Tablet apps") && html.contains("Companion") && html.contains("RethinkDNS"), "{html}");
    assert!(html.contains("enctype=\"multipart/form-data\""), "{html}");
    let integ = text(h.send(h.req(Method::GET, "/integrations").body(Body::empty()).unwrap()).await).await;
    assert!(integ.contains("href=\"/integrations/apps\""), "linked from Integrations");

    h.cookie.clear();
    let res = h.send(h.req(Method::GET, "/integrations/apps").body(Body::empty()).unwrap()).await;
    assert!(res.status().is_redirection() || res.status() == StatusCode::UNAUTHORIZED, "{}", res.status());
    let res = h.upload("companion", "app.apk", &fixture("companion-debug.apk")).await;
    assert!(res.status().is_redirection() || res.status() == StatusCode::UNAUTHORIZED, "{}", res.status());
    assert!(h.apps.get(AppKind::Companion).await.unwrap().is_none());
}

#[tokio::test]
async fn upload_stores_by_sha256_and_shows_version_and_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), TabletApps::UNDO).await;
    let bytes = fixture("companion-debug.apk");
    // Larger than the default 1 MiB body limit: the upload route has its own.
    assert!(bytes.len() > 1024 * 1024);
    let res = h.upload("companion", "../../evil name.apk", &bytes).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[header::LOCATION], "/integrations/apps");

    let hash = sha(&bytes);
    assert_eq!(h.stored(), vec![format!("{hash}.apk")], "named by its SHA-256, never by the upload name");
    let (info, path) = h.apps.get(AppKind::Companion).await.unwrap().unwrap();
    assert_eq!(path, h.data.join("apks").join(format!("{hash}.apk")));
    assert_eq!(info.package, "dev.overcuriousity.libreboox.companion");
    assert_eq!(info.sha256, hash);
    assert_eq!(info.cert_sha256, DEBUG_CERT);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(h.apps.get(AppKind::Rethinkdns).await.unwrap().is_none());

    let html = h.page().await;
    assert!(html.contains("0.1.0") && html.contains(&hash) && html.contains(DEBUG_CERT), "{html}");
    assert!(!html.contains("evil name"), "{html}");
    // Remove sits outside the upload form, so htmx never sends the chosen file with it.
    let remove = html.find("hx-post=\"/integrations/apps/companion/remove\"").expect("a Remove button");
    let form_end = html[..remove].rfind("</form>").expect("the upload form ends before Remove");
    assert!(html[..form_end].rfind("<form").is_some());
    assert!(html[form_end..remove].find("<form").is_none(), "Remove inside a form: {html}");
}

#[tokio::test]
async fn replacing_with_a_different_key_is_refused_and_keeps_the_stored_apk() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), TabletApps::UNDO).await;
    let first = fixture("companion-debug.apk");
    assert_eq!(h.upload("companion", "a.apk", &first).await.status(), StatusCode::SEE_OTHER);

    let res = h.upload("companion", "b.apk", &fixture("other-key.apk")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let html = text(res).await;
    assert!(html.contains("signed with a different key"), "{html}");
    assert!(oc_check::check_html_for(&html, ORIGIN).is_empty(), "the refusal is the page with a notice");
    let (info, _) = h.apps.get(AppKind::Companion).await.unwrap().unwrap();
    assert_eq!(info.sha256, sha(&first));
    assert_eq!(h.stored(), vec![format!("{}.apk", sha(&first))], "nothing new left behind");
}

#[tokio::test]
async fn replacing_with_the_same_key_removes_the_previous_file() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), TabletApps::UNDO).await;
    assert_eq!(h.upload("companion", "a.apk", &fixture("companion-debug.apk")).await.status(), StatusCode::SEE_OTHER);
    let second = fixture("same-key.apk");
    assert_eq!(h.upload("companion", "b.apk", &second).await.status(), StatusCode::SEE_OTHER);
    let (info, _) = h.apps.get(AppKind::Companion).await.unwrap().unwrap();
    assert_eq!(info.sha256, sha(&second));
    assert_eq!(h.stored(), vec![format!("{}.apk", sha(&second))]);
    // The same file again changes nothing.
    assert_eq!(h.upload("companion", "b.apk", &second).await.status(), StatusCode::SEE_OTHER);
    assert_eq!(h.stored(), vec![format!("{}.apk", sha(&second))]);
}

#[tokio::test]
async fn rethinkdns_slot_takes_only_rethinkdns() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), TabletApps::UNDO).await;
    let res = h.upload("rethinkdns", "rethink.apk", &fixture("companion-debug.apk")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let html = text(res).await;
    assert!(html.contains("com.celzero.bravedns"), "{html}");
    assert!(h.apps.get(AppKind::Rethinkdns).await.unwrap().is_none());
    assert!(h.stored().is_empty());
}

#[tokio::test]
async fn files_that_are_not_signed_apks_are_refused_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), TabletApps::UNDO).await;
    for (bytes, reason) in [
        (b"hello, not a zip".to_vec(), "not an APK"),
        (fixture("no-manifest.apk"), "no AndroidManifest.xml"),
        (fixture("unsigned.apk"), "not signed"),
    ] {
        let res = h.upload("companion", "x.apk", &bytes).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let html = text(res).await;
        assert!(html.contains(reason), "{reason}: {html}");
    }
    assert!(h.stored().is_empty());
    assert!(h.apps.get(AppKind::Companion).await.unwrap().is_none());
    assert_eq!(h.upload("companion", "x.apk", b"").await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(h.upload("phone", "x.apk", &fixture("unsigned.apk")).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bodies_over_256_mib_are_refused_and_the_limit_is_this_route_only() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), TabletApps::UNDO).await;
    let r = h
        .req(Method::POST, "/integrations/apps/upload/companion")
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
        .header(header::CONTENT_LENGTH, 256 * 1024 * 1024 + 1)
        .body(Body::from(multipart("x.apk", b"x")))
        .unwrap();
    assert_eq!(h.send(r).await.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // A body streamed without a length is cut off at the same limit (oc-kit wraps it in `Limited`).
    assert_eq!(libreboox::app::APK_UPLOAD_LIMIT, 256 * 1024 * 1024);

    // Every other owner route keeps the 1 MiB default.
    let big = format!("captive=&ntp={}", "a".repeat(2 * 1024 * 1024));
    assert_eq!(h.post("/integrations/tablet", &big).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let r = h
        .req(Method::POST, "/integrations/apps/companion/remove")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::CONTENT_LENGTH, big.len())
        .body(Body::from(big))
        .unwrap();
    assert_eq!(h.send(r).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(h.stored().is_empty());
}

#[tokio::test]
async fn remove_then_undo_and_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), Duration::from_millis(400)).await;
    let bytes = fixture("companion-debug.apk");
    let file = format!("{}.apk", sha(&bytes));
    h.upload("companion", "a.apk", &bytes).await;

    let res = h.post("/integrations/apps/companion/remove", "").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = text(res).await;
    assert!(html.contains("Undo") && html.contains("hx-post=\"/integrations/apps/companion/restore\""), "{html}");
    assert!(h.apps.get(AppKind::Companion).await.unwrap().is_none(), "gone at once");
    assert_eq!(h.stored(), vec![file.clone()], "the file stays during the window");

    assert_eq!(h.post("/integrations/apps/companion/restore", "").await.status(), StatusCode::OK);
    assert!(h.apps.get(AppKind::Companion).await.unwrap().is_some());
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(h.stored(), vec![file.clone()], "Undo keeps the file");

    h.post("/integrations/apps/companion/remove", "").await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(h.stored().is_empty(), "the file goes when the window ends");
    let html = text(h.post("/integrations/apps/companion/restore", "").await).await;
    assert!(html.contains("Undo is no longer possible"), "{html}");
    assert!(h.apps.get(AppKind::Companion).await.unwrap().is_none());
    // It can be uploaded again.
    assert_eq!(h.upload("companion", "a.apk", &bytes).await.status(), StatusCode::SEE_OTHER);
    assert!(h.apps.get(AppKind::Companion).await.unwrap().is_some());
}

#[tokio::test]
async fn a_restart_removes_leftover_and_unreferenced_files() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), TabletApps::UNDO).await;
    let keep = fixture("companion-debug.apk");
    h.upload("companion", "a.apk", &keep).await;
    std::fs::write(h.data.join("apks").join(".upload-0123.part"), b"half").unwrap();
    std::fs::write(h.data.join("apks").join(format!("{}.apk", "0".repeat(64))), b"orphan").unwrap();
    let cfg = libreboox::config::load(&dir.path().join("libreboox.toml")).unwrap();
    let st = AppState::open(cfg).await.unwrap();
    assert_eq!(h.stored(), vec![format!("{}.apk", sha(&keep))]);
    let (info, path) = st.tablet_apps.get(AppKind::Companion).await.unwrap().unwrap();
    assert_eq!(info.sha256, sha(&keep));
    assert!(path.exists());
}
