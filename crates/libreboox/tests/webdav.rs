#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The WebDAV client against a fake Nextcloud (axum): PROPFIND, GET, Basic auth.

use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use libreboox::settings::NextcloudAccount;
use libreboox::webdav::{Webdav, WebdavError};

const ROOT: &str = "/remote.php/dav/files/ann/";

fn multistatus() -> String {
    let r = |href: &str, props: &str| {
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )
    };
    let dir = "<d:resourcetype><d:collection/></d:resourcetype>";
    let file = |len: u32, etag: &str| {
        format!(
            "<d:resourcetype/><d:getcontentlength>{len}</d:getcontentlength><d:getetag>&quot;{etag}&quot;</d:getetag><d:getlastmodified>Tue, 15 Nov 1994 12:45:26 GMT</d:getlastmodified>"
        )
    };
    let body = [
        r(&format!("{ROOT}Templates/"), dir),
        r(&format!("{ROOT}Templates/Sub/"), dir),
        r(&format!("{ROOT}Templates/Gr%C3%BC%C3%9Fe%20%231.pdf"), &file(12, "abc")),
        r(&format!("http://127.0.0.1{ROOT}Templates/plain.png"), &file(3, "def")),
        r(&format!("{ROOT}Templates/Sub/deep.pdf"), &file(1, "x")),
    ]
    .concat();
    format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{body}</d:multistatus>"#)
}

async fn handler(user: &'static str, pass: &'static str, req: Request) -> Response {
    let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}")));
    let got = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    if got != want {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match req.method().as_str() {
        "PROPFIND" => (StatusCode::MULTI_STATUS, multistatus()).into_response(),
        "GET" if req.uri().path().ends_with("%231.pdf") => (StatusCode::OK, "pdf bytes").into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve(user: &'static str, pass: &'static str) -> String {
    let app = Router::new().fallback(move |req: Request| handler(user, pass, req));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}{ROOT}")
}

fn account(url: &str, user: &str) -> NextcloudAccount {
    NextcloudAccount { id: "a1".into(), label: "L".into(), url: url.parse().unwrap(), user: user.into() }
}

#[tokio::test]
async fn check_ok_and_wrong_password() {
    let url = serve("ann", "secret").await;
    Webdav::new(&account(&url, "ann"), "secret").unwrap().check().await.unwrap();
    let err = Webdav::new(&account(&url, "ann"), "nope").unwrap().check().await.unwrap_err();
    assert!(matches!(err, WebdavError::Auth), "{err:?}");
}

#[tokio::test]
async fn list_returns_files_only_not_subdirs() {
    let url = serve("ann", "secret").await;
    let files = Webdav::new(&account(&url, "ann"), "secret").unwrap().list("Templates").await.unwrap();
    let mut names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["Grüße #1.pdf", "plain.png"]);
    let g = files.iter().find(|f| f.name.starts_with("Gr")).unwrap();
    assert_eq!((g.size, g.etag.as_deref()), (12, Some("\"abc\"")));
    assert_eq!(g.path, "Templates/Grüße #1.pdf");
    assert_eq!(g.modified.unwrap().unix_timestamp(), 784_903_526);
}

#[tokio::test]
async fn list_entries_returns_subfolders() {
    let url = serve("ann", "secret").await;
    let dav = Webdav::new(&account(&url, "ann"), "secret").unwrap();
    let (files, dirs) = dav.list_entries("Templates").await.unwrap();
    let mut names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["Grüße #1.pdf", "plain.png"]);
    // The folder itself and entries deeper down are not listed.
    assert_eq!(dirs, ["Templates/Sub"]);
    assert_eq!(dav.list("Templates").await.unwrap(), files);
}

#[tokio::test]
async fn list_decodes_percent_encoded_names() {
    let url = serve("ann", "secret").await;
    let dav = Webdav::new(&account(&url, "ann"), "secret").unwrap();
    let files = dav.list("Templates/").await.unwrap();
    let f = files.iter().find(|f| f.name == "Grüße #1.pdf").unwrap();
    let body = dav.get(&f.path).await.unwrap().text().await.unwrap();
    assert_eq!(body, "pdf bytes");
}

