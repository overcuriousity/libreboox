//! `AiHarness`: the finished app with an enrolled, signed-in tablet, for the BOOX AI routes.
//!
//! - `AiHarness::new(dir, Some(&fake))` sets the AI endpoint to `fake.url` with the API key
//!   [`KEY`] and the feature models chat `c`, vision `v`, transcription `w` (the others fall back);
//!   `None` leaves AI not set up. `with_timings` does the same with other [`Timings`] (set before
//!   the router is built).
//! - `call(method, uri, bearer, content_type, body)` sends one request as the tablet does (`Host`,
//!   `DeviceUniqueId`, and the device bearer when `bearer` is true) and returns status, headers and
//!   the whole body. `lines(bytes)` splits an NDJSON answer into JSON values.
//! - `put_blob(key, content_type, bytes)` stores an object through the signed OSS route, as the
//!   tablet uploads it, and returns its own-OSS URL (`https://libreboox.test/<uid>/<key>`).
//! - `poll_job(uri, done)` GETs `uri` with the bearer until `done(&body)` holds (at most 5 s).
//! - `now` is the store's clock (Unix seconds), shared: change it to move time.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::BodyExt;
use libreboox::ai::AiState;
use libreboox::ai::client::Timings;
use libreboox::app::{AppState, build};
use libreboox::settings::{AiEndpoint, DEFAULT_ENDPOINT, ModelRef, ai_key_id};
use serde_json::{Value, json};
use sha1::Sha1;
use tower::ServiceExt;

use super::fake_ai::FakeAi;

pub const HOST: &str = "libreboox.test";
pub const ORIGIN: &str = "https://libreboox.test";
/// The API key the harness stores for the fake endpoint.
pub const KEY: &str = "sk-secret-1";
/// The store clock's start (Unix seconds).
pub const NOW: i64 = 1_800_000_000;
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
/// The `DeviceUniqueId` the harness's tablet sends.
pub const DEVICE: &str = "AA:BB:CC:DD:EE:FF";

pub struct AiHarness {
    pub app: axum::Router,
    pub st: AppState,
    /// The store's clock (Unix seconds).
    pub now: Arc<AtomicI64>,
    /// `<dir>/data`.
    pub data: PathBuf,
    /// The signed-in tablet's bearer.
    pub bearer: String,
}

impl AiHarness {
    pub async fn new(dir: &Path, fake: Option<&FakeAi>) -> AiHarness {
        Self::with_timings(dir, fake, Timings::default()).await
    }

    pub async fn with_timings(dir: &Path, fake: Option<&FakeAi>, timings: Timings) -> AiHarness {
        let path = dir.join("libreboox.toml");
        let data = dir.join("data");
        let toml = format!(
            "public_url = \"{ORIGIN}\"\ndata_dir = {data:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n"
        );
        std::fs::write(&path, toml).unwrap();
        let cfg = libreboox::config::load(&path).unwrap();
        let mut st = AppState::open(cfg).await.unwrap();
        let now = Arc::new(AtomicI64::new(NOW));
        let clock = now.clone();
        st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        // New timings; the capture writer (data directory, settings) stays the one `open` built.
        let capture = st.ai.capture.clone();
        st.ai = AiState::new(timings);
        st.ai.capture = capture;
        if let Some(f) = fake {
            let url = f.url.parse().unwrap();
            st.settings
                .update(&st.store, |i| {
                    i.ai.endpoints = vec![AiEndpoint { id: DEFAULT_ENDPOINT.into(), name: String::new(), url }];
                    i.ai.models.chat = Some(ModelRef::new(DEFAULT_ENDPOINT, "c"));
                    i.ai.models.vision = Some(ModelRef::new(DEFAULT_ENDPOINT, "v"));
                    i.ai.models.transcription = Some(ModelRef::new(DEFAULT_ENDPOINT, "w"));
                })
                .await
                .unwrap();
            st.store.set_secret(&ai_key_id(DEFAULT_ENDPOINT), KEY).await.unwrap();
        }
        let app = build(st.clone()).await.unwrap();
        let mut h = AiHarness { app, st, now, data, bearer: String::new() };
        h.bearer = h.sign_in().await;
        h
    }

