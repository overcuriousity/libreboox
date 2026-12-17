//! `Owner`: the finished app signed in as the owner, for the owner pages.
//!
//! - `Owner::new(dir, signed_in)` opens the app under `<dir>/data`, creates the owner and signs in
//!   (unless `signed_in` is false). `tweak` variants adjust the state before the router is built.
//! - `get`, `page` (a 200 that passes `oc-check`), `post` (a form, as htmx sends it) and
//!   `upload(uri, files)` (multipart, one `file` field per `(name, bytes)`).
//! - `now` is the store's clock (Unix seconds), shared: change it to move time.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use tower::ServiceExt;

pub const HOST: &str = "libreboox.test";
pub const ORIGIN: &str = "https://libreboox.test";
/// The store clock's start (Unix seconds).
pub const NOW: i64 = 1_800_000_000;
const BOUNDARY: &str = "----libreboox-test-boundary";

pub struct Owner {
    pub app: axum::Router,
    pub st: AppState,
    pub now: Arc<AtomicI64>,
    /// `<dir>/data`.
    pub data: PathBuf,
    pub cookie: String,
}

/// Writes the config for `<dir>/data`; Sync Gateway's admin API on a closed port.
pub fn config(dir: &Path) -> PathBuf {
    config_with(dir, "http://127.0.0.1:9")
}

/// As [`config`], with Sync Gateway's admin API at `admin_url`.
pub fn config_with(dir: &Path, admin_url: &str) -> PathBuf {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{admin_url}\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    path
}

impl Owner {
    pub async fn new(dir: &Path, signed_in: bool) -> Owner {
        Self::with(dir, signed_in, |_| {}).await
    }

    /// As [`Owner::new`], with a chance to adjust the state before the router is built.
    pub async fn with(dir: &Path, signed_in: bool, tweak: impl FnOnce(&mut AppState)) -> Owner {
        Self::build(dir, signed_in, "http://127.0.0.1:9", tweak).await
    }

    /// As [`Owner::new`], signed in, with Sync Gateway's admin API at `admin_url` (a `FakeGateway`).
    pub async fn with_gateway(dir: &Path, admin_url: &str) -> Owner {
        Self::build(dir, true, admin_url, |_| {}).await
    }

    async fn build(dir: &Path, signed_in: bool, admin_url: &str, tweak: impl FnOnce(&mut AppState)) -> Owner {
        let cfg = libreboox::config::load(&config_with(dir, admin_url)).unwrap();
        let mut st = AppState::open(cfg).await.unwrap();
        let now = Arc::new(AtomicI64::new(NOW));
        let clock = now.clone();
        st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        tweak(&mut st);
        let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().expect("a new owner");
        let app = build(st.clone()).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        let mut o = Owner { app, st, now, data: dir.join("data"), cookie: String::new() };
        if signed_in {
            o.cookie = o.sign_in(&password).await;
        }
        o
    }

    /// Waits until a restore started from the page has swapped the Gateway documents (`ready`) or
    /// given up (`restoring` ended): the start answers before that.
    pub async fn restore_settled(&self) {
        let ready = self.data.join("restore/ready");
        for _ in 0..500 {
            if ready.is_file() || !self.st.backup.is_restoring() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the restore did not settle");
    }

    async fn sign_in(&self, password: &str) -> String {
        let pw: String = url::form_urlencoded::byte_serialize(password.as_bytes()).collect();
        let r = Request::builder()
            .method(Method::POST)
            .uri("/auth/sign-in")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("username=owner&password={pw}&next=/")))
            .unwrap();
        let res = self.send(r).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "the first-run sign-in works");
        res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned()
    }

    pub fn req(&self, method: Method, uri: &str) -> axum::http::request::Builder {
        let mut b = Request::builder().method(method.clone()).uri(uri).header(header::HOST, HOST);
        if !self.cookie.is_empty() {
            b = b.header(header::COOKIE, &self.cookie);
        }
        if method != Method::GET && method != Method::HEAD {
            b = b.header(header::ORIGIN, ORIGIN).header("hx-request", "true");
        }
        b
    }

    pub async fn send(&self, r: Request<Body>) -> Response {
        self.app.clone().oneshot(r).await.unwrap()
    }

    pub async fn get(&self, uri: &str) -> Response {
        self.send(self.req(Method::GET, uri).header(header::ACCEPT, "text/html").body(Body::empty()).unwrap()).await
    }

    /// Status, headers and the whole body.
    pub async fn fetch(&self, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let res = self.get(uri).await;
        let (p, body) = res.into_parts();
        (p.status, p.headers, body.collect().await.unwrap().to_bytes().to_vec())
    }

    /// The page's HTML, after checking it is a 200 that passes `oc-check`.
    pub async fn page(&self, uri: &str) -> String {
        let res = self.get(uri).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{uri}: {findings:?}");
        html
    }

    pub async fn post(&self, uri: &str, form: &str) -> Response {
        let r = self
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .unwrap();
        self.send(r).await
    }

    /// The answer's HTML after checking it is a 200.
    pub async fn fragment(&self, uri: &str, form: &str) -> String {
        let res = self.post(uri, form).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        text(res).await
    }

    /// Multipart: one `file` field per `(name, bytes)`.
    pub async fn upload(&self, uri: &str, files: &[(&str, &[u8])]) -> Response {
        self.upload_body(uri, Body::from(multipart(files))).await
    }

    pub async fn upload_body(&self, uri: &str, body: Body) -> Response {
        let r = self
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
            .body(body)
            .unwrap();
        self.send(r).await
    }
}

/// A multipart body with one `file` field per `(name, bytes)`.
pub fn multipart(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut b = Vec::new();
    for (name, bytes) in files {
        b.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        b.extend_from_slice(bytes);
        b.extend_from_slice(b"\r\n");
    }
    b.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    b
}

/// The part of a multipart body before a file's bytes, and after them, for streaming one file.
pub fn multipart_frame(name: &str) -> (Vec<u8>, Vec<u8>) {
    (
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes(),
        format!("\r\n--{BOUNDARY}--\r\n").into_bytes(),
    )
}

pub async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

/// HTML character references decoded (enough for names in attributes and text).
pub fn unescape(s: &str) -> String {
    s.replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}
