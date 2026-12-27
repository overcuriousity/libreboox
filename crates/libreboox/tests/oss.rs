#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The OSS-compatible blob store and `config/stss`. Requests are signed here with the OSS V1 rule:
//! `METHOD\nContent-MD5\nContent-Type\nDate\n` + sorted `x-oss-*` headers + `/<bucket>/<key>`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::store::Store;
use md5::{Digest, Md5};
use serde_json::{Value, json};
use sha1::Sha1;
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const MIB: usize = 1 << 20;

struct Harness {
    app: axum::Router,
    st: AppState,
    store: Store,
    now: Arc<AtomicI64>,
    data: PathBuf,
    bearer: String,
}

#[derive(Clone)]
struct Creds {
    id: String,
    secret: String,
    token: String,
}

async fn harness(dir: &Path) -> Harness {
    let path = dir.join("libreboox.toml");
    let data = dir.join("data");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {data:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n"
    );
    std::fs::write(&path, toml).unwrap();
    let cfg = libreboox::config::load(&path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let now = Arc::new(AtomicI64::new(1_800_000_000));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let store = st.store.clone();
    let app = build(st.clone()).await.unwrap();
    let code = store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": code, "installationId": INSTALL, "nativeDeviceId": "s", "model": "Go 10.3"});
    let p = call_json(&app, Method::POST, "/api/v1/companion/enroll", None, Some(body.to_string()), None).await.1;
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", p["account"]["account"].as_str().unwrap())
        .append_pair("code", p["account"]["code"].as_str().unwrap())
        .finish();
    let (s, b) = call_json(
        &app,
        Method::POST,
        "/api/1/users/signin",
        None,
        Some(form),
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let bearer = b["data"]["token"].as_str().unwrap().to_owned();
    Harness { app, st, store, now, data, bearer }
}

async fn call_json(
    app: &axum::Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<String>,
    ct: Option<&str>,
) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(uri).header(header::HOST, HOST).header("DeviceUniqueId", "AA:BB");
    if let Some(t) = bearer {
        r = r.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(ct) = ct {
        r = r.header(header::CONTENT_TYPE, ct);
    }
    let res = app.clone().oneshot(r.body(body.map_or_else(Body::empty, Body::from)).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn sts(h: &Harness) -> Creds {
    let (s, b) = call_json(&h.app, Method::GET, "/api/1/config/stss", Some(&h.bearer), None, None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let d = &b["data"];
    Creds {
        id: d["AccessKeyId"].as_str().unwrap().to_owned(),
        secret: d["AccessKeySecret"].as_str().unwrap().to_owned(),
        token: d["SecurityToken"].as_str().unwrap().to_owned(),
    }
}

fn http_date(secs: i64) -> String {
    httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(u64::try_from(secs).unwrap()))
}

fn md5_b64(raw: &[u8]) -> String {
    STANDARD.encode(Md5::digest(raw))
}

fn md5_hex_upper(raw: &[u8]) -> String {
    hex::encode_upper(Md5::digest(raw))
}

/// One signed OSS request.
struct Oss {
    method: Method,
    /// The request path as sent (percent-encoded).
    path: String,
    /// The object key the signature covers (`""` for the bucket root).
    key: String,
    query: String,
    content_md5: Option<String>,
    content_type: Option<String>,
    date: i64,
    bad_signature: bool,
}

impl Harness {
    fn uid(&self) -> &str {
        self.store.uid()
    }

    fn bucket(&self) -> String {
        self.store.bucket()
    }

    /// A key below the uid, and its CNAME-style path (`#` and space percent-encoded, as the SDK does).
    fn oss(&self, method: Method, key: &str) -> Oss {
        Oss {
            method,
            path: format!("/{}", key.replace('#', "%23").replace(' ', "%20")),
            key: key.to_owned(),
            query: String::new(),
            content_md5: None,
            content_type: None,
            date: self.now.load(Ordering::SeqCst),
            bad_signature: false,
        }
    }

    fn list(&self, query: &str) -> Oss {
        let mut o = self.oss(Method::GET, "");
        o.path = "/".into();
        o.query = query.to_owned();
        o
    }

    fn request(&self, c: &Creds, o: &Oss, body: Body) -> Request<Body> {
        let mut canonical = format!(
            "{}\n{}\n{}\n{}\nx-oss-security-token:{}\n/{}/{}",
            o.method,
            o.content_md5.as_deref().unwrap_or(""),
            o.content_type.as_deref().unwrap_or(""),
            http_date(o.date),
            c.token,
            self.bucket(),
            o.key
        );
        if o.bad_signature {
            canonical.push('x');
        }
        let mut mac = Hmac::<Sha1>::new_from_slice(c.secret.as_bytes()).unwrap();
        mac.update(canonical.as_bytes());
        let sig = STANDARD.encode(mac.finalize().into_bytes());
        let uri = if o.query.is_empty() { o.path.clone() } else { format!("{}?{}", o.path, o.query) };
        let mut r = Request::builder()
            .method(o.method.clone())
            .uri(uri)
            .header(header::HOST, HOST)
            .header(header::DATE, http_date(o.date))
            .header("x-oss-security-token", &c.token)
            .header(header::AUTHORIZATION, format!("OSS {}:{sig}", c.id));
        if let Some(m) = &o.content_md5 {
            r = r.header("Content-MD5", m);
        }
        if let Some(t) = &o.content_type {
            r = r.header(header::CONTENT_TYPE, t);
        }
        r.body(body).unwrap()
    }

    async fn send(&self, c: &Creds, o: &Oss, body: Body) -> Response {
        self.app.clone().oneshot(self.request(c, o, body)).await.unwrap()
    }

    async fn put(&self, c: &Creds, key: &str, raw: &[u8]) -> Response {
        let mut o = self.oss(Method::PUT, key);
        o.content_md5 = Some(md5_b64(raw));
        o.content_type = Some("application/octet-stream".into());
        self.send(c, &o, Body::from(raw.to_vec())).await
    }

    async fn get(&self, c: &Creds, key: &str) -> (StatusCode, Bytes) {
        let res = self.send(c, &self.oss(Method::GET, key), Body::empty()).await;
        let s = res.status();
        (s, res.into_body().collect().await.unwrap().to_bytes())
    }

    async fn blob_rows(&self) -> Vec<(String, i64, String, String)> {
        sqlx::query_as("SELECT key, size, md5, file FROM blob ORDER BY key").fetch_all(self.store.pool()).await.unwrap()
    }

    fn files_under(&self, sub: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![self.data.join("blobs").join(sub)];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push(p);
                }
            }
        }
        out
    }

    /// Stored object files, excluding in-flight uploads.
    fn object_files(&self) -> Vec<PathBuf> {
        let tmp = self.data.join("blobs").join("tmp");
        self.files_under("").into_iter().filter(|p| !p.starts_with(&tmp)).collect()
    }
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

/// The text of the first `<tag>…</tag>`.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{name}>"))? + start;
    Some(&xml[start..end])
}

fn all_tags<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let s = &rest[i + open.len()..];
        let Some(j) = s.find(&close) else { break };
        out.push(&s[..j]);
        rest = &s[j + close.len()..];
    }
    out
}

