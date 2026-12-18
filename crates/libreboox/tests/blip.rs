//! The `_blipsync` tunnel, served over real TCP: libreboox in front of a fake Sync Gateway public port
//! (a raw listener that answers `101` and echoes bytes) and the fake admin API.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::store::{Store, token_hash};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

use fake::FakeGateway;

const HOST: &str = "libreboox.test";
const PROTOCOL: &str = "BLIP_3+CBMobile_3";

/// A stand-in for Sync Gateway's public port: records each request head, answers with `status`
/// (`101` echoing `Sec-WebSocket-Protocol` and offering a cookie of its own), then echoes bytes.
#[derive(Clone)]
struct Upstream {
    addr: String,
    heads: Arc<Mutex<Vec<String>>>,
    status: Arc<AtomicU16>,
    /// A backend session the Gateway no longer knows: answered `401`.
    lost: Arc<Mutex<Option<String>>>,
}

impl Upstream {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = Self {
            addr: listener.local_addr().unwrap().to_string(),
            heads: Arc::default(),
            status: Arc::new(AtomicU16::new(101)),
            lost: Arc::default(),
        };
        let u = up.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let u = u.clone();
                tokio::spawn(async move {
                    let head = read_head(&mut s).await;
                    u.heads.lock().unwrap().push(head.clone());
                    let lost = u.lost.lock().unwrap().clone().is_some_and(|l| {
                        header_of(&head, "cookie").is_some_and(|c| c == format!("SyncGatewaySession={l}"))
                    });
                    let status = if lost { 401 } else { u.status.load(Ordering::SeqCst) };
                    if status != 101 {
                        let reply = format!("HTTP/1.1 {status} No\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno");
                        s.write_all(reply.as_bytes()).await.unwrap();
                        return;
                    }
                    let proto = header_of(&head, "sec-websocket-protocol").unwrap_or_default();
                    let reply = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                         Sec-WebSocket-Accept: accepted\r\nSec-WebSocket-Protocol: {proto}\r\n\
                         Set-Cookie: SyncGatewaySession=upstream-secret\r\n\r\n"
                    );
                    s.write_all(reply.as_bytes()).await.unwrap();
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        up
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }
}

/// Reads an HTTP head up to the blank line, byte by byte (nothing after it is consumed).
async fn read_head(s: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        let mut b = [0u8; 1];
        let n = s.read(&mut b).await.unwrap();
        assert_eq!(n, 1, "connection closed inside a head: {:?}", String::from_utf8_lossy(&buf));
        buf.push(b[0]);
    }
    String::from_utf8(buf).unwrap()
}

/// Every value of header `name` (case-insensitive) in `head`, joined by `, `.
fn header_of(head: &str, name: &str) -> Option<String> {
    let v: Vec<&str> = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .collect();
    (!v.is_empty()).then(|| v.join(", "))
}

fn status_of(head: &str) -> u16 {
    head.split_whitespace().nth(1).unwrap().parse().unwrap()
}

struct Server {
    app: axum::Router,
    store: Store,
    backup: libreboox::backup::BackupState,
    addr: String,
}

struct Device {
    id: String,
    companion: String,
    front: String,
}

