#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::config::Config;
use tower::ServiceExt;

const HOST: &str = "libreboox.test";

async fn app(dir: &std::path::Path) -> axum::Router {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg: Config = libreboox::config::load(&path).unwrap();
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
    assert!(html.contains("libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International."), "{html}");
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

#[tokio::test]
async fn named_libreboox() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_libreboox")).arg("--version").output().unwrap();
    assert!(String::from_utf8(out.stdout).unwrap().starts_with("libreboox "));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.path().join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().expect("first start creates the owner");
    let app = build(st)
        .await
        .unwrap()
        .layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 5000))));
    let form = format!(
        "username=owner&password={}&next=/",
        url::form_urlencoded::byte_serialize(password.as_bytes()).collect::<String>()
    );
    let req = Request::post("/auth/sign-in")
        .header(header::HOST, HOST)
        .header("hx-request", "true")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().to_owned();
    assert!(cookie.starts_with("__Host-libreboox-session="), "{cookie}");

    let cfg = libreboox::config::load(&path).unwrap();
    let cluster = libreboox::boox::cluster::cluster(&cfg, "q_00112233445566778899aabbccddeeff", "b");
    assert!(cluster["clusterId"].as_str().unwrap().starts_with("libreboox_"), "{cluster}");
}