/// Status, OSS error code, and the request-id header of an XML error.
async fn oss_error(res: Response) -> (StatusCode, String) {
    let s = res.status();
    assert_eq!(res.headers()["x-oss-request-id"], "libreboox");
    assert_eq!(res.headers()[header::CONTENT_TYPE], "application/xml");
    let body = text(res).await;
    assert_eq!(tag(&body, "RequestId"), Some("libreboox"), "{body}");
    assert!(tag(&body, "Message").is_some(), "{body}");
    (s, tag(&body, "Code").unwrap_or_default().to_owned())
}

#[tokio::test]
async fn stss_issues_a_one_hour_oss_grant() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let (s, b) = call_json(&h.app, Method::GET, "/api/1/config/stss", Some(&h.bearer), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let d = &b["data"];
    assert!(d["AccessKeyId"].as_str().unwrap().starts_with("QS"));
    assert_eq!(d["AccessKeyId"].as_str().unwrap().len(), 45);
    assert_eq!(d["AccessKeySecret"].as_str().unwrap().len(), 43);
    assert_eq!(d["SecurityToken"].as_str().unwrap().len(), 43);
    // 1_800_000_000 + 3600 = 2027-01-15T09:00:00Z.
    assert_eq!(d["Expiration"], "2027-01-15T09:00:00Z");
    let (kind, exp): (String, i64) = sqlx::query_as("SELECT kind, expires_at FROM grants WHERE id = ?")
        .bind(d["AccessKeyId"].as_str().unwrap())
        .fetch_one(h.store.pool())
        .await
        .unwrap();
    assert_eq!((kind.as_str(), exp), ("oss", 1_800_003_600));
    let (s, _) = call_json(&h.app, Method::GET, "/api/1/config/stss", None, None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn put_get_roundtrip_with_cname_and_bucket_paths() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/note/doc1/resource/data/a#b c.html", h.uid());
    let raw = b"<p>synthetic resource</p>".to_vec();

    // CNAME style: no bucket in the path.
    let res = h.put(&c, &key, &raw).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["x-oss-request-id"], "libreboox");
    assert_eq!(res.headers()[header::ETAG], format!("\"{}\"", md5_hex_upper(&raw)));

    // Bucket style: `/<bucket>/<key>`.
    let mut o = h.oss(Method::GET, &key);
    o.path = format!("/{}/{}", h.bucket(), key.replace('#', "%23").replace(' ', "%20"));
    let res = h.send(&c, &o, Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    let hd = res.headers().clone();
    assert_eq!(hd["x-oss-request-id"], "libreboox");
    assert_eq!(hd[header::CONTENT_LENGTH], raw.len().to_string());
    assert_eq!(hd[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(hd[header::ETAG], format!("\"{}\"", md5_hex_upper(&raw)));
    assert_eq!(hd["content-md5"], md5_b64(&raw));
    assert_eq!(hd[header::LAST_MODIFIED], http_date(1_800_000_000));
    assert_eq!(res.into_body().collect().await.unwrap().to_bytes(), raw);

    // CNAME GET.
    let res = h.send(&c, &h.oss(Method::GET, &key), Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);

    // HEAD: headers, no body.
    let res = h.send(&c, &h.oss(Method::HEAD, &key), Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_LENGTH], raw.len().to_string());
    assert!(res.into_body().collect().await.unwrap().to_bytes().is_empty());

    // The row keeps the full native key.
    let rows = h.blob_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, key);
    assert_eq!(rows[0].1, i64::try_from(raw.len()).unwrap());
    assert_eq!(rows[0].2, hex::encode(Md5::digest(&raw)));
    assert_eq!(h.object_files().len(), 1);

    // Bucket root listings: `/`, `/<bucket>` and `/<bucket>/`.
    for path in ["/".to_owned(), format!("/{}", h.bucket()), format!("/{}/", h.bucket())] {
        let mut o = h.list("");
        o.path = path.clone();
        let res = h.send(&c, &o, Body::empty()).await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let body = text(res).await;
        assert_eq!(all_tags(&body, "Key"), vec![key.replace('&', "&amp;").as_str()], "{path}");
    }

    // DELETE is idempotent; the object and its file are gone.
    let o = h.oss(Method::DELETE, &key);
    for _ in 0..2 {
        assert_eq!(h.send(&c, &o, Body::empty()).await.status(), StatusCode::NO_CONTENT);
    }
    let o = h.oss(Method::GET, &key);
    assert_eq!(oss_error(h.send(&c, &o, Body::empty()).await).await, (StatusCode::NOT_FOUND, "NoSuchKey".into()));
    assert!(h.blob_rows().await.is_empty());
    assert!(h.object_files().is_empty());
}

#[tokio::test]
async fn put_streams_large_object() {
    const TOTAL: usize = 64;
    fn chunk(i: usize) -> Bytes {
        Bytes::from((0..MIB).map(|j| u8::try_from((j * 31 + i * 7) % 251).unwrap()).collect::<Vec<u8>>())
    }
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/note/big/resource/data/big.pdf", h.uid());
    let mut md5 = Md5::new();
    for i in 0..TOTAL {
        md5.update(chunk(i));
    }
    let digest = md5.finalize();

    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(2);
    let tmp = h.data.join("blobs").join("tmp");
    let feeder = tokio::spawn(async move {
        for i in 0..TOTAL {
            if i == TOTAL / 2 {
                // Only once libreboox has written at least 16 MiB to disk does the rest follow.
                loop {
                    let big = std::fs::read_dir(&tmp)
                        .map(|rd| rd.flatten().any(|e| e.metadata().is_ok_and(|m| m.len() >= 16 * MIB as u64)))
                        .unwrap_or(false);
                    if big {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            if tx.send(chunk(i)).await.is_err() {
                return;
            }
        }
    });
    let stream =
        futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|b| (Ok::<_, std::io::Error>(b), rx)) },
        );
    let mut o = h.oss(Method::PUT, &key);
    o.content_md5 = Some(STANDARD.encode(digest));
    o.content_type = Some("application/pdf".into());
    let req = h.request(&c, &o, Body::from_stream(stream));
    let res = tokio::time::timeout(Duration::from_secs(30), h.app.clone().oneshot(req))
        .await
        .expect("the PUT did not stream its body to disk")
        .unwrap();
    feeder.await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::ETAG], format!("\"{}\"", hex::encode_upper(digest)));
    let rows = h.blob_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, i64::try_from(TOTAL * MIB).unwrap());
    assert_eq!(rows[0].2, hex::encode(digest));
    let files = h.object_files();
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::metadata(&files[0]).unwrap().len(), (TOTAL * MIB) as u64);
    assert!(h.files_under("tmp").is_empty());
}