/// libreboox on a real port with the fake admin API at `admin` and the Gateway's public API at `public`.
async fn server(dir: &std::path::Path, admin: &str, public: &str) -> Server {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://{public}\"\nadmin_url = \"{admin}\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let store = st.store.clone();
    let backup = st.backup.clone();
    let app = build(st).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let serving = app.clone();
    tokio::spawn(async move {
        axum::serve(listener, serving.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    Server { app, store, backup, addr }
}

async fn call(
    s: &Server,
    method: Method,
    uri: &str,
    auth: Option<&str>,
    body: String,
    ct: &str,
) -> (StatusCode, Value) {
    let mut r = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, HOST)
        .header("DeviceUniqueId", "AA:BB")
        .header(header::CONTENT_TYPE, ct);
    if let Some(a) = auth {
        r = r.header(header::AUTHORIZATION, format!("Bearer {a}"));
    }
    let res = s.app.clone().oneshot(r.body(Body::from(body)).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Enrolls a device, signs it in and fetches its front session id.
async fn device(s: &Server, install: &str) -> Device {
    let code = s.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": code, "installationId": install, "nativeDeviceId": "s", "model": "Go 10.3"});
    let (st, p) = call(s, Method::POST, "/api/v1/companion/enroll", None, body.to_string(), "application/json").await;
    assert_eq!(st, StatusCode::OK, "{p}");
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", p["account"]["account"].as_str().unwrap())
        .append_pair("code", p["account"]["code"].as_str().unwrap())
        .finish();
    let (st, b) = call(s, Method::POST, "/api/1/users/signin", None, form, "application/x-www-form-urlencoded").await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let bearer = b["data"]["token"].as_str().unwrap().to_owned();
    let (st, b) =
        call(s, Method::GET, "/api/1/users/syncToken", Some(&bearer), String::new(), "application/json").await;
    assert_eq!(st, StatusCode::OK, "{b}");
    Device {
        id: p["deviceId"].as_str().unwrap().to_owned(),
        companion: p["companionToken"].as_str().unwrap().to_owned(),
        front: b["data"]["session_id"].as_str().unwrap().to_owned(),
    }
}

/// Opens a TCP connection to libreboox and sends a WebSocket upgrade; returns the stream (positioned
/// after the response head) and the head.
async fn upgrade(addr: &str, path: &str, cookie: Option<&str>) -> (TcpStream, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let cookie = cookie.map(|c| format!("Cookie: other=1; SyncGatewaySession={c}\r\n")).unwrap_or_default();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Protocol: {PROTOCOL}\r\nAuthorization: Basic eDp5\r\nX-Forwarded-For: 192.0.2.7\r\n\
         Keep-Alive: timeout=5\r\n{cookie}\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let head = tokio::time::timeout(Duration::from_secs(15), read_head(&mut s)).await.unwrap();
    (s, head)
}

/// Writes `data` and reads the same number of bytes back.
async fn roundtrip(s: &mut TcpStream, data: &[u8]) -> Vec<u8> {
    let (mut r, mut w) = s.split();
    let write = async {
        w.write_all(data).await.unwrap();
    };
    let read = async {
        let mut out = vec![0u8; data.len()];
        r.read_exact(&mut out).await.unwrap();
        out
    };
    let ((), out) = tokio::join!(write, read);
    out
}

/// `true` when the peer closed (EOF or reset) within `within`.
async fn closed_within(s: &mut TcpStream, within: Duration) -> bool {
    let mut b = [0u8; 64];
    match tokio::time::timeout(within, s.read(&mut b)).await {
        Ok(Ok(0) | Err(_)) => true,
        Ok(Ok(_)) | Err(_) => false,
    }
}

fn closed_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    addr.to_string()
}

#[tokio::test]
async fn upgrade_without_cookie_is_401() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;

    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", None).await;
    assert_eq!(status_of(&head), 401, "{head}");
    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some("QSGnot-a-session")).await;
    assert_eq!(status_of(&head), 401, "{head}");
    // The backend session id is not a front id.
    let backend = fake.sessions_of(&libreboox::gateway::principal(&d.id)).pop().unwrap();
    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&backend)).await;
    assert_eq!(status_of(&head), 401, "{head}");
    // The stored hash is not a front id either.
    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&token_hash(&d.front))).await;
    assert_eq!(status_of(&head), 401, "{head}");
    assert!(up.heads().is_empty(), "an unauthenticated upgrade reached the Gateway");

    // A good cookie on a plain GET (no upgrade) or another method is refused too.
    let req = Request::builder()
        .uri("/replicate/_blipsync")
        .header(header::HOST, HOST)
        .header(header::COOKIE, format!("SyncGatewaySession={}", d.front))
        .body(Body::empty())
        .unwrap();
    let res = s.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v, json!({"code": -1, "result_code": -1, "error": "Unauthorized"}));
    assert!(up.heads().is_empty());
}

#[tokio::test]
async fn tunnel_preserves_subprotocol_and_bytes() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;

    for path in ["/replicate/_blipsync", "/replicate"] {
        let (mut t, head) = upgrade(&s.addr, path, Some(&d.front)).await;
        assert_eq!(status_of(&head), 101, "{head}");
        assert_eq!(header_of(&head, "sec-websocket-protocol").as_deref(), Some(PROTOCOL));
        assert_eq!(header_of(&head, "sec-websocket-accept").as_deref(), Some("accepted"));
        assert_eq!(header_of(&head, "upgrade").as_deref(), Some("websocket"));
        assert!(header_of(&head, "connection").unwrap().eq_ignore_ascii_case("upgrade"), "{head}");
        assert_eq!(header_of(&head, "set-cookie"), None, "the Gateway's cookie reached the tablet");

        let mut data = vec![0u8; 1 << 20];
        rand_fill(&mut data);
        let back = tokio::time::timeout(Duration::from_secs(20), roundtrip(&mut t, &data)).await.unwrap();
        assert!(back == data, "bytes changed in the tunnel");
    }
}

/// Pseudo-random bytes (xorshift), seeded per process.
fn rand_fill(data: &mut [u8]) {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ u64::from(std::process::id());
    for b in data {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x.to_le_bytes()[0];
    }
}

