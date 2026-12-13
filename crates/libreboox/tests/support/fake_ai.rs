//! An in-process OpenAI-compatible upstream for tests.
//!
//! `FakeAi::start()` (inside a Tokio runtime) serves on a free loopback port; `url` is the base the
//! owner would enter, ending in `/v1`. Every request, whatever its path or method, is recorded as a
//! `Call` and answered with the next `Script`: `script` queues one, and queued scripts are consumed
//! one per request in the order the requests arrive (not by path), so script and call in the same
//! order. Once the queue is empty the last one used answers again. With nothing scripted the answer
//! is `500`.
//!
//! `serve_models` sets a standing answer for `GET …/models`: it is recorded like every call but
//! consumes no queued script, so pages that list models do not disturb the queue.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Request};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// One scripted answer.
#[derive(Debug, Clone)]
pub enum Script {
    /// `text/event-stream`: one chat-completion delta per string (`choices[0].delta.content`), the
    /// given pause between chunks, then `data: [DONE]`.
    Sse(Vec<String>, Duration),
    /// `text/event-stream` written verbatim, one body frame per element (10 ms apart, so each
    /// arrives as its own read), then end of body. No `[DONE]` is added.
    SseRaw(Vec<Vec<u8>>),
    /// `200` with this JSON body.
    Json(Value),
    /// This status with an OpenAI-style error body `{"error":{"message":…}}`.
    Status(u16),
    /// Accepts the request and never answers.
    Hang,
    /// `text/event-stream`: these deltas (10 ms apart), then the connection is broken off without
    /// `[DONE]` or a clean end of body.
    DropAfter(Vec<String>),
    /// `200` with this JSON body, as `audio/transcriptions` answers.
    Transcription(Value),
    /// `200` with an OpenAI `models` list holding these ids.
    Models(Vec<&'static str>),
    /// Waits this long, then answers with the inner script (headers and first byte come late).
    Delay(Duration, Box<Script>),
}

/// One recorded request.
#[derive(Debug, Clone)]
pub struct Call {
    /// The HTTP method, e.g. `POST`.
    pub method: String,
    /// The URL path, e.g. `/v1/chat/completions`.
    pub path: String,
    /// The URL query, e.g. `after_id=m2`, if any.
    pub query: Option<String>,
    /// The `Authorization` header as sent, e.g. `Bearer k-123`.
    pub auth: Option<String>,
    /// A JSON body as sent; `Null` for an empty body; a string for a non-JSON body. A multipart
    /// body is an object keyed by field name: a text field's value, or for a file
    /// `{"filename", "len", "sha256" (hex), "content_type"}` (a repeated name keeps its last
    /// value). A multipart body that cannot be read also holds `"_multipart_error": <message>`.
    pub body: Value,
}

#[derive(Default)]
struct Inner {
    /// The standing answer for `GET …/models`, if set.
    models: Option<Script>,
    scripts: VecDeque<Script>,
    last: Option<Script>,
    calls: Vec<Call>,
}

pub struct FakeAi {
    pub url: String,
    inner: Arc<Mutex<Inner>>,
}

impl FakeAi {
    pub fn start() -> FakeAi {
        let inner = Arc::new(Mutex::new(Inner::default()));
        let state = inner.clone();
        let app =
            Router::new().fallback(move |req: Request| handle(state.clone(), req)).layer(DefaultBodyLimit::disable());
        let std = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std.set_nonblocking(true).unwrap();
        let addr = std.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(std).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeAi { url: format!("http://{addr}/v1"), inner }
    }

    /// Queues the answer for the next request (see the module docs).
    pub fn script(&self, s: Script) {
        self.inner.lock().unwrap().scripts.push_back(s);
    }

    /// Answers every `GET …/models` with `s` from now on, outside the queue.
    pub fn serve_models(&self, s: Script) {
        self.inner.lock().unwrap().models = Some(s);
    }

    /// The requests to `…/models` so far.
    pub fn model_calls(&self) -> usize {
        self.calls().iter().filter(|c| c.path.ends_with("/models")).count()
    }

    /// Every request so far, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.inner.lock().unwrap().calls.clone()
    }
}