#[tokio::test]
async fn bad_signature_403_signature_does_not_match() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/note/d/resource/data/x", h.uid());
    let mut o = h.oss(Method::PUT, &key);
    o.bad_signature = true;
    let res = h.send(&c, &o, Body::from("abc")).await;
    assert_eq!(oss_error(res).await, (StatusCode::FORBIDDEN, "SignatureDoesNotMatch".into()));
    // A signature over another resource does not carry over.
    let mut o = h.oss(Method::GET, &key);
    o.key = format!("{}/note/d/resource/data/y", h.uid());
    assert_eq!(
        oss_error(h.send(&c, &o, Body::empty()).await).await,
        (StatusCode::FORBIDDEN, "SignatureDoesNotMatch".into())
    );
    // A wrong security token, an unknown key id, and no OSS header at all.
    let wrong = Creds { token: "nope".into(), ..c.clone() };
    assert_eq!(
        oss_error(h.send(&wrong, &h.oss(Method::GET, &key), Body::empty()).await).await,
        (StatusCode::FORBIDDEN, "AccessDenied".into())
    );
    let unknown = Creds { id: "QSunknown".into(), ..c.clone() };
    assert_eq!(
        oss_error(h.send(&unknown, &h.oss(Method::GET, &key), Body::empty()).await).await,
        (StatusCode::FORBIDDEN, "AccessDenied".into())
    );
    let r = Request::builder().uri(format!("/{key}")).header(header::HOST, HOST).body(Body::empty()).unwrap();
    assert_eq!(
        oss_error(h.app.clone().oneshot(r).await.unwrap()).await,
        (StatusCode::FORBIDDEN, "AccessDenied".into())
    );
    assert!(h.blob_rows().await.is_empty());
}

#[tokio::test]
async fn skewed_date_reports_server_time() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/note/d/resource/data/x", h.uid());
    for off in [-16 * 60, 16 * 60, -3 * 3600] {
        let mut o = h.oss(Method::GET, &key);
        o.date += off;
        let res = h.send(&c, &o, Body::empty()).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let body = text(res).await;
        assert_eq!(tag(&body, "Code"), Some("RequestTimeTooSkewed"), "{body}");
        // 1_800_000_000 = 2027-01-15T08:00:00Z.
        assert_eq!(tag(&body, "ServerTime"), Some("2027-01-15T08:00:00.000Z"), "{body}");
        assert_eq!(tag(&body, "MaxAllowedSkewMilliseconds"), Some("900000"), "{body}");
    }
    // Within 15 minutes is fine.
    for off in [-14 * 60, 14 * 60] {
        let mut o = h.oss(Method::GET, &key);
        o.date += off;
        let res = h.send(&c, &o, Body::empty()).await;
        assert_eq!(oss_error(res).await, (StatusCode::NOT_FOUND, "NoSuchKey".into()));
    }
}

