#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::store::Store;
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";

struct Harness {
    app: axum::Router,
    store: Store,
    account: String,
    login: String,
}

async fn harness(dir: &std::path::Path) -> Harness {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg = libreboox::config::load(&path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let clock = Arc::new(AtomicI64::new(1_800_000_000));
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let store = st.store.clone();
    let app = build(st).await.unwrap();
    let mut h = Harness { app, store, account: String::new(), login: String::new() };
    let code = h.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": code, "installationId": INSTALL, "nativeDeviceId": "s", "model": "Go 10.3"});
    let r = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/companion/enroll")
        .header(header::HOST, HOST)
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = h.app.clone().oneshot(r).await.unwrap();
    let p: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    h.account = p["account"]["account"].as_str().unwrap().to_owned();
    h.login = p["account"]["code"].as_str().unwrap().to_owned();
    h
}

struct Call<'a> {
    method: Method,
    uri: &'a str,
    auth: Option<String>,
    device: Option<&'a str>,
    body: Option<(&'a str, String)>,
}

fn get<'a>(uri: &'a str) -> Call<'a> {
    Call { method: Method::GET, uri, auth: None, device: Some("AA:BB"), body: None }
}

impl<'a> Call<'a> {
    fn bearer(mut self, t: &str) -> Self {
        self.auth = Some(format!("Bearer {t}"));
        self
    }
    fn raw_auth(mut self, t: &str) -> Self {
        self.auth = Some(t.to_owned());
        self
    }
    fn post(mut self) -> Self {
        self.method = Method::POST;
        self
    }
    fn form(mut self, f: String) -> Self {
        self.body = Some(("application/x-www-form-urlencoded", f));
        self
    }
    fn json(mut self, v: &Value) -> Self {
        self.body = Some(("application/json", v.to_string()));
        self
    }
}