#[tokio::test]
async fn backend_receives_backend_cookie_not_front_cookie() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let backend = fake.sessions_of(&libreboox::gateway::principal(&d.id)).pop().unwrap();

    let (_t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    let heads = up.heads();
    assert_eq!(heads.len(), 1);
    let h = &heads[0];
    assert!(h.starts_with("GET /neocloud/_blipsync HTTP/1.1\r\n"), "{h}");
    assert_eq!(header_of(h, "host").as_deref(), Some(up.addr.as_str()));
    assert_eq!(header_of(h, "cookie"), Some(format!("SyncGatewaySession={backend}")));
    assert!(!h.contains(&d.front), "the front id reached the Gateway");
    assert!(!h.contains("other=1"), "another client cookie reached the Gateway");
    assert_eq!(header_of(h, "sec-websocket-protocol").as_deref(), Some(PROTOCOL));
    assert_eq!(header_of(h, "sec-websocket-key").as_deref(), Some("dGhlIHNhbXBsZSBub25jZQ=="));
    assert_eq!(header_of(h, "sec-websocket-version").as_deref(), Some("13"));
    assert_eq!(header_of(h, "upgrade").as_deref(), Some("websocket"));
    assert!(header_of(h, "connection").unwrap().eq_ignore_ascii_case("upgrade"), "{h}");
    for gone in ["authorization", "keep-alive", "x-forwarded-for"] {
        assert_eq!(header_of(h, gone), None, "{gone} was forwarded: {h}");
    }
}

#[tokio::test]
async fn backend_session_near_expiry_is_renewed_first() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let p = libreboox::gateway::principal(&d.id);
    let old = fake.sessions_of(&p).pop().unwrap();
    let soon = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs())
        .unwrap()
        + 120;
    sqlx::query("UPDATE grants SET backend_expires = ? WHERE id = ?")
        .bind(soon)
        .bind(token_hash(&d.front))
        .execute(s.store.pool())
        .await
        .unwrap();

    let (_t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    let fresh: (String, i64) = sqlx::query_as("SELECT backend_session, backend_expires FROM grants WHERE id = ?")
        .bind(token_hash(&d.front))
        .fetch_one(s.store.pool())
        .await
        .unwrap();
    assert_ne!(fresh.0, old);
    assert!(fresh.1 > soon + 3600);
    assert!(fake.sessions_of(&p).contains(&fresh.0));
    assert_eq!(header_of(&up.heads()[0], "cookie"), Some(format!("SyncGatewaySession={}", fresh.0)));
}

#[tokio::test]
async fn revoking_device_closes_its_tunnel_within_2s_and_not_others() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let a = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let b = device(&s, "7a6b5c4d-3e2f-4a1b-8c9d-0e1f2a3b4c5d").await;

    let (mut ta, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&a.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    let (mut tb, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&b.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    assert_eq!(roundtrip(&mut ta, b"ping-a").await, b"ping-a");
    assert_eq!(roundtrip(&mut tb, b"ping-b").await, b"ping-b");

    let (st, _) =
        call(&s, Method::POST, "/api/v1/companion/revoke", Some(&a.companion), String::new(), "application/json").await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let started = std::time::Instant::now();
    assert!(closed_within(&mut ta, Duration::from_secs(2)).await, "the revoked device's tunnel stayed open");
    assert!(started.elapsed() <= Duration::from_secs(2));

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), roundtrip(&mut tb, b"still-b")).await.unwrap(),
        b"still-b",
        "the other device's tunnel was closed"
    );
    // The revoked device cannot open a new one.
    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&a.front)).await;
    assert_eq!(status_of(&head), 401, "{head}");
}

#[tokio::test]
async fn expired_grant_closes_its_tunnel() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let (mut t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    sqlx::query("UPDATE grants SET expires_at = 1 WHERE id = ?")
        .bind(token_hash(&d.front))
        .execute(s.store.pool())
        .await
        .unwrap();
    assert!(closed_within(&mut t, Duration::from_secs(3)).await, "an expired grant kept its tunnel");
}

#[tokio::test]
async fn open_tunnel_extends_its_grant() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let now =
        i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()).unwrap();
    // Two hours of the 180 days used: due for extension.
    let used = now + 180 * 24 * 3600 - 7200;
    sqlx::query("UPDATE grants SET expires_at = ? WHERE id = ?")
        .bind(used)
        .bind(token_hash(&d.front))
        .execute(s.store.pool())
        .await
        .unwrap();
    let (mut t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let expires: i64 = sqlx::query_scalar("SELECT expires_at FROM grants WHERE id = ?")
        .bind(token_hash(&d.front))
        .fetch_one(s.store.pool())
        .await
        .unwrap();
    assert!((expires - (now + 180 * 24 * 3600)).abs() < 60, "grant not extended: {expires} vs {used}");
    assert_eq!(roundtrip(&mut t, b"alive").await, b"alive");
}

