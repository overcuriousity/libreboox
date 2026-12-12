#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use quire::app::{AppState, build};
use quire::config::Config;
use tower::ServiceExt;

const HOST: &str = "quire.test";

async fn app(dir: &std::path::Path) -> axum::Router {
    let path = dir.join("quire.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg: Config = quire::config::load(&path).unwrap();
    build(AppState::open(cfg).await.unwrap()).await.unwrap()
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).header(header::HOST, HOST).header(header::ACCEPT, "text/html").body(Body::empty()).unwrap()
}

#[tokio::test]
async fn the_sign_in_page_is_served_under_the_strict_csp() {
    let dir = tempfile::tempdir().unwrap();
    let res = app(dir.path()).await.oneshot(get("/auth/sign-in")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let csp = res.headers().get(header::CONTENT_SECURITY_POLICY).unwrap().to_str().unwrap().to_owned();
    assert_eq!(csp, oc_kit::security::CSP);
    assert!(res.headers().contains_key(header::STRICT_TRANSPORT_SECURITY));
    let html = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(html.contains("Sign in"), "{html}");
    let findings = oc_check::check_html_for(&html, &format!("https://{HOST}"));
    assert!(findings.is_empty(), "{findings:?}");
}

#[tokio::test]
async fn the_owner_ui_sends_a_signed_out_browser_to_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let res = app(dir.path()).await.oneshot(get("/")).await.unwrap();
    assert!(res.status().is_redirection(), "{}", res.status());
    let to = res.headers().get(header::LOCATION).unwrap().to_str().unwrap();
    assert!(to.starts_with("/auth/sign-in"), "{to}");
}

#[tokio::test]
async fn healthz_answers_ok() {
    let dir = tempfile::tempdir().unwrap();
    let res = app(dir.path()).await.oneshot(get("/healthz")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_foreign_host_name_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let req = Request::get("/auth/sign-in").header(header::HOST, "evil.test").body(Body::empty()).unwrap();
    let res = app(dir.path()).await.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST);
}