#[tokio::test]
async fn expired_or_revoked_grant_403() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/note/d/resource/data/x", h.uid());
    assert_eq!(h.put(&c, &key, b"abc").await.status(), StatusCode::OK);
    h.now.fetch_add(3601, Ordering::SeqCst);
    assert_eq!(oss_error(h.put(&c, &key, b"abc").await).await, (StatusCode::FORBIDDEN, "AccessDenied".into()));

    // A fresh grant works until its device is revoked, whether or not the grant row survives.
    let c = sts(&h).await;
    assert_eq!(h.get(&c, &key).await.0, StatusCode::OK);
    sqlx::query("UPDATE device SET revoked = 1").execute(h.store.pool()).await.unwrap();
    let res = h.send(&c, &h.oss(Method::GET, &key), Body::empty()).await;
    assert_eq!(oss_error(res).await, (StatusCode::FORBIDDEN, "AccessDenied".into()));
    sqlx::query("UPDATE device SET revoked = 0").execute(h.store.pool()).await.unwrap();
    assert_eq!(h.get(&c, &key).await.0, StatusCode::OK);
    let id: String = sqlx::query_scalar("SELECT id FROM device").fetch_one(h.store.pool()).await.unwrap();
    h.store.revoke_device(&id, libreboox::devices::Revoker::Companion).await.unwrap();
    let res = h.send(&c, &h.oss(Method::GET, &key), Body::empty()).await;
    assert_eq!(oss_error(res).await, (StatusCode::FORBIDDEN, "AccessDenied".into()));
}

#[tokio::test]
async fn key_outside_uid_403() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let uid = h.uid().to_owned();
    let denied = [
        "q_someoneelse/note/x".to_owned(),
        format!("{uid}x/note/x"),
        format!("{uid}/note/../../etc/passwd"),
        format!("{uid}/note//x"),
        format!("{uid}/note/./x"),
        format!("{uid}/note/x/"),
        format!("{uid}/note/a\\b"),
        format!("{uid}/{}", "a".repeat(2048)),
    ];
    for key in &denied {
        let mut o = h.oss(Method::PUT, key);
        o.path = format!("/{}", key.replace('\\', "%5C"));
        let res = h.send(&c, &o, Body::from("x")).await;
        assert_eq!(oss_error(res).await, (StatusCode::FORBIDDEN, "AccessDenied".into()), "{key}");
    }
    // Through the bucket path too.
    let mut o = h.oss(Method::GET, "q_someoneelse/x");
    o.path = format!("/{}/q_someoneelse/x", h.bucket());
    assert_eq!(oss_error(h.send(&c, &o, Body::empty()).await).await, (StatusCode::FORBIDDEN, "AccessDenied".into()));
    // An encoded slash, or a query on an object, is 400.
    let mut o = h.oss(Method::GET, &format!("{uid}/note/a/b"));
    o.path = format!("/{uid}/note/a%2Fb");
    assert_eq!(
        oss_error(h.send(&c, &o, Body::empty()).await).await,
        (StatusCode::BAD_REQUEST, "InvalidArgument".into())
    );
    let mut o = h.oss(Method::GET, &format!("{uid}/note/a"));
    o.query = "acl".into();
    assert_eq!(
        oss_error(h.send(&c, &o, Body::empty()).await).await,
        (StatusCode::BAD_REQUEST, "InvalidArgument".into())
    );
    assert!(h.blob_rows().await.is_empty());
    assert!(h.object_files().is_empty());
}

#[tokio::test]
async fn content_md5_mismatch_400_bad_digest_and_nothing_stored() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/note/d/resource/data/x", h.uid());
    let mut o = h.oss(Method::PUT, &key);
    o.content_md5 = Some(md5_b64(b"something else"));
    let res = h.send(&c, &o, Body::from("abc")).await;
    assert_eq!(oss_error(res).await, (StatusCode::BAD_REQUEST, "BadDigest".into()));
    assert!(h.blob_rows().await.is_empty());
    assert!(h.object_files().is_empty());
    assert!(h.files_under("tmp").is_empty());

    // A stored object survives a failed overwrite.
    assert_eq!(h.put(&c, &key, b"first").await.status(), StatusCode::OK);
    let res = h.send(&c, &o, Body::from("abc")).await;
    assert_eq!(oss_error(res).await, (StatusCode::BAD_REQUEST, "BadDigest".into()));
    assert_eq!(h.get(&c, &key).await, (StatusCode::OK, Bytes::from_static(b"first")));
    assert!(h.files_under("tmp").is_empty());

    // A Content-MD5 that is not an MD5 at all.
    o.content_md5 = Some("not-base64".into());
    let res = h.send(&c, &o, Body::from("abc")).await;
    assert_eq!(oss_error(res).await, (StatusCode::BAD_REQUEST, "InvalidDigest".into()));
    assert_eq!(h.get(&c, &key).await, (StatusCode::OK, Bytes::from_static(b"first")));
}

