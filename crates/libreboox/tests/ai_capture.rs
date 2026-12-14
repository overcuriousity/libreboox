#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → AI → Capture: the owner's temporary record of the tablet's AI requests and answers,
//! through the finished app.

mod support;

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use libreboox::ai::capture::{self, Dir, Entry};
use libreboox::app::{AppState, build};
use libreboox::settings::{AI_FILES_KEY, AI_KEY};
use serde_json::Value;
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const KEY: &str = "sk-secret-1";
const FILES_KEY: &str = "fk-secret-2";
const BEARER: &str = "device-bearer-3";
const NOW: i64 = 1_800_000_000;
const BANNER: &str = "AI capture is on until";

struct Harness {
    app: axum::Router,
    st: AppState,
    cookie: String,
    now: Arc<AtomicI64>,
    data: PathBuf,
}

async fn open(dir: &Path) -> AppState {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap()
}

async fn harness(dir: &Path) -> Harness {
    let data = dir.join("data");
    let mut st = open(dir).await;
    let now = Arc::new(AtomicI64::new(NOW));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st.clone()).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness { app, st, cookie: String::new(), now, data };
    let form = format!("username=owner&password={}&next=/", enc(&password));
    let r = h
        .req(Method::POST, "/auth/sign-in")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let res = h.send(r).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    h.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    h
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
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

    /// A page, after checking it is a 200 that passes `oc-check`.
    async fn page(&self, uri: &str) -> String {
        let r = self.req(Method::GET, uri).header(header::ACCEPT, "text/html").body(Body::empty());
        let res = self.send(r.unwrap()).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{uri}: {findings:?}");
        html
    }

    /// A form's answer on the AI page: a 200 htmx fragment, not cached, that passes `oc-check`.
    async fn fragment(&self, uri: &str, body: &str) -> String {
        self.fragment_from("/integrations/ai", uri, body).await
    }

    /// [`Harness::fragment`], sent from the page `from`.
    async fn fragment_from(&self, from: &str, uri: &str, body: &str) -> String {
        let r = self
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("hx-request", "true")
            .header("hx-current-url", format!("{ORIGIN}{from}"))
            .body(Body::from(body.to_owned()))
            .unwrap();
        let res = self.send(r).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{uri}: {findings:?}");
        html
    }

    async fn turn(&self, on: bool) -> String {
        self.fragment("/integrations/ai/capture", if on { "capture=on" } else { "capture=off" }).await
    }

    fn dir(&self) -> PathBuf {
        self.data.join("ai-capture")
    }

    fn files(&self) -> Vec<PathBuf> {
        match std::fs::read_dir(self.dir()) {
            Ok(rd) => rd.map(|e| e.unwrap().path()).collect(),
            Err(_) => vec![],
        }
    }

    /// Every captured line, parsed.
    fn lines(&self) -> Vec<Value> {
        let mut out = vec![];
        for f in self.files() {
            for l in std::fs::read_to_string(f).unwrap().lines() {
                out.push(serde_json::from_str(l).unwrap());
            }
        }
        out
    }

    fn raw(&self) -> String {
        self.files().into_iter().map(|f| std::fs::read_to_string(f).unwrap()).collect()
    }
}

fn entry(body: &str) -> Entry {
    Entry {
        route: "service/ai/sendMessageWithStream",
        dir: Dir::FromTablet,
        status: None,
        headers: vec![
            ("Content-Type".into(), "application/json".into()),
            ("Authorization".into(), format!("Bearer {BEARER}")),
            ("accountId".into(), "acc-77".into()),
            ("deviceUniqueId".into(), "dev-88".into()),
            ("mac".into(), "aa:bb:cc:dd:ee:ff".into()),
            ("buildid".into(), "build-99".into()),
            ("Cookie".into(), "s=1".into()),
            ("language".into(), "en".into()),
        ],
        body: capture::Body::Json(Bytes::from(body.to_owned())),
    }
}

