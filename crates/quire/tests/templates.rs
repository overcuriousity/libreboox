#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The Template Hub page and the template files it links to.

use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use quire::app::{AppState, build};
use quire::settings::TemplateSource;
use tower::ServiceExt;

const HOST: &str = "quire.test";
const CSP: &str = "default-src 'none'; style-src 'self'; img-src 'self'";

async fn app(dir: &Path, templates: Option<&Path>) -> axum::Router {
    let path = dir.join("quire.toml");
    let mut toml = format!("public_url = \"https://{HOST}\"\ndata_dir = {:?}\n", dir.join("data"));
    toml.push_str("[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n");
    std::fs::write(&path, toml).unwrap();
    let cfg = quire::config::load(&path).unwrap();
    let st = AppState::open(cfg).await.unwrap();
    if let Some(t) = templates {
        st.settings.update(&st.store, |i| i.templates = TemplateSource::Local(t.to_path_buf())).await.unwrap();
    }
    build(st).await.unwrap()
}

fn get(path: &str, lang: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path).header(header::HOST, HOST);
    if let Some(l) = lang {
        b = b.header(header::ACCEPT_LANGUAGE, l);
    }
    b.body(Body::empty()).unwrap()
}

async fn fetch(app: &axum::Router, path: &str, lang: Option<&str>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let res = app.clone().oneshot(get(path, lang)).await.unwrap();
    let (p, body) = res.into_parts();
    (p.status, p.headers, body.collect().await.unwrap().to_bytes().to_vec())
}

fn text(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap()
}

#[tokio::test]
async fn hub_lists_templates_escaped() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t");
    std::fs::create_dir(&t).unwrap();
    std::fs::write(t.join("<b>.pdf"), b"x").unwrap();
    std::fs::write(t.join("Dots.PNG"), b"x").unwrap();
    std::fs::write(t.join("notes.txt"), b"x").unwrap();
    std::fs::create_dir(t.join("sub.pdf")).unwrap();
    let app = app(d.path(), Some(&t)).await;
    let (s, h, b) = fetch(&app, "/templates/hub", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
    let html = text(b);
    assert!(html.contains("&#60;b&#62;.pdf"), "{html}");
    assert!(!html.contains("<b>"), "{html}");
    assert!(html.contains("href=\"/templates/files/%3Cb%3E.pdf\""), "{html}");
    assert!(html.contains("Dots.PNG"), "{html}");
    assert!(!html.contains("notes.txt") && !html.contains("sub.pdf"), "{html}");
    // Sorted by name: "<" sorts before "D".
    assert!(html.find("&#60;b&#62;").unwrap() < html.find("Dots.PNG").unwrap());
    assert!(html.contains("<h1>Templates</h1>"), "{html}");
    assert!(html.contains("Tap a template to download it, then import it in Notes."), "{html}");
    assert!(html.contains("<html lang=\"en\">"), "{html}");
}

#[tokio::test]
async fn hub_has_no_script_and_strict_csp() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), None).await;
    let (s, h, b) = fetch(&app, "/templates/hub", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h[header::CONTENT_SECURITY_POLICY], CSP);
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(h.contains_key(header::STRICT_TRANSPORT_SECURITY));
    let html = text(b);
    assert!(!html.to_lowercase().contains("<script"), "{html}");
    assert!(!html.contains("style=") && !html.contains("<style"), "{html}");
    assert!(html.contains("No templates configured."), "{html}");
    let findings = oc_check::check_html_for(&html, &format!("https://{HOST}"));
    assert!(findings.is_empty(), "{findings:?}");
}

#[tokio::test]
async fn hub_stylesheet_is_served_from_self() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), None).await;
    let html = text(fetch(&app, "/templates/hub", None).await.2);
    let href = html.split("href=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    assert!(href.starts_with('/') && !href.starts_with("//"), "{href}");
    let (s, h, b) = fetch(&app, &href, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/css"));
    assert!(h[header::CACHE_CONTROL].to_str().unwrap().contains("max-age"));
    assert!(!b.is_empty());
}

#[tokio::test]
async fn german_accept_language_gets_german_copy() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t");
    std::fs::create_dir(&t).unwrap();
    let a = app(d.path(), Some(&t)).await;
    let html = text(fetch(&a, "/templates/hub", Some("de-DE,de;q=0.9,en;q=0.8")).await.2);
    assert!(html.contains("<html lang=\"de\">"), "{html}");
    assert!(html.contains("<h1>Vorlagen</h1>"), "{html}");
    assert!(html.contains("Tippe auf eine Vorlage, um sie herunterzuladen, und importiere sie dann in Notizen."));
    assert!(html.contains("Keine Vorlagen eingerichtet."), "{html}");
    // Only the first preference counts; anything else is English.
    for l in ["en-US,de;q=0.9", "fr", "", "dutch", "*"] {
        let html = text(fetch(&a, "/templates/hub", Some(l)).await.2);
        assert!(html.contains("<h1>Templates</h1>"), "{l}: {html}");
    }
}

#[tokio::test]
async fn file_is_served_as_attachment() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t");
    std::fs::create_dir(&t).unwrap();
    std::fs::write(t.join("Größe a.pdf"), b"%PDF-1").unwrap();
    std::fs::write(t.join("dots.PNG"), b"png").unwrap();
    let app = app(d.path(), Some(&t)).await;
    let (s, h, b) = fetch(&app, "/templates/files/Gr%C3%B6%C3%9Fe%20a.pdf", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, b"%PDF-1");
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(h[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''Gr%C3%B6%C3%9Fe%20a.pdf");
    let (s, h, _) = fetch(&app, "/templates/files/dots.PNG", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h[header::CONTENT_TYPE], "image/png");
}

#[tokio::test]
async fn file_traversal_404() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t");
    std::fs::create_dir(&t).unwrap();
    std::fs::write(t.join("ok.pdf"), b"x").unwrap();
    std::fs::write(d.path().join("secret.pdf"), b"s").unwrap();
    std::fs::write(t.join("notes.txt"), b"x").unwrap();
    std::os::unix::fs::symlink(d.path().join("secret.pdf"), t.join("link.pdf")).unwrap();
    let app = app(d.path(), Some(&t)).await;
    for p in [
        "/templates/files/..%2Fsecret.pdf",
        "/templates/files/../secret.pdf",
        "/templates/files/%2e%2e/secret.pdf",
        "/templates/files/sub/ok.pdf",
        "/templates/files/%2Fetc%2Fpasswd",
        "/templates/files/notes.txt",
        "/templates/files/link.pdf",
        "/templates/files/missing.pdf",
        "/templates/files/",
        "/templates/files/ok.pdf%00",
    ] {
        assert_eq!(fetch(&app, p, None).await.0, StatusCode::NOT_FOUND, "{p}");
    }
    assert_eq!(fetch(&app, "/templates/files/ok.pdf", None).await.0, StatusCode::OK);
    // Symlinks are not listed either.
    let html = text(fetch(&app, "/templates/hub", None).await.2);
    assert!(!html.contains("link.pdf"), "{html}");
    // No directory configured: nothing to serve.
    let d2 = tempfile::tempdir().unwrap();
    let none = self::app(d2.path(), None).await;
    assert_eq!(fetch(&none, "/templates/files/ok.pdf", None).await.0, StatusCode::NOT_FOUND);
}