#[tokio::test]
async fn list_with_prefix_and_marker() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let uid = h.uid().to_owned();
    let keys: Vec<String> =
        ["note/a/x", "note/b/1", "note/b/2", "note/c", "reader/r/1"].iter().map(|k| format!("{uid}/{k}")).collect();
    for k in &keys {
        assert_eq!(h.put(&c, k, k.as_bytes()).await.status(), StatusCode::OK);
    }
    // Another namespace's rows never show.
    sqlx::query("INSERT INTO blob (key, size, md5, content_type, modified, file) VALUES ('q_other/note/a', 1, 'x', 'a', 1, 'f')")
        .execute(h.store.pool())
        .await
        .unwrap();
    let list = |q: String| {
        let h = &h;
        let c = &c;
        async move {
            let o = h.list(&q);
            let res = h.send(c, &o, Body::empty()).await;
            let s = res.status();
            (s, text(res).await)
        }
    };
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();

    let (s, body) = list(String::new()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.starts_with("<?xml"));
    assert_eq!(tag(&body, "Name"), Some(h.bucket().as_str()));
    assert_eq!(tag(&body, "MaxKeys"), Some("100"));
    assert_eq!(tag(&body, "IsTruncated"), Some("false"));
    assert_eq!(all_tags(&body, "Key"), keys.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(all_tags(&body, "ETag")[0], format!("&quot;{}&quot;", md5_hex_upper(keys[0].as_bytes())));
    assert_eq!(all_tags(&body, "Size")[0], keys[0].len().to_string());
    assert_eq!(all_tags(&body, "LastModified")[0], "2027-01-15T08:00:00.000Z");

    // Prefix and paging.
    let (s, body) = list(format!("prefix={}&max-keys=2", enc(&format!("{uid}/note/")))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(all_tags(&body, "Key"), vec![keys[0].as_str(), keys[1].as_str()]);
    assert_eq!(tag(&body, "IsTruncated"), Some("true"));
    assert_eq!(tag(&body, "NextMarker"), Some(keys[1].as_str()));
    let (_, body) = list(format!("prefix={}&max-keys=2&marker={}", enc(&format!("{uid}/note/")), enc(&keys[1]))).await;
    assert_eq!(all_tags(&body, "Key"), vec![keys[2].as_str(), keys[3].as_str()]);
    assert_eq!(tag(&body, "Marker"), Some(keys[1].as_str()));
    assert_eq!(tag(&body, "IsTruncated"), Some("false"));

    // Delimiter: common prefixes count towards max-keys and page by marker.
    let (_, body) = list(format!("prefix={}&delimiter=%2F", enc(&format!("{uid}/note/")))).await;
    assert_eq!(all_tags(&body, "Key"), vec![keys[3].as_str()]);
    assert_eq!(all_tags(&body, "Prefix")[1..], [format!("{uid}/note/a/"), format!("{uid}/note/b/")]);
    let (_, body) = list(format!("prefix={}&delimiter=%2F&max-keys=1", enc(&format!("{uid}/note/")))).await;
    assert_eq!(tag(&body, "NextMarker"), Some(format!("{uid}/note/a/").as_str()));
    let (_, body) = list(format!(
        "prefix={}&delimiter=%2F&max-keys=1&marker={}",
        enc(&format!("{uid}/note/")),
        enc(&format!("{uid}/note/a/"))
    ))
    .await;
    assert_eq!(all_tags(&body, "Prefix")[1..], [format!("{uid}/note/b/")]);
    assert!(all_tags(&body, "Key").is_empty());

    // Refusals.
    assert_eq!(list("prefix=q_other%2F".into()).await.0, StatusCode::FORBIDDEN);
    assert_eq!(list("max-keys=1001".into()).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(list("max-keys=0".into()).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(list("unknown=1".into()).await.0, StatusCode::BAD_REQUEST);
    let mut o = h.list("");
    o.method = Method::PUT;
    assert_eq!(
        oss_error(h.send(&c, &o, Body::empty()).await).await,
        (StatusCode::NOT_IMPLEMENTED, "NotImplemented".into())
    );
}

#[tokio::test]
async fn concurrent_puts_leave_one_complete_object() {
    let dir = tempfile::tempdir().unwrap();
    let h = Arc::new(harness(dir.path()).await);
    let c = sts(&h).await;
    let key = format!("{}/note/d/resource/data/race", h.uid());
    let bodies: Vec<Vec<u8>> = (0..8u8).map(|i| vec![i; 256 * 1024 + usize::from(i)]).collect();
    let mut tasks = Vec::new();
    for b in bodies.clone() {
        let (h, c, key) = (h.clone(), c.clone(), key.clone());
        tasks.push(tokio::spawn(async move { h.put(&c, &key, &b).await.status() }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), StatusCode::OK);
    }
    let res = h.send(&c, &h.oss(Method::GET, &key), Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    let md5 = res.headers()["content-md5"].to_str().unwrap().to_owned();
    let got = res.into_body().collect().await.unwrap().to_bytes();
    assert!(bodies.iter().any(|b| b.as_slice() == got.as_ref()), "the stored object is not one of the uploads");
    assert_eq!(md5, md5_b64(&got));
    let rows = h.blob_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, i64::try_from(got.len()).unwrap());
    assert_eq!(h.object_files().len(), 1);
    assert!(h.files_under("tmp").is_empty());
}

#[tokio::test]
async fn legacy_flat_point_key_answers_from_the_note_copy() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let uid = h.uid().to_owned();
    let name = "page#rev#points";
    let flat = format!("{uid}/point/{name}");
    assert_eq!(h.put(&c, &format!("{uid}/note/a/point/{name}"), b"strokes").await.status(), StatusCode::OK);
    assert_eq!(h.get(&c, &flat).await, (StatusCode::OK, Bytes::from_static(b"strokes")));
    let res = h.send(&c, &h.oss(Method::HEAD, &flat), Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-md5"], md5_b64(b"strokes"));
    // The same bytes under two notebooks are one answer; differing bytes are never guessed.
    assert_eq!(h.put(&c, &format!("{uid}/note/b/point/{name}"), b"strokes").await.status(), StatusCode::OK);
    assert_eq!(h.get(&c, &flat).await.0, StatusCode::OK);
    assert_eq!(h.put(&c, &format!("{uid}/note/b/point/{name}"), b"other").await.status(), StatusCode::OK);
    assert_eq!(h.get(&c, &flat).await.0, StatusCode::NOT_FOUND);
    // An object at the flat key itself wins.
    assert_eq!(h.put(&c, &flat, b"literal").await.status(), StatusCode::OK);
    assert_eq!(h.get(&c, &flat).await, (StatusCode::OK, Bytes::from_static(b"literal")));
    // Only point file names alias.
    assert_eq!(h.put(&c, &format!("{uid}/note/a/point/x/y#z#points"), b"nested").await.status(), StatusCode::OK);
    assert_eq!(h.put(&c, &format!("{uid}/note/a/shape/s#r#1.zip"), b"shape").await.status(), StatusCode::OK);
    for k in ["point/x/y#z#points", "point/s#r#1.zip", "shape/s#r#1.zip", "point/missing#rev#points"] {
        assert_eq!(h.get(&c, &format!("{uid}/{k}")).await.0, StatusCode::NOT_FOUND, "{k}");
    }
}

#[tokio::test]
async fn stale_uploads_are_removed_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("data").join("blobs").join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let old = std::fs::File::create(tmp.join("old")).unwrap();
    old.set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600)).unwrap();
    drop(old);
    std::fs::write(tmp.join("fresh"), b"x").unwrap();
    let _h = harness(dir.path()).await;
    assert!(!tmp.join("old").exists());
    assert!(tmp.join("fresh").exists());
}

