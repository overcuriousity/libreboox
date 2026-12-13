#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → Tablet apps: the bundled companion shown read-only, no upload of any kind, and the
//! migration that drops previously uploaded APKs, through the finished app.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const DEBUG_CERT: &str = "d76eaed807a0094d78d858b0eaf723d3b34eb60aeaea13e911078fc9f75c4aa4";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

fn write_config(dir: &Path) -> PathBuf {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app]\ncompanion_apk = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data"),
        dir.join("share/companion.apk")
    );
    std::fs::write(&path, toml).unwrap();
    path
}

struct Harness {
    app: axum::Router,
    cookie: String,
}

async fn harness(dir: &Path) -> Harness {
    let cfg = libreboox::config::load(&write_config(dir)).unwrap();
    let st = AppState::open(cfg).await.unwrap();
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness { app, cookie: String::new() };
    let pw: String = url::form_urlencoded::byte_serialize(password.as_bytes()).collect();
    let r = h
        .req(Method::POST, "/auth/sign-in")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("username=owner&password={pw}&next=/")))
        .unwrap();
    let res = h.send(r).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    h.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    h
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

    /// The page's HTML, after checking it is a 200 that passes `oc-check`.
    async fn page(&self) -> String {
        let res = self.send(self.req(Method::GET, "/integrations/apps").body(Body::empty()).unwrap()).await;
        assert_eq!(res.status(), StatusCode::OK);
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{findings:?}");
        html
    }
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

fn bundle(dir: &Path, name: &str) -> Vec<u8> {
    let bytes = fixture(name);
    std::fs::create_dir_all(dir.join("share")).unwrap();
    std::fs::write(dir.join("share/companion.apk"), &bytes).unwrap();
    bytes
}

#[tokio::test]
async fn page_requires_sign_in_and_says_when_no_companion_is_bundled() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = harness(dir.path()).await;
    let html = h.page().await;
    assert!(html.contains("Tablet apps"), "{html}");
    assert!(html.contains(libreboox::bundled::MISSING), "{html}");
    let integ = text(h.send(h.req(Method::GET, "/integrations/tablet").body(Body::empty()).unwrap()).await).await;
    assert!(integ.contains("href=\"/integrations/apps\""), "linked from Integrations → Tablet");

    h.cookie.clear();
    let res = h.send(h.req(Method::GET, "/integrations/apps").body(Body::empty()).unwrap()).await;
    assert!(res.status().is_redirection() || res.status() == StatusCode::UNAUTHORIZED, "{}", res.status());
}

#[tokio::test]
async fn page_shows_the_bundled_companion_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let bytes = bundle(dir.path(), "companion-debug.apk");
    let html = h.page().await;
    let hash = hex::encode(Sha256::digest(&bytes));
    assert!(html.contains("0.1.0 (1)") && html.contains(&hash) && html.contains(DEBUG_CERT), "{html}");
    assert!(!html.contains(libreboox::bundled::MISSING), "{html}");
    // Nothing is uploaded here any more, and no other app is offered.
    let start = html.find("id=\"tablet-apps\"").unwrap();
    let section = &html[start..start + html[start..].find("<footer").unwrap()];
    for absent in ["<form", "type=\"file\"", "multipart", "Upload", "Remove", "<button"] {
        assert!(!section.contains(absent), "{absent}: {section}");
    }
    assert!(!html.contains("RethinkDNS"), "{html}");
}

#[tokio::test]
async fn an_unusable_bundled_file_is_explained() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    bundle(dir.path(), "unsigned.apk");
    let html = h.page().await;
    assert!(html.contains("cannot be used") && html.contains("not signed"), "{html}");
}

#[tokio::test]
async fn the_upload_and_remove_routes_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    for uri in [
        "/integrations/apps/upload/companion",
        "/integrations/apps/upload/rethinkdns",
        "/integrations/apps/companion/remove",
        "/integrations/apps/rethinkdns/remove",
        "/integrations/apps/rethinkdns/restore",
    ] {
        let r = h
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::empty())
            .unwrap();
        let status = h.send(r).await.status();
        assert!(status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED, "{uri}: {status}");
    }
}

/// A data directory as the previous release left it: both kinds uploaded, files in `apks/`.
#[tokio::test]
async fn the_migration_drops_uploaded_apks_and_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(data.join("apks")).unwrap();
    {
        let pool = oc_kit::db::connect(&data, "libreboox.sqlite").await.unwrap();
        oc_kit::db::migrate_kit(&pool).await.unwrap();
        // libreboox's migrations up to the one that made `tablet_app`.
        let old = dir.path().join("old-migrations");
        std::fs::create_dir_all(&old).unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        for e in std::fs::read_dir(&src).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            if name.as_str() <= "20261212000011_setup.sql" {
                std::fs::copy(src.join(&name), old.join(&name)).unwrap();
            }
        }
        let mut m = sqlx::migrate::Migrator::new(old.as_path()).await.unwrap();
        m.set_ignore_missing(true);
        m.run(&pool).await.unwrap();
        for (kind, package) in
            [("companion", "dev.overcuriousity.libreboox.companion"), ("rethinkdns", "com.celzero.bravedns")]
        {
            let sha = format!("{:0>64}", kind.len());
            let file = format!("{sha}.apk");
            std::fs::write(data.join("apks").join(&file), b"uploaded").unwrap();
            sqlx::query(
                "INSERT INTO tablet_app (kind, file, package, version_code, version_name, cert_sha256, sha256, uploaded_at)
                 VALUES (?, ?, ?, 1, '1', ?, ?, 0)",
            )
            .bind(kind)
            .bind(&file)
            .bind(package)
            .bind("ab".repeat(32))
            .bind(&sha)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;
    }

    let cfg = libreboox::config::load(&write_config(dir.path())).unwrap();
    let st = AppState::open(cfg).await.unwrap();
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'tablet_app'")
            .fetch_all(st.store.pool())
            .await
            .unwrap();
    assert!(tables.is_empty(), "the tablet_app table is gone");
    assert!(!data.join("apks").exists(), "the uploaded files are deleted");
}