#[tokio::test]
async fn password_with_colon_and_umlaut_authenticates() {
    let url = serve("ann", "pa:ss wörd").await;
    Webdav::new(&account(&url, "ann"), "pa:ss wörd").unwrap().check().await.unwrap();
}

#[tokio::test]
async fn errors_never_contain_the_password() {
    let url = serve("ann", "right").await;
    let secret = "hunter2-Ü:x";
    let with_info = url.replacen("http://", &format!("http://ann:{secret}@"), 1);
    let dav = Webdav::new(&account(&with_info, "ann"), secret).unwrap();
    let err = dav.check().await.unwrap_err();
    let dead = Webdav::new(&account(&format!("http://ann:{secret}@127.0.0.1:1/x/"), "ann"), secret).unwrap();
    let err2 = dead.check().await.unwrap_err();
    for text in [err.to_string(), format!("{err:?}"), err2.to_string(), format!("{err2:?}"), format!("{dav:?}")] {
        assert!(!text.contains(secret) && !text.contains("hunter2"), "{text}");
        assert!(!text.to_lowercase().contains("authorization") && !text.contains("ann:"), "{text}");
    }
}

#[tokio::test]
async fn unreachable_host_times_out_quickly() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok(c) = l.accept().await {
            held.push(c); // accept, never answer
        }
    });
    let dav = Webdav::new(&account(&format!("http://{addr}/dav/"), "ann"), "p").unwrap();
    let start = Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(7), dav.check()).await;
    // `check` gives up after 6 s in total (listings keep the 30 s limit).
    assert!(r.is_ok(), "no answer within 7 s");
    assert!(r.unwrap().is_err());
    assert!(start.elapsed() < Duration::from_secs(7));
}

async fn serve_router(app: Router) -> std::net::SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
}

fn ms(responses: &str) -> String {
    format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{responses}</d:multistatus>"#)
}

fn file_resp(href: &str) -> String {
    format!(
        "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>1</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
    )
}

#[tokio::test]
async fn odd_and_foreign_entries_are_ignored() {
    let body = ms(&[
        file_resp("/dav/D/ok.pdf"),
        file_resp("/dav/Other/outside.pdf"),
        file_resp("http://evil.test/dav/D/foreign.pdf"),
        file_resp("/dav/D/a%2Fb.pdf"),
        file_resp("/dav/D/bad%FF.pdf"),
        file_resp("/dav/D/ctl%01.pdf"),
        file_resp("/dav/D/%2E%2E"),
    ]
    .concat());
    let addr = serve_router(Router::new().fallback(move || {
        let b = body.clone();
        async move { (StatusCode::MULTI_STATUS, b) }
    }))
    .await;
    let dav = Webdav::new(&account(&format!("http://{addr}/dav/"), "ann"), "p").unwrap();
    let names: Vec<_> = dav.list("D").await.unwrap().into_iter().map(|f| f.name).collect();
    assert_eq!(names, ["ok.pdf"]);
}

#[tokio::test]
async fn oversized_listing_is_a_parse_error() {
    let big = "x".repeat(5 * 1024 * 1024);
    let addr = serve_router(Router::new().fallback(move || {
        let b = big.clone();
        async move { (StatusCode::MULTI_STATUS, b) }
    }))
    .await;
    let dav = Webdav::new(&account(&format!("http://{addr}/dav/"), "ann"), "p").unwrap();
    assert!(matches!(dav.list("").await.unwrap_err(), WebdavError::Parse));
}

#[tokio::test]
async fn forbidden_is_not_reported_as_bad_credentials() {
    let addr = serve_router(Router::new().fallback(|| async { StatusCode::FORBIDDEN })).await;
    let dav = Webdav::new(&account(&format!("http://{addr}/dav/"), "ann"), "p").unwrap();
    let e = dav.check().await.unwrap_err();
    assert!(matches!(e, WebdavError::Forbidden), "{e:?}");
}