#[tokio::test]
async fn store_own_file_then_get() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/reader/x/book/x.pdf", h.uid());
    let raw: Vec<u8> = (0..(3 * MIB + 17)).map(|i| (i % 251) as u8).collect();

    let src = libreboox::boox::oss::tmp_path(&h.st);
    std::fs::write(&src, &raw).unwrap();
    libreboox::boox::oss::store_own_file(&h.st, &key, &src, "application/pdf").await.unwrap();
    assert!(!src.exists());

    let res = h.send(&c, &h.oss(Method::GET, &key), Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    let hd = res.headers().clone();
    assert_eq!(hd[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(hd[header::CONTENT_LENGTH], raw.len().to_string());
    assert_eq!(hd[header::ETAG], format!("\"{}\"", md5_hex_upper(&raw)));
    assert_eq!(hd["content-md5"], md5_b64(&raw));
    assert_eq!(res.into_body().collect().await.unwrap().to_bytes(), raw);

    let sha: (Option<String>,) =
        sqlx::query_as("SELECT sha256 FROM blob WHERE key = ?").bind(&key).fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(sha.0.unwrap(), hex::encode(sha2::Sha256::digest(&raw)));

    let url = format!("https://{HOST}/{key}");
    let own = libreboox::boox::oss::read_own(&h.st, &url, 1 << 30).await.unwrap().unwrap();
    assert_eq!(own.bytes, raw);
    assert_eq!(libreboox::boox::oss::own_meta(&h.st, &url, 1 << 30).await.unwrap(), Some(raw.len() as u64));
    assert!(h.files_under("tmp").is_empty());

    // A file outside blobs/tmp, or a key outside the uid, is refused and stores nothing.
    let outside = dir.path().join("elsewhere");
    std::fs::write(&outside, b"x").unwrap();
    assert!(libreboox::boox::oss::store_own_file(&h.st, &key, &outside, "application/pdf").await.is_err());
    assert!(outside.exists());
    let src = libreboox::boox::oss::tmp_path(&h.st);
    std::fs::write(&src, b"x").unwrap();
    assert!(libreboox::boox::oss::store_own_file(&h.st, "other/reader/x", &src, "application/pdf").await.is_err());
    assert_eq!(h.blob_rows().await.len(), 1);
}

/// NeoReader's QR sharing: the file goes to `<uid>/share/<name>`, then `POST url` asks for a link.
async fn share(h: &Harness, bearer: Option<&str>, key: &str, bucket: &str) -> (StatusCode, Value) {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("key", key)
        .append_pair("bucket", bucket)
        .append_pair("expires", "86400")
        .finish();
    call_json(&h.app, Method::POST, "/api/1/url", bearer, Some(form), Some("application/x-www-form-urlencoded")).await
}

/// The path of the link in a `POST url` answer.
fn link_path(b: &Value) -> String {
    let url = b["data"]["url"].as_str().unwrap_or_else(|| panic!("no link: {b}"));
    url.strip_prefix(&format!("https://{HOST}")).unwrap().to_owned()
}

/// What a phone without any sign-in gets.
async fn open_link(h: &Harness, method: Method, path: &str) -> (StatusCode, axum::http::HeaderMap, Bytes) {
    let r = Request::builder().method(method).uri(path).header(header::HOST, HOST).body(Body::empty()).unwrap();
    let res = h.app.clone().oneshot(r).await.unwrap();
    let (s, hd) = (res.status(), res.headers().clone());
    (s, hd, res.into_body().collect().await.unwrap().to_bytes())
}

#[tokio::test]
async fn a_shared_file_opens_by_its_link_for_a_day() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/share/Seite 1.png", h.uid());
    assert_eq!(h.put(&c, &key, b"picture").await.status(), StatusCode::OK);
    let (s, b) = share(&h, Some(&h.bearer), &key, &h.bucket()).await;
    assert_eq!((s, &b["code"], &b["result_code"]), (StatusCode::OK, &json!(0), &json!(0)), "{b}");
    let path = link_path(&b);
    assert!(!path.contains(h.uid()), "the link names neither the account nor the file");

    let (s, hd, body) = open_link(&h, Method::GET, &path).await;
    assert_eq!((s, &body[..]), (StatusCode::OK, &b"picture"[..]));
    assert_eq!(hd[header::CONTENT_TYPE], "image/png");
    assert_eq!(hd[header::CONTENT_LENGTH], "7");
    assert_eq!(hd[header::CONTENT_DISPOSITION], "inline; filename*=UTF-8''Seite%201.png");
    assert_eq!(hd[header::CACHE_CONTROL], "no-store");
    assert_eq!(hd[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let (s, hd, body) = open_link(&h, Method::HEAD, &path).await;
    assert_eq!((s, body.len()), (StatusCode::OK, 0));
    assert_eq!(hd[header::CONTENT_LENGTH], "7");
    assert_eq!(open_link(&h, Method::POST, &path).await.0, StatusCode::METHOD_NOT_ALLOWED);

    h.now.fetch_add(24 * 3600 - 1, Ordering::SeqCst);
    assert_eq!(open_link(&h, Method::GET, &path).await.0, StatusCode::OK);
    h.now.fetch_add(1, Ordering::SeqCst);
    assert_eq!(open_link(&h, Method::GET, &path).await.0, StatusCode::NOT_FOUND);
}

/// The reader may reuse a file name: an older link must not show the newer file.
#[tokio::test]
async fn sharing_the_same_name_again_leaves_the_first_link_alone() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/share/a.pdf", h.uid());
    h.put(&c, &key, b"first").await;
    let one = link_path(&share(&h, Some(&h.bearer), &key, &h.bucket()).await.1);
    h.put(&c, &key, b"second").await;
    let two = link_path(&share(&h, Some(&h.bearer), &key, &h.bucket()).await.1);
    assert_ne!(one, two);
    let (_, hd, body) = open_link(&h, Method::GET, &one).await;
    assert_eq!(&body[..], b"first");
    assert_eq!(hd[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''a.pdf");
    assert_eq!(&open_link(&h, Method::GET, &two).await.2[..], b"second");
}

/// A file that a browser would run on this origin is only ever downloaded.
#[tokio::test]
async fn a_shared_page_is_downloaded_not_shown() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/share/x.html", h.uid());
    let mut o = h.oss(Method::PUT, &key);
    o.content_type = Some("text/html".into());
    h.send(&c, &o, Body::from("<script>1</script>")).await;
    let path = link_path(&share(&h, Some(&h.bearer), &key, &h.bucket()).await.1);
    let (_, hd, _) = open_link(&h, Method::GET, &path).await;
    assert_eq!(hd[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(hd[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''x.html");
}

#[tokio::test]
async fn only_uploaded_shares_of_a_signed_in_device_get_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let (uid, bucket) = (h.uid().to_owned(), h.bucket());
    let (key, note) = (format!("{uid}/share/a.png"), format!("{uid}/note/a.png"));
    h.put(&c, &key, b"a").await;
    h.put(&c, &note, b"private").await;
    assert_eq!(share(&h, None, &key, &bucket).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(share(&h, Some("x"), &key, &bucket).await.0, StatusCode::UNAUTHORIZED);
    for bad in [&*note, &format!("{uid}/share/../note/a.png"), &format!("{uid}/share/"), "q_other/share/a.png", ""] {
        assert_eq!(share(&h, Some(&h.bearer), bad, &bucket).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(share(&h, Some(&h.bearer), &key, "other").await.0, StatusCode::BAD_REQUEST);
    let gone = format!("{uid}/share/gone.png");
    assert_eq!(share(&h, Some(&h.bearer), &gone, &bucket).await.0, StatusCode::NOT_FOUND);
    assert_eq!(h.blob_rows().await.len(), 2, "nothing was stored for a refused link");
    for p in ["/s/", "/s/x", "/s/..", "/s/%2e%2e", &format!("/s/{}", "A".repeat(43)), &format!("/s/{}", "%".repeat(43))]
    {
        assert_eq!(open_link(&h, Method::GET, p).await.0, StatusCode::NOT_FOUND, "{p}");
    }
}

#[tokio::test]
async fn old_shares_are_swept_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let (key, note) = (format!("{}/share/a.png", h.uid()), format!("{}/note/a.png", h.uid()));
    h.put(&c, &key, b"a").await;
    h.put(&c, &note, b"n").await;
    share(&h, Some(&h.bearer), &key, &h.bucket()).await;
    assert_eq!(h.blob_rows().await.len(), 3);
    h.now.fetch_add(24 * 3600 - 1, Ordering::SeqCst);
    libreboox::boox::share::sweep(&h.st).await.unwrap();
    assert_eq!(h.blob_rows().await.len(), 3, "still within the day");
    h.now.fetch_add(1, Ordering::SeqCst);
    libreboox::boox::share::sweep(&h.st).await.unwrap();
    assert_eq!(h.blob_rows().await.len(), 1);
    assert_eq!(h.blob_rows().await[0].0, note);
}

type Got = Arc<std::sync::Mutex<Vec<(Option<String>, String)>>>;

/// A bitvault that records each create (the uploader password and the body) and answers `status`.
async fn fake_bitvault(status: StatusCode) -> (url::Url, Got) {
    let got: Got = Arc::default();
    let seen = got.clone();
    let create = move |h: axum::http::HeaderMap, b: Bytes| async move {
        let password = h.get("x-uploader-password").map(|v| String::from_utf8(v.as_bytes().to_vec()).unwrap());
        seen.lock().unwrap().push((password, String::from_utf8_lossy(&b).into_owned()));
        (status, axum::Json(json!({"id": "x", "words": "a b c", "url": "https://paste.example/a-b-c"})))
    };
    let app = axum::Router::new().route("/sub/api/v1/pastes", axum::routing::post(create));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url::Url::parse(&format!("http://{}/sub", l.local_addr().unwrap())).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (url, got)
}

#[tokio::test]
async fn with_a_bitvault_set_the_link_is_a_paste_there() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let (url, got) = fake_bitvault(StatusCode::CREATED).await;
    h.st.settings.update(&h.store, |i| i.share.bitvault = Some(url)).await.unwrap();
    h.store.set_secret(libreboox::settings::BITVAULT_PASSWORD, "pässword").await.unwrap();
    let c = sts(&h).await;
    let key = format!("{}/share/a.png", h.uid());
    h.put(&c, &key, b"picture").await;
    let (s, b) = share(&h, Some(&h.bearer), &key, &h.bucket()).await;
    assert_eq!((s, &b["data"]["url"]), (StatusCode::OK, &json!("https://paste.example/a-b-c")), "{b}");
    assert_eq!(h.blob_rows().await.len(), 1, "no copy for a link of libreboox's own");
    let got = got.lock().unwrap();
    let (password, body) = &got[0];
    assert_eq!(password.as_deref(), Some("pässword"));
    let at = |s: &str| body.find(s).unwrap_or_else(|| panic!("no {s} in {body}"));
    // bitvault wants the privacy level before the file.
    assert!(at("name=\"privacy\"\r\n\r\nunlisted\r\n") < at("name=\"file\"; filename=\"a.png\""), "{body}");
    assert!(at("name=\"expiry\"\r\n\r\n24hour\r\n") < at("Content-Type: image/png\r\n"), "{body}");
    assert!(body.contains("\r\n\r\npicture\r\n"), "{body}");
}

/// The owner chose bitvault: a link of libreboox's own would point the phone somewhere else.
#[tokio::test]
async fn a_bitvault_that_refuses_gives_no_link() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let (url, _) = fake_bitvault(StatusCode::FORBIDDEN).await;
    h.st.settings.update(&h.store, |i| i.share.bitvault = Some(url)).await.unwrap();
    let c = sts(&h).await;
    let key = format!("{}/share/a.png", h.uid());
    h.put(&c, &key, b"picture").await;
    assert_eq!(share(&h, Some(&h.bearer), &key, &h.bucket()).await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(h.blob_rows().await.len(), 1);
}

/// The URL the OSS SDK presigns for `key`: the signature covers `Expires` in place of `Date`, no
/// headers, and the resource with the security token.
fn presigned(h: &Harness, c: &Creds, method: &str, key: &str, expires: i64) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(c.secret.as_bytes()).unwrap();
    mac.update(format!("{method}\n\n\n{expires}\n/{}/{key}?security-token={}", h.bucket(), c.token).as_bytes());
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("Expires", &expires.to_string())
        .append_pair("OSSAccessKeyId", &c.id)
        .append_pair("Signature", &STANDARD.encode(mac.finalize().into_bytes()))
        .append_pair("security-token", &c.token)
        .finish();
    format!("/{}?{query}", key.replace(' ', "%20"))
}

async fn plain(h: &Harness, method: Method, uri: &str) -> (StatusCode, Bytes) {
    let (s, _, b) = open_link(h, method, uri).await;
    (s, b)
}

/// BooxDrop downloads a file sent to the tablet by a URL it presigns itself.
#[tokio::test]
async fn a_presigned_url_reads_its_object_until_it_expires() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let c = sts(&h).await;
    let key = format!("{}/push/a b.pdf", h.uid());
    h.put(&c, &key, b"book").await;
    let soon = h.now.load(Ordering::SeqCst) + 1800;
    let url = presigned(&h, &c, "GET", &key, soon);
    assert_eq!(plain(&h, Method::GET, &url).await, (StatusCode::OK, Bytes::from_static(b"book")));

    // It names one object and one method, and nothing in it may change.
    let other = format!("{}/push/b.pdf", h.uid());
    h.put(&c, &other, b"other").await;
    let query = url.split_once('?').unwrap().1;
    let changed = [
        (Method::GET, format!("/{other}?{query}")),
        (Method::GET, url.replace(&soon.to_string(), &(soon + 1).to_string())),
        (Method::GET, format!("{url}&x=1")),
        (Method::GET, format!("{url}&Expires={soon}")),
        (Method::GET, url.replace("security-token", "token")),
        (Method::GET, url.split("&Signature").next().unwrap().to_owned()),
        (Method::HEAD, url.clone()),
        (Method::DELETE, url.clone()),
        (Method::DELETE, presigned(&h, &c, "DELETE", &key, soon)),
        (Method::PUT, presigned(&h, &c, "PUT", &key, soon)),
    ];
    for (method, uri) in changed {
        let s = plain(&h, method.clone(), &uri).await.0;
        assert!(s.is_client_error(), "{method} {uri}: {s}");
    }
    assert_eq!(h.blob_rows().await.len(), 2);

    h.now.fetch_add(1800, Ordering::SeqCst);
    assert_eq!(plain(&h, Method::GET, &url).await.0, StatusCode::FORBIDDEN, "expired");
    // An expiry far ahead does not outlive the credentials it was signed with.
    let late = presigned(&h, &c, "GET", &key, soon + 30 * 24 * 3600);
    assert_eq!(plain(&h, Method::GET, &late).await.0, StatusCode::OK);
    h.now.fetch_add(1800, Ordering::SeqCst);
    assert_eq!(plain(&h, Method::GET, &late).await.0, StatusCode::FORBIDDEN);
}