async fn send(h: &Harness, c: Call<'_>) -> (StatusCode, Value) {
    let mut r = Request::builder().method(c.method).uri(c.uri).header(header::HOST, HOST);
    if let Some(a) = c.auth {
        r = r.header(header::AUTHORIZATION, a);
    }
    if let Some(d) = c.device {
        r = r.header("DeviceUniqueId", d);
    }
    let body = match c.body {
        Some((ct, b)) => {
            r = r.header(header::CONTENT_TYPE, ct);
            Body::from(b)
        }
        None => Body::empty(),
    };
    let res = h.app.clone().oneshot(r.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

async fn token_of(h: &Harness) -> String {
    let f = form(&[("account", &h.account), ("code", &h.login)]);
    let (s, b) = send(h, get("/api/1/users/signin").post().form(f)).await;
    assert_eq!(s, StatusCode::OK);
    b["data"]["token"].as_str().unwrap().to_owned()
}

fn targets(b: &Value) -> Vec<String> {
    b["data"].as_array().unwrap().iter().map(|x| x["target"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn useinfo_enables_default_and_requested_targets() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let f = form(&[("model", "Go103"), ("tag", "OCR")]);
    let (s, b) = send(&h, get("/api/1/userPowers/useinfo").post().bearer(&t).form(f)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((b["code"].clone(), b["result_code"].clone(), b["message"].clone()), (json!(0), json!(0), json!("")));
    assert_eq!(targets(&b), ["chatgptGPT", "normalReaderAiAssistant", "OCR"]);
    let now_ms = 1_800_000_000_i64 * 1000;
    for bean in b["data"].as_array().unwrap() {
        assert_eq!(bean["enable"], true);
        assert_eq!(bean["dayTimes"], 999_999);
        assert_eq!(bean["allTimes"], 999_999);
        assert_eq!(bean["usedDayTimes"], 0);
        assert_eq!(bean["usedAllTimes"], 0);
        assert_eq!(bean["isWarning"], false);
        assert_eq!(bean["level"], 0);
        assert_eq!(bean["engine"], "");
        assert_eq!(bean["updateAt"], now_ms);
    }
    assert_eq!(b["data"][2]["tag"], "OCR");
    // The raw token works as well, and a request with no body gets the defaults.
    let (s, b) = send(&h, get("/api/v2/userPowers/useinfo").post().raw_auth(&t)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(targets(&b), ["chatgptGPT", "normalReaderAiAssistant"]);
}

#[tokio::test]
async fn translation_tag_enables_the_onyx_engine() {
    // The translate service asks with tag `FY` and then looks up target `feishuFY` (ONYX); without
    // it the tablet reports its quota as used up and never sends the translation.
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let f = form(&[("model", "Go103"), ("tag", "FY")]);
    let (s, b) = send(&h, get("/api/1/userPowers/useinfo").post().bearer(&t).form(f)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(targets(&b), ["chatgptGPT", "normalReaderAiAssistant", "feishuFY"]);
    assert_eq!((b["data"][2]["tag"].clone(), b["data"][2]["enable"].clone()), (json!("FY"), json!(true)));
    let f = form(&[("model", "m"), ("target", "feishuFY"), ("count", "12")]);
    let (_, b) = send(&h, get("/api/1/userPowers/updateUseinfo").post().bearer(&t).form(f)).await;
    assert_eq!((b["data"]["target"].clone(), b["data"]["tag"].clone()), (json!("feishuFY"), json!("FY")));
}

#[tokio::test]
async fn speech_tag_enables_dictation() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let f = form(&[("model", "Go103"), ("tag", "NLP")]);
    let (_, b) = send(&h, get("/api/1/userPowers/useinfo").post().bearer(&t).form(f)).await;
    assert_eq!(targets(&b), ["chatgptGPT", "normalReaderAiAssistant", "onyxNLP"]);
}

#[tokio::test]
async fn update_and_uselimit_echo_beans() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let f = form(&[("model", "m"), ("target", "chatgptGPT"), ("count", "3")]);
    let (s, b) = send(&h, get("/api/1/userPowers/updateUseinfo").post().bearer(&t).form(f)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["result_code"], 0);
    assert_eq!(b["data"]["target"], "chatgptGPT");
    assert_eq!(b["data"]["enable"], true);
    assert_eq!(b["data"]["tag"], "GPT");
    assert_eq!(b["data"]["usedDayTimes"], 0);
    let f = form(&[("targets", "chatgptGPT,speechToText")]);
    let (s, b) = send(&h, get("/api/1/userPowers/uselimit").post().raw_auth(&t).form(f)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(targets(&b), ["chatgptGPT", "speechToText"]);
}

#[tokio::test]
async fn powers_need_a_device_token() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    for p in ["userPowers/useinfo", "userPowers/updateUseinfo", "userPowers/uselimit"] {
        let uri = format!("/api/1/{p}");
        assert_eq!(send(&h, get(&uri).post()).await.0, StatusCode::UNAUTHORIZED, "{p}");
        assert_eq!(send(&h, get(&uri).post().bearer("nope")).await.0, StatusCode::UNAUTHORIZED, "{p}");
    }
    assert_eq!(send(&h, get("/api/v2/boox/resource/batchUpdate").post()).await.0, StatusCode::UNAUTHORIZED);
    // Oversized forms are refused, and nothing is recorded as unknown.
    let big = format!("model={}", "a".repeat(70_000));
    assert_eq!(send(&h, get("/api/1/userPowers/useinfo").post().bearer(&t).form(big)).await.0, StatusCode::BAD_REQUEST);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM unknown_request").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(n, 0, "userPowers must not land in the unknown-request table");
}

#[tokio::test]
async fn batch_update_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    let body = json!({"items": [{"id": "x", "resourceType": "template", "version": 1}]});
    let (s, b) = send(&h, get("/api/v2/boox/resource/batchUpdate").post().raw_auth(&t).json(&body)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["result_code"], 0);
    assert_eq!(b["data"], json!({"items": []}));
}

#[tokio::test]
async fn layout_has_version() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let t = token_of(&h).await;
    for call in [get("/api/v2/boox/resource/layout"), get("/api/v2/boox/resource/layout").bearer(&t)] {
        let (s, b) = send(&h, call).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b["result_code"], 0);
        assert_eq!(b["data"], json!({"version": 1}));
    }
}