    /// Enrolls the tablet and signs it in; the bearer.
    async fn sign_in(&self) -> String {
        let code = self.st.store.issue_enrollment_code().await.unwrap();
        let body = json!({"code": code, "installationId": INSTALL, "nativeDeviceId": "s", "model": "Go 10.3"});
        let (s, _, b) = self
            .call(Method::POST, "/api/v1/companion/enroll", false, Some("application/json"), body.to_string())
            .await;
        assert_eq!(s, StatusCode::OK);
        let p: Value = serde_json::from_slice(&b).unwrap();
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("account", p["account"]["account"].as_str().unwrap())
            .append_pair("code", p["account"]["code"].as_str().unwrap())
            .finish();
        let (s, _, b) = self
            .call(Method::POST, "/api/1/users/signin", false, Some("application/x-www-form-urlencoded"), form)
            .await;
        assert_eq!(s, StatusCode::OK);
        let v: Value = serde_json::from_slice(&b).unwrap();
        v["data"]["token"].as_str().unwrap().to_owned()
    }

    /// One request as the tablet sends it.
    pub async fn call(
        &self,
        method: Method,
        uri: &str,
        bearer: bool,
        content_type: Option<&str>,
        body: impl Into<Body>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut r =
            Request::builder().method(method).uri(uri).header(header::HOST, HOST).header("DeviceUniqueId", DEVICE);
        if bearer {
            r = r.header(header::AUTHORIZATION, format!("Bearer {}", self.bearer));
        }
        if let Some(ct) = content_type {
            r = r.header(header::CONTENT_TYPE, ct);
        }
        let res = self.app.clone().oneshot(r.body(body.into()).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        (parts.status, parts.headers, body.collect().await.unwrap().to_bytes())
    }

    /// `call` with a JSON body and the bearer; the answer parsed as JSON (`Null` if it is not).
    pub async fn json(&self, method: Method, uri: &str, body: &Value) -> (StatusCode, Value) {
        let (s, _, b) = self.call(method, uri, true, Some("application/json"), body.to_string()).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    /// The non-empty lines of an NDJSON answer, each parsed.
    pub fn lines(bytes: &[u8]) -> Vec<Value> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}")))
            .collect()
    }

    pub fn uid(&self) -> String {
        self.st.store.uid().to_owned()
    }

    /// Stores `bytes` at `<uid>/<key>` (or at `key` if it already starts with the uid) through the
    /// signed OSS route; the object's own-OSS URL in the path form.
    pub async fn put_blob(&self, key: &str, content_type: &str, bytes: &[u8]) -> String {
        let uid = self.uid();
        let key = if key.starts_with(&format!("{uid}/")) { key.to_owned() } else { format!("{uid}/{key}") };
        let (s, _, b) = self.call(Method::GET, "/api/1/config/stss", true, None, Body::empty()).await;
        assert_eq!(s, StatusCode::OK);
        let d: Value = serde_json::from_slice(&b).unwrap();
        let d = &d["data"];
        let (id, secret, token) = (
            d["AccessKeyId"].as_str().unwrap(),
            d["AccessKeySecret"].as_str().unwrap(),
            d["SecurityToken"].as_str().unwrap(),
        );
        let date = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(self.now.load(Ordering::SeqCst) as u64));
        let bucket = self.st.store.bucket();
        let canonical = format!("PUT\n\n{content_type}\n{date}\nx-oss-security-token:{token}\n/{bucket}/{key}");
        let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(canonical.as_bytes());
        let sig = STANDARD.encode(mac.finalize().into_bytes());
        let path = format!("/{}", key.replace('#', "%23").replace(' ', "%20"));
        let r = Request::builder()
            .method(Method::PUT)
            .uri(&path)
            .header(header::HOST, HOST)
            .header(header::DATE, date)
            .header(header::CONTENT_TYPE, content_type)
            .header("x-oss-security-token", token)
            .header(header::AUTHORIZATION, format!("OSS {id}:{sig}"))
            .body(Body::from(bytes.to_vec()))
            .unwrap();
        let res = self.app.clone().oneshot(r).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "OSS PUT {key}");
        format!("{ORIGIN}{path}")
    }

    /// GETs `uri` with the bearer every 20 ms until `done(&body)`; the body. Panics after 5 s.
    pub async fn poll_job(&self, uri: &str, done: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let (_, _, b) = self.call(Method::GET, uri, true, None, Body::empty()).await;
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            if done(&v) {
                return v;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "job at {uri} not done in 5 s: {v}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The category the request record holds for `method` and the recorded template, if any.
    pub async fn recorded(&self, method: &str, template: &str) -> Option<String> {
        sqlx::query_scalar("SELECT category FROM unknown_request WHERE method = ? AND template = ?")
            .bind(method)
            .bind(template)
            .fetch_optional(self.st.store.pool())
            .await
            .unwrap()
    }
}