#[tokio::test]
async fn gateway_down_gives_503() {
    let fake = FakeGateway::start("neocloud").await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &closed_port()).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let (mut t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
    assert_eq!(status_of(&head), 503, "{head}");
    assert!(header_of(&head, "upgrade").is_none());
    let len: usize = header_of(&head, "content-length").unwrap().parse().unwrap();
    let mut body = vec![0u8; len];
    t.read_exact(&mut body).await.unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v, json!({"code": -1, "result_code": -1, "error": "Service Unavailable"}));
}

#[tokio::test]
async fn gateway_refusal_is_relayed_without_upgrade() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    for (gw, want) in [(401, 401), (500, 503), (404, 503)] {
        up.status.store(gw, Ordering::SeqCst);
        let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
        assert_eq!(status_of(&head), want, "Gateway {gw}: {head}");
        assert!(header_of(&head, "upgrade").is_none());
    }
}

/// The Gateway lost the backend session (data reset, restore, an owner's Undo after revoke ended
/// the sessions): libreboox drops it, makes a new one and connects with that, in the same request.
#[tokio::test]
async fn a_backend_session_the_gateway_lost_is_replaced() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let d = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let p = libreboox::gateway::principal(&d.id);
    let old = fake.sessions_of(&p).pop().unwrap();
    *up.lost.lock().unwrap() = Some(old.clone());

    let (mut t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    assert_eq!(roundtrip(&mut t, b"after").await, b"after");
    let stored: String = sqlx::query_scalar("SELECT backend_session FROM grants WHERE id = ?")
        .bind(token_hash(&d.front))
        .fetch_one(s.store.pool())
        .await
        .unwrap();
    assert_ne!(stored, old);
    let heads = up.heads();
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert_eq!(header_of(&heads[1], "cookie"), Some(format!("SyncGatewaySession={stored}")));
}

/// Against the real Sync Gateway fixture (`scripts/gateway-fixture.sh up`): an upgrade through libreboox
/// reaches Sync Gateway's `_blipsync` with the backend session and comes back `101`.
#[tokio::test]
async fn real_gateway_upgrade_returns_101() {
    if std::env::var("LIBREBOOX_TEST_GATEWAY").as_deref() != Ok("1") {
        assert_ne!(
            std::env::var("LIBREBOOX_REQUIRE_GATEWAY").as_deref(),
            Ok("1"),
            "LIBREBOOX_REQUIRE_GATEWAY=1 but LIBREBOOX_TEST_GATEWAY is not 1"
        );
        eprintln!("skipped: set LIBREBOOX_TEST_GATEWAY=1 with scripts/gateway-fixture.sh up");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), "http://127.0.0.1:19768", "127.0.0.1:19767").await;
    let hex = || token_hash(&libreboox::store::token());
    let (a, b, c, e) = (hex(), hex(), hex(), hex());
    let install = format!("{}-{}-4{}-8{}-{}", &a[..8], &b[..4], &c[..3], &e[..3], &e[3..15]);
    let d = device(&s, &install).await;

    let (mut t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&d.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    assert_eq!(header_of(&head, "sec-websocket-protocol").as_deref(), Some(PROTOCOL));
    // RFC 6455's example key and accept value.
    assert_eq!(header_of(&head, "sec-websocket-accept").as_deref(), Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
    assert_eq!(header_of(&head, "set-cookie"), None);
    // A WebSocket close frame (masked, code 1000): Sync Gateway answers with its own close frame.
    t.write_all(&[0x88, 0x82, 1, 2, 3, 4, 0x03 ^ 1, 0xe8 ^ 2]).await.unwrap();
    let mut frame = [0u8; 2];
    tokio::time::timeout(Duration::from_secs(10), t.read_exact(&mut frame)).await.unwrap().unwrap();
    assert_eq!(frame[0] & 0x0f, 0x8, "expected a close frame, got {frame:?}");

    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some("QSGwrong")).await;
    assert_eq!(status_of(&head), 401, "{head}");
}

#[tokio::test]
async fn an_open_tunnel_closes_when_a_restore_begins_and_new_ones_are_refused() {
    let fake = FakeGateway::start("neocloud").await;
    let up = Upstream::start().await;
    let dir = tempfile::tempdir().unwrap();
    let s = server(dir.path(), &fake.url, &up.addr).await;
    let a = device(&s, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b").await;
    let (mut t, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&a.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
    assert_eq!(roundtrip(&mut t, b"ping").await, b"ping");
    s.backup.begin_restore();
    assert!(closed_within(&mut t, Duration::from_secs(2)).await, "the tunnel stayed open during a restore");
    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&a.front)).await;
    assert_eq!(status_of(&head), 503, "{head}");
    s.backup.end_restore();
    let (_, head) = upgrade(&s.addr, "/replicate/_blipsync", Some(&a.front)).await;
    assert_eq!(status_of(&head), 101, "{head}");
}