#[tokio::test]
async fn same_origin_redirect_is_followed() {
    let app = Router::new()
        .route("/dav", axum::routing::any(|| async { (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, "/dav/")]) }))
        .fallback(|| async { (StatusCode::MULTI_STATUS, ms("")) });
    let addr = serve_router(app).await;
    let dav = Webdav::new(&account(&format!("http://{addr}/dav"), "ann"), "p").unwrap();
    // The client appends the slash itself, so force the redirect through a file get as well.
    dav.check().await.unwrap();
    let app = Router::new()
        .route("/dav/f", axum::routing::get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/dav/g")]) }))
        .route("/dav/g", axum::routing::get(|| async { "moved" }));
    let addr = serve_router(app).await;
    let dav = Webdav::new(&account(&format!("http://{addr}/dav/"), "ann"), "p").unwrap();
    assert_eq!(dav.get("f").await.unwrap().text().await.unwrap(), "moved");
}

#[tokio::test]
async fn redirect_off_origin_is_an_error_and_no_credentials_follow() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let seen_auth = Arc::new(AtomicBool::new(false));
    let seen = seen_auth.clone();
    let other = serve_router(Router::new().fallback(move |req: Request| {
        let seen = seen.clone();
        async move {
            if req.headers().contains_key(header::AUTHORIZATION) {
                seen.store(true, Ordering::SeqCst);
            }
            StatusCode::OK
        }
    }))
    .await;
    let target = format!("http://localhost:{}/x", other.port());
    let addr = serve_router(Router::new().fallback(move || {
        let t = target.clone();
        async move { (StatusCode::FOUND, [(header::LOCATION, t)]) }
    }))
    .await;
    let dav = Webdav::new(&account(&format!("http://{addr}/dav/"), "ann"), "p").unwrap();
    assert!(matches!(dav.check().await.unwrap_err(), WebdavError::Redirect));
    assert!(!seen_auth.load(Ordering::SeqCst), "Authorization reached the other origin");
}

#[tokio::test]
async fn secrets_roundtrip() {
    let d = tempfile::tempdir().unwrap();
    let store = libreboox::store::Store::open(d.path()).await.unwrap();
    let id = libreboox::webdav::secret_id("a1");
    assert_eq!(store.secret(&id).await.unwrap(), None);
    store.set_secret(&id, "one").await.unwrap();
    store.set_secret(&id, "two").await.unwrap();
    assert_eq!(store.secret(&id).await.unwrap().as_deref(), Some("two"));
    store.delete_secret(&id).await.unwrap();
    assert_eq!(store.secret(&id).await.unwrap(), None);
}

/// WebDAV stays read only: the client lists and downloads, nothing else (owner, 2026-12-13).
#[tokio::test]
async fn client_sends_only_propfind_and_get() {
    use std::sync::{Arc, Mutex};
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let app = Router::new().fallback(move |req: Request| {
        let log = log.clone();
        async move {
            log.lock().unwrap().push(req.method().as_str().to_owned());
            handler("ann", "secret", req).await
        }
    });
    let addr = serve_router(app).await;
    let dav = Webdav::new(&account(&format!("http://{addr}{ROOT}"), "ann"), "secret").unwrap();
    dav.check().await.unwrap();
    dav.list("Templates").await.unwrap();
    dav.list_entries("Templates").await.unwrap();
    let _ = dav.stat("Templates/plain.png").await;
    let _ = dav.get("Templates/Gr%C3%BC%C3%9Fe%20%231.pdf").await;
    let methods = seen.lock().unwrap().clone();
    assert!(!methods.is_empty());
    assert!(methods.iter().all(|m| m == "PROPFIND" || m == "GET"), "{methods:?}");
    let src = include_str!("../src/webdav.rs");
    for verb in ["Method::PUT", "\"MKCOL\"", "Method::DELETE", "\"MOVE\"", "\"COPY\"", "\"PROPPATCH\"", "put_if_match"]
    {
        assert!(!src.contains(verb), "the WebDAV client must not offer {verb}");
    }
}