#[tokio::test]
async fn capture_is_off_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    assert!(h.st.settings.current().ai.capture_until.is_none());
    assert!(!h.st.ai.capture.active(NOW));
    capture::record(&h.st, entry(r#"{"q":"hi"}"#)).await;
    assert!(!h.dir().exists());
    let html = h.page("/integrations/ai").await;
    assert!(!html.contains(BANNER), "{html}");
    assert!(html.contains("Turn on"), "{html}");
}

#[tokio::test]
async fn capture_on_writes_jsonl_0600() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let html = h.turn(true).await;
    assert!(html.contains("Turn off"), "{html}");
    assert_eq!(h.st.settings.current().ai.capture_until, Some(NOW + 86_400));
    assert!(h.st.ai.capture.active(NOW));
    capture::record(&h.st, entry(r#"{"q":"hello"}"#)).await;
    let mut out = entry("");
    out.dir = Dir::ToTablet;
    out.status = Some(200);
    out.headers = vec![("content-type".into(), "text/event-stream".into())];
    out.body = capture::Body::Text("data: {\"text\":\"hi\"}\n\n".into());
    capture::record(&h.st, out).await;

    let files = h.files();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_str().unwrap().to_owned();
    assert!(name.ends_with(".jsonl") && name.len() == "YYYY-MM-DD.jsonl".len(), "{name}");
    assert_eq!(std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(h.dir()).unwrap().permissions().mode() & 0o777, 0o700);
    let lines = h.lines();
    assert_eq!(lines.len(), 2);
    let a = &lines[0];
    assert!(a["at"].as_i64().unwrap() > 1_000_000_000_000, "milliseconds: {a}");
    assert_eq!(a["route"], "service/ai/sendMessageWithStream");
    assert_eq!(a["dir"], "from_tablet");
    assert_eq!(a["status"], Value::Null);
    assert_eq!(a["body"]["q"], "hello");
    let b = &lines[1];
    assert_eq!(b["dir"], "to_tablet");
    assert_eq!(b["status"], 200);
    assert_eq!(b["body"], "data: {\"text\":\"hi\"}\n\n");

    // Large, multipart, audio and book bodies are left out, with their size.
    let mut big = entry(&format!("{{\"q\":\"{}\"}}", "x".repeat(256 * 1024)));
    big.route = "big";
    capture::record(&h.st, big).await;
    for (route, ct) in
        [("multi", "multipart/form-data; boundary=x"), ("audio", "audio/mpeg"), ("book", "application/epub+zip")]
    {
        let mut e = entry("");
        e.route = route;
        e.headers = vec![("content-type".into(), ct.into())];
        e.body = capture::Body::of(ct, &Bytes::from_static(b"PK\x03\x04 bytes"));
        capture::record(&h.st, e).await;
    }
    let lines = h.lines();
    assert_eq!(lines.len(), 6);
    for l in &lines[2..] {
        assert!(l["body"]["omitted"]["bytes"].as_u64().unwrap() > 0, "{l}");
    }
    assert_eq!(lines[3]["body"]["omitted"]["content_type"], "multipart/form-data; boundary=x");
    assert!(!h.raw().contains("PK"));

    // Turned off: nothing more is written, and the files are deleted.
    let html = h.turn(false).await;
    assert!(html.contains("Turn on"), "{html}");
    assert!(h.st.settings.current().ai.capture_until.is_none());
    capture::record(&h.st, entry("{}")).await;
    assert!(h.files().is_empty());
}

#[tokio::test]
async fn capture_drops_identifying_headers() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    let mut e = entry(r#"{"q":"hi","accountId":"acc-77","nested":{"deviceUniqueId":"dev-88"}}"#);
    e.headers.push(("Accept".into(), "*/*".into()));
    e.headers.push(("version".into(), "3.5".into()));
    e.headers.push(("device-lang".into(), "de".into()));
    capture::record(&h.st, e).await;
    let l = &h.lines()[0];
    let headers = l["headers"].as_object().unwrap();
    let mut names: Vec<&str> = headers.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(names, ["accept", "content-type", "device-lang", "language", "version"]);
    assert_eq!(headers["content-type"], "application/json");
    let raw = h.raw();
    for s in ["acc-77", "dev-88", "aa:bb:cc", "build-99", "s=1", BEARER, "uthorization"] {
        assert!(!raw.contains(s), "{s} in {raw}");
    }
    // Identifying body fields keep their name, not their value.
    assert_eq!(l["body"]["q"], "hi");
    assert_eq!(l["body"]["accountId"], "[removed]");
    assert_eq!(l["body"]["nested"]["deviceUniqueId"], "[removed]");
}

#[tokio::test]
async fn capture_never_holds_keys() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.st.store.set_secret(AI_KEY, KEY).await.unwrap();
    h.st.store.set_secret(AI_FILES_KEY, FILES_KEY).await.unwrap();
    h.turn(true).await;
    capture::record(&h.st, entry(&format!(r#"{{"q":"my key is {KEY}"}}"#))).await;
    let mut doc = entry("");
    doc.dir = Dir::ToTablet;
    doc.status = Some(200);
    doc.body = capture::Body::Json(Bytes::from(format!(
        r#"{{"data":{{"aliyunAI":{{"apiKey":"{FILES_KEY}","k":"{FILES_KEY}"}}}}}}"#
    )));
    capture::record(&h.st, doc).await;
    let mut t = entry("");
    t.body = capture::Body::Text(format!("Bearer {KEY} and {FILES_KEY}"));
    capture::record(&h.st, t).await;
    let raw = h.raw();
    assert_eq!(h.lines().len(), 3);
    for s in [KEY, FILES_KEY, BEARER] {
        assert!(!raw.contains(s), "{s} in {raw}");
    }
    assert!(raw.contains("my key is [removed]"), "{raw}");
}

#[tokio::test]
async fn capture_turns_itself_off_after_24h() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    assert!(h.page("/devices").await.contains(BANNER));
    h.now.store(NOW + 86_399, Ordering::SeqCst);
    assert!(h.st.ai.capture.active(NOW + 86_399));
    capture::record(&h.st, entry("{}")).await;
    assert_eq!(h.files().len(), 1);
    h.now.store(NOW + 86_401, Ordering::SeqCst);
    assert!(!h.st.ai.capture.active(NOW + 86_401));
    capture::record(&h.st, entry("{}")).await;
    // The banner's own poll finds capture over: it empties, and the files are deleted.
    let r = h.req(Method::GET, "/integrations/ai/capture/banner").header("hx-request", "true");
    let banner = text(h.send(r.body(Body::empty()).unwrap()).await).await;
    assert_eq!(banner, "<div id=\"ai-capture-alert\"></div>");
    assert!(!h.dir().exists(), "{:?}", h.files());
    let html = h.page("/integrations/ai").await;
    assert!(!html.contains(BANNER), "{html}");
    assert!(html.contains("Turn on"), "{html}");
}

#[tokio::test]
async fn files_left_after_capture_are_deleted_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    capture::record(&h.st, entry("{}")).await;
    // Capture ends while libreboox is stopped (the restarted app runs on the real clock).
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(1_000)).await.unwrap();
    let data = h.data.clone();
    assert!(data.join("ai-capture").exists());
    drop(h);
    let st = open(dir.path()).await;
    let _app = build(st).await.unwrap();
    assert!(!data.join("ai-capture").exists());
}

#[tokio::test]
async fn turn_off_deletes_the_files_and_undo_turns_capture_back_on() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    capture::record(&h.st, entry(r#"{"q":"one"}"#)).await;
    let r = h.turn(false).await;
    assert!(r.contains("Capture off, its files removed") && r.contains("Undo"), "{r}");
    assert!(!h.dir().exists());
    assert!(h.st.settings.current().ai.capture_until.is_none());
    let token = r.split("/integrations/ai/capture/restore/").nth(1).unwrap().split('"').next().unwrap().to_owned();
    h.now.store(NOW + 60, Ordering::SeqCst);
    let r = h.fragment(&format!("/integrations/ai/capture/restore/{token}"), "").await;
    assert!(r.contains(BANNER), "the banner comes back: {r}");
    assert_eq!(h.st.settings.current().ai.capture_until, Some(NOW + 86_400), "until it would have ended");
    assert_eq!(h.lines().len(), 1);

    // Undo of a Remove files after capture ended would keep files past their capture: refused.
    let r = h.fragment("/integrations/ai/capture/remove", "").await;
    let token = r.split("/integrations/ai/capture/restore/").nth(1).unwrap().split('"').next().unwrap().to_owned();
    h.now.store(NOW + 86_401, Ordering::SeqCst);
    let r = h.fragment(&format!("/integrations/ai/capture/restore/{token}"), "").await;
    assert!(r.contains("no longer possible"), "{r}");
    assert!(!h.dir().exists());
}

#[tokio::test]
async fn turn_off_on_the_ai_page_also_answers_its_section() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    let html = h.fragment("/integrations/ai/capture", "capture=off").await;
    assert!(html.contains("<section id=\"ai-capture\"") && html.contains("Turn on"), "{html}");
}

#[tokio::test]
async fn capture_stops_at_64_mib() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    assert_eq!(capture::LIMIT, 64 * 1024 * 1024);
    h.st.ai.capture.set_limit(400);
    h.turn(true).await;
    capture::record(&h.st, entry(r#"{"q":"one"}"#)).await;
    assert_eq!(h.lines().len(), 1);
    for _ in 0..5 {
        capture::record(&h.st, entry(r#"{"q":"more"}"#)).await;
    }
    let size: u64 = h.files().iter().map(|f| std::fs::metadata(f).unwrap().len()).sum();
    assert!(size <= 400, "{size}");
    let n = h.lines().len();
    assert!(n < 6, "{n}");
    assert!(!h.st.ai.capture.active(NOW));
    let html = h.page("/integrations/ai").await;
    assert!(html.contains("Full"), "{html}");
    // Still announced: capture stays on until the owner turns it off or it ends; the banner says
    // that nothing more is written.
    assert!(html.contains(BANNER), "{html}");
    assert!(html.contains("but full: nothing more is written"), "{html}");
    capture::record(&h.st, entry("{}")).await;
    assert_eq!(h.lines().len(), n);
}

#[tokio::test]
async fn banner_on_every_owner_page_while_on() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    for uri in ["/devices", "/integrations", "/status", "/requests", "/account", "/integrations/ai"] {
        assert!(!h.page(uri).await.contains(BANNER), "{uri}");
    }
    h.turn(true).await;
    // NOW + 86 400 is 2027-01-16 08:00 UTC.
    for uri in ["/devices", "/integrations", "/status", "/requests", "/account", "/integrations/ai"] {
        let html = h.page(uri).await;
        assert!(
            html.contains("AI capture is on until 2027-01-16 08:00 UTC. Its files are deleted when it ends."),
            "{uri}: {html}"
        );
        assert!(html.contains("Turn off"), "{uri}");
        // The banner asks for itself again, so it goes when capture ends without a reload.
        assert!(html.contains("hx-get=\"/integrations/ai/capture/banner\" hx-trigger=\"every 60s\""), "{uri}");
    }
    // The banner's Turn off on another page answers the banner out of band, not the AI page's
    // section, which that page does not have.
    let r = h.fragment_from("/status", "/integrations/ai/capture", "capture=off").await;
    assert!(r.contains("id=\"ai-capture-alert\" hx-swap-oob=\"true\""), "{r}");
    assert!(!r.contains(BANNER), "{r}");
    assert!(!r.contains("id=\"ai-capture\""), "{r}");
    assert!(h.st.settings.current().ai.capture_until.is_none());
    assert!(!h.page("/status").await.contains(BANNER));

    // Signed out, nothing changes.
    let mut h = h;
    h.cookie.clear();
    for uri in ["/integrations/ai/capture", "/integrations/ai/capture/remove", "/integrations/ai/capture/restore/x"] {
        let r = h
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("capture=on"))
            .unwrap();
        assert_eq!(h.send(r).await.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    assert!(h.st.settings.current().ai.capture_until.is_none());
}

#[tokio::test]
async fn delete_removes_files() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    capture::record(&h.st, entry(r#"{"q":"one"}"#)).await;
    assert!(h.page("/integrations/ai").await.contains("Remove files"));
    let r = h.fragment("/integrations/ai/capture/remove", "").await;
    assert!(r.contains("Undo"), "{r}");
    assert!(!h.dir().exists());
    let token = r.split("/integrations/ai/capture/restore/").nth(1).unwrap().split('"').next().unwrap().to_owned();

    // Undo puts the files back, beside anything written since.
    capture::record(&h.st, entry(r#"{"q":"two"}"#)).await;
    h.fragment(&format!("/integrations/ai/capture/restore/{token}"), "").await;
    let qs: Vec<String> = h.lines().iter().map(|l| l["body"]["q"].as_str().unwrap().to_owned()).collect();
    assert_eq!(qs.len(), 2, "{qs:?}");
    assert!(qs.contains(&"one".into()) && qs.contains(&"two".into()), "{qs:?}");
    let again = h.fragment(&format!("/integrations/ai/capture/restore/{token}"), "").await;
    assert!(again.contains("no longer possible"), "{again}");

    // The size limit counts again from nothing after a delete.
    h.fragment("/integrations/ai/capture/remove", "").await;
    assert!(!h.dir().exists());
    capture::record(&h.st, entry(r#"{"q":"three"}"#)).await;
    assert_eq!(h.lines().len(), 1);
    let html = h.page("/integrations/ai").await;
    assert!(html.contains("Remove files"), "{html}");

    // A deletion still waiting for its Undo window when libreboox stops is finished at the next start.
    h.fragment("/integrations/ai/capture/remove", "").await;
    let pending: Vec<_> = std::fs::read_dir(&h.data)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("ai-capture"))
        .collect();
    // This deletion and the one before still wait for their Undo windows.
    assert_eq!(pending.len(), 2, "{pending:?}");
    assert!(!h.dir().exists());
    let data = h.data.clone();
    drop(h);
    let _st = open(dir.path()).await;
    let left: Vec<_> = std::fs::read_dir(&data)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("ai-capture"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn write_error_turns_capture_off() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    // A file where the folder belongs: the day file cannot be created.
    std::fs::write(h.dir(), b"").unwrap();
    let logs = support::logs::capture();
    capture::record(&h.st, entry(r#"{"q":"one"}"#)).await;
    capture::record(&h.st, entry(r#"{"q":"two"}"#)).await;
    assert!(h.st.settings.current().ai.capture_until.is_none());
    assert!(!h.st.ai.capture.active(NOW));
    let log = logs.text();
    assert_eq!(log.matches("AI capture turned off").count(), 1, "{log}");
    assert!(!log.contains("ai-capture") && !log.contains("one"), "error kind only: {log}");
    let html = h.page("/integrations/ai").await;
    assert!(html.contains("Stopped: a file could not be written."), "{html}");
    assert!(!html.contains(BANNER), "{html}");
}

/// Records `body` as text of `content_type` and returns the line.
async fn record_text(h: &Harness, content_type: &str, body: &str, extra: &[(&str, &str)]) -> Value {
    let mut e = entry("");
    e.headers = vec![("content-type".into(), content_type.into())];
    e.headers.extend(extra.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
    e.body = capture::Body::Text(body.into());
    let before = h.lines().len();
    capture::record(&h.st, e).await;
    let lines = h.lines();
    assert_eq!(lines.len(), before + 1);
    lines[before].clone()
}

#[tokio::test]
async fn form_ndjson_and_sse_bodies_are_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    let form =
        record_text(&h, "application/x-www-form-urlencoded", "q=hi&access_token=v-form-1&Session-Id=v-form-2", &[])
            .await;
    let body = form["body"].as_str().unwrap();
    assert!(body.contains("q=hi"), "{body}");
    let nd = record_text(
        &h,
        "application/x-ndjson",
        "{\"sessionId\":\"v-nd-1\",\"n\":1}\n{\"x\":{\"jwt\":\"v-nd-2\"}}\n",
        &[],
    )
    .await;
    assert!(nd["body"].as_str().unwrap().contains("\"n\":1"), "{nd}");
    let sse = record_text(
        &h,
        "text/event-stream",
        "data: {\"refreshToken\":\"v-sse-1\",\"text\":\"hi\"}\n\nevent: x token=v-sse-2&ok=1\ndata: {\"broken\":\"x\",\"sign\":\"v-sse-3\"\n\ndata: [DONE]\n\n",
        &[],
    )
    .await;
    let s = sse["body"].as_str().unwrap();
    assert!(s.contains("\"text\":\"hi\"") && s.contains("ok=1") && s.contains("[DONE]"), "{s}");
    let raw = h.raw();
    for v in ["v-form-1", "v-form-2", "v-nd-1", "v-nd-2", "v-sse-1", "v-sse-2", "v-sse-3"] {
        assert!(!raw.contains(v), "{v} in {raw}");
    }
}

#[tokio::test]
async fn request_header_values_and_bearer_tokens_are_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    let headers = [
        ("Authorization", "Bearer v-hdr-bearer"),
        ("Cookie", "sid=v-hdr-cookie; theme=dark"),
        ("X-Auth-Token", "v-hdr-xtoken"),
        ("accountId", "v-hdr-account"),
    ];
    let body = "auth v-hdr-bearer cookie v-hdr-cookie x v-hdr-xtoken acc v-hdr-account; \
                other Authorization: Bearer v-generic-1 and bearer\tv-generic-2";
    let l = record_text(&h, "text/plain", body, &headers).await;
    let s = l["body"].as_str().unwrap();
    assert!(s.starts_with("auth [removed]"), "{s}");
    // A kept header holding a request secret is scrubbed too.
    let l2 =
        record_text(&h, "text/plain", "x", &[("language", "v-hdr-xtoken"), ("X-Auth-Token", "v-hdr-xtoken")]).await;
    assert_eq!(l2["headers"]["language"], "[removed]");
    // The content type of an omitted body is scrubbed.
    let mut e = entry("");
    e.headers = vec![("X-Auth-Token".into(), "v-hdr-xtoken".into())];
    e.body = capture::Body::Omitted { bytes: 3, content_type: "audio/wav; token=v-hdr-xtoken".into() };
    capture::record(&h.st, e).await;
    let raw = h.raw();
    for v in ["v-hdr-bearer", "v-hdr-cookie", "v-hdr-xtoken", "v-hdr-account", "v-generic-1", "v-generic-2"] {
        assert!(!raw.contains(v), "{v} in {raw}");
    }
}

#[tokio::test]
async fn credential_names_are_redacted_in_json() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    let names = [
        "session_id",
        "sid",
        "jwt",
        "bearer",
        "Set-Cookie",
        "cookie",
        "sign",
        "signature",
        "AccessKeyId",
        "accessKeySecret",
        "sts_token",
        "securityToken",
        "credential",
        "credentials",
        "privateKey",
        "authToken",
        "deviceToken",
        "refreshAt",
        "secretHash",
        "passwordHint",
        "apiKey",
        "ossKey",
        "my_token_v2",
        "userPassword",
    ];
    let mut obj = serde_json::Map::new();
    for (i, n) in names.iter().enumerate() {
        obj.insert((*n).to_owned(), Value::String(format!("v-name-{i}-x")));
    }
    obj.insert("keyword".into(), "kept-1".into());
    obj.insert("model".into(), "kept-2".into());
    obj.insert("usage".into(), serde_json::json!({"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}));
    obj.insert("max_tokens".into(), 512.into());
    capture::record(&h.st, entry(&Value::Object(obj).to_string())).await;
    let l = &h.lines()[0];
    for n in names {
        assert_eq!(l["body"][n], "[removed]", "{n}");
    }
    assert_eq!(l["body"]["keyword"], "kept-1");
    assert_eq!(l["body"]["model"], "kept-2");
    assert_eq!(l["body"]["usage"]["total_tokens"], 7, "usage stays visible");
    assert_eq!(l["body"]["max_tokens"], 512);
}

#[tokio::test]
async fn pathological_text_bodies_are_fast() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.turn(true).await;
    let n = 256 * 1024;
    for body in ["=".repeat(n), "a=".repeat(n / 2), "token=".repeat(n / 6)] {
        let t = std::time::Instant::now();
        record_text(&h, "text/plain", &body, &[]).await;
        assert!(t.elapsed() < std::time::Duration::from_secs(1), "{:?}", t.elapsed());
    }
}

#[tokio::test]
async fn restore_counts_the_restored_files() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.st.ai.capture.set_limit(500);
    h.turn(true).await;
    capture::record(&h.st, entry(r#"{"q":"one"}"#)).await;
    capture::record(&h.st, entry(r#"{"q":"two"}"#)).await;
    let r = h.fragment("/integrations/ai/capture/remove", "").await;
    let token = r.split("/integrations/ai/capture/restore/").nth(1).unwrap().split('"').next().unwrap().to_owned();
    capture::record(&h.st, entry(r#"{"q":"three"}"#)).await;
    capture::record(&h.st, entry(r#"{"q":"four"}"#)).await;
    assert!(h.st.ai.capture.active(NOW));
    let r = h.fragment(&format!("/integrations/ai/capture/restore/{token}"), "").await;
    assert!(r.contains("Full"), "{r}");
    assert!(!h.st.ai.capture.active(NOW));
    let n = h.lines().len();
    capture::record(&h.st, entry(r#"{"q":"five"}"#)).await;
    assert_eq!(h.lines().len(), n);
}