async fn handle(inner: Arc<Mutex<Inner>>, req: Request) -> Response {
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);
    let auth = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let multipart = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("multipart/form-data"));
    let body = if multipart { read_multipart(req).await } else { read_json(req).await };
    let script = {
        let mut g = inner.lock().unwrap();
        let standing = (method == "GET" && path.ends_with("/models")).then(|| g.models.clone()).flatten();
        g.calls.push(Call { method, path, query, auth, body });
        if standing.is_some() {
            standing
        } else if let Some(s) = g.scripts.pop_front() {
            g.last = Some(s.clone());
            Some(s)
        } else {
            g.last.clone()
        }
    };
    match script {
        Some(s) => respond(s).await,
        None => (StatusCode::INTERNAL_SERVER_ERROR, "nothing scripted").into_response(),
    }
}

async fn read_json(req: Request) -> Value {
    let b = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default();
    if b.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&b).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&b).into_owned()))
}

async fn read_multipart(req: Request) -> Value {
    let mut out = Map::new();
    let error = |mut out: Map<String, Value>, e: String| {
        out.insert("_multipart_error".into(), Value::String(e));
        Value::Object(out)
    };
    let mut mp = match Multipart::from_request(req, &()).await {
        Ok(mp) => mp,
        Err(e) => return error(out, e.body_text()),
    };
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return error(out, e.body_text()),
        };
        let name = field.name().unwrap_or_default().to_owned();
        let file = field.file_name().map(str::to_owned);
        let content_type = field.content_type().map(str::to_owned);
        let bytes = match field.bytes().await {
            Ok(b) => b,
            Err(e) => return error(out, e.body_text()),
        };
        let v = match file {
            Some(f) => json!({
                "filename": f,
                "len": bytes.len(),
                "sha256": hex::encode(Sha256::digest(&bytes)),
                "content_type": content_type,
            }),
            None => Value::String(String::from_utf8_lossy(&bytes).into_owned()),
        };
        out.insert(name, v);
    }
    Value::Object(out)
}

fn delta(s: &str) -> Vec<u8> {
    format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {"content": s}}]})).into_bytes()
}

/// A body that sends `frames` with `gap` before each but the first, then ends, or breaks off when
/// `fail` is set (after another `gap`, so the frames before reach the client).
fn paced(frames: Vec<Vec<u8>>, gap: Duration, fail: bool) -> Body {
    let state = (VecDeque::from(frames), true, fail);
    Body::from_stream(futures_util::stream::unfold(state, move |(mut frames, first, fail)| async move {
        let frame = match frames.pop_front() {
            Some(f) => f,
            None if fail => {
                tokio::time::sleep(gap).await;
                return Some((Err(std::io::Error::other("scripted drop")), (frames, false, false)));
            }
            None => return None,
        };
        if !first {
            tokio::time::sleep(gap).await;
        }
        Some((Ok(Bytes::from(frame)), (frames, false, fail)))
    }))
}

fn sse(body: Body) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn respond(s: Script) -> Response {
    let pace = Duration::from_millis(10);
    match s {
        Script::Sse(chunks, gap) => {
            let mut frames: Vec<Vec<u8>> = chunks.iter().map(|c| delta(c)).collect();
            frames.push(b"data: [DONE]\n\n".to_vec());
            sse(paced(frames, gap, false))
        }
        Script::SseRaw(frames) => sse(paced(frames, pace, false)),
        Script::DropAfter(chunks) => sse(paced(chunks.iter().map(|c| delta(c)).collect(), pace, true)),
        Script::Json(v) | Script::Transcription(v) => axum::Json(v).into_response(),
        Script::Status(c) => {
            let code = StatusCode::from_u16(c).unwrap();
            (code, axum::Json(json!({"error": {"message": "scripted", "code": c}}))).into_response()
        }
        Script::Hang => std::future::pending().await,
        Script::Delay(d, inner) => {
            tokio::time::sleep(d).await;
            Box::pin(respond(*inner)).await
        }
        Script::Models(ids) => {
            let data: Vec<Value> = ids.iter().map(|id| json!({"id": id, "object": "model"})).collect();
            axum::Json(json!({"object": "list", "data": data})).into_response()
        }
    }
}
