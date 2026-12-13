//! The tablet's AI routes (spec §6.2.5, shapes in `docs/research/2026-12-ai-protocol.md`, "R§n"):
//! one dispatcher, one file per feature, and the helpers every feature uses.
//!
//! # Routing
//!
//! [`ROUTES`] lists every route libreboox answers; `boox::classify` sends a request [`owns`] takes
//! to [`handle`] (before the refusal table), keyed by the API-relative path (`/api/1`, `/api/v2`,
//! `/api` stripped) or, for [`FILES`], the raw path. Every other path below `service/ai`,
//! `service/asr` or `bookparse` stays refused.
//!
//! [`handle`] is the only registration point. Before a feature runs it:
//! 1. checks the device bearer ([`device`]), except for the three [`open_route`]s (`modelConfig`,
//!    the files upload with its own key, the transcription result URL): a missing or wrong bearer
//!    is a `401` envelope and nothing is read;
//! 2. refuses a body whose declared length is over the feature's [`LIMITS`] entry with a `413`
//!    envelope (a body without a declared length is capped by [`read_json`] / [`read_form`]).
//!
//! Each feature file exports `pub async fn handle(st: &AppState, key: &str, req: Request) -> Response`
//! and receives only requests of its own routes; `key` is the matched API-relative path (use
//! [`route`] for its pattern and [`segment`] for an `{id}`).
//!
//! # Answers
//!
//! The AI envelope is `{"code":c,"result_code":c,"message":m,"data":…}` ([`ok`], [`fail`],
//! [`not_set_up`]; HTTP errors: [`http_fail`]). Codes (R§0): [`NOT_SET_UP`] `100004`,
//! [`UPSTREAM_FAILED`] `100008` (map an [`AiError`] with [`upstream_failure`]), anything else
//! [`OTHER`] `-1`. Streams are NDJSON ([`Ndjson`], lines from [`stream_line`]). Images the tablet
//! names by URL are read from the own store only ([`images`], `oss::read_own`).
//!
//! # Capture
//!
//! With capture on (`ai::capture`), [`read_json`] and [`read_form`] record what the tablet sent
//! (a body over its limit as `Omitted`), every [`Ndjson`] line is recorded as it is sent, and
//! [`handle`] records each JSON answer (its `ToTablet` entry). A feature that reads a body another
//! way (multipart, audio) records its own `Omitted` entry.
//!
//! Nothing here logs a body, a prompt, an answer, a URL with its query, a key or a device id.

pub mod asr;
pub mod bookparse;
pub mod chat;
pub mod conversations;
pub mod lists;
pub mod minutes;
pub mod reading;
pub mod store;
pub mod translate;

use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::sinks::{self, Category};
use super::{account, envelope};
use crate::ai::capture::{self, Capture, Dir, Entry};
use crate::ai::client::{AiError, Part};
use crate::app::AppState;

/// Which feature file answers a route. (Not `settings::Feature`, which names upstream models.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// `modelConfig`, `ai/prompt/list` (`lists.rs`).
    Lists,
    /// Conversation storage and `users/anonymousId` (`conversations.rs`).
    Conversations,
    /// `sendMessageWithStream` (`chat.rs`).
    Chat,
    /// `service/ai/reading` (`reading.rs`).
    Reading,
    /// `translateViaStream`, `translate` (`translate.rs`).
    Translate,
    /// `bookparse/*` and the files upload (`bookparse.rs`).
    BookParse,
    /// `service/ai/meetings/*` (`minutes.rs`).
    Minutes,
    /// `service/asr/*` (`asr.rs`).
    Asr,
}

impl Feature {
    /// The feature's name, also its [`LIMITS`] key.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lists => "lists",
            Self::Conversations => "conversations",
            Self::Chat => "chat",
            Self::Reading => "reading",
            Self::Translate => "translate",
            Self::BookParse => "bookparse",
            Self::Minutes => "minutes",
            Self::Asr => "asr",
        }
    }
}

/// The one route at the root of libreboox's origin, not below the API: the book upload (R§6.2).
pub const FILES: &str = "/compatible-mode/v1/files";

/// Every AI route: method, path pattern (API-relative; `{id}` is one non-empty segment), feature.
#[rustfmt::skip]
pub const ROUTES: &[(&str, &str, Feature)] = &[
    ("POST", "/service/sendMessageWithStream", Feature::Chat),
    ("POST", "/service/ai/reading", Feature::Reading),
    ("POST", "/service/translateViaStream", Feature::Translate),
    ("POST", "/service/translate", Feature::Translate),
    ("GET", "/service/ai/modelConfig", Feature::Lists),
    ("GET", "/ai/prompt/list", Feature::Lists),
    ("GET", "/service/ai/conversation", Feature::Conversations),
    ("POST", "/service/ai/conversation", Feature::Conversations),
    ("DELETE", "/service/ai/conversation", Feature::Conversations),
    ("PUT", "/service/ai/conversation/{id}", Feature::Conversations),
    ("DELETE", "/service/ai/conversation/{id}", Feature::Conversations),
    ("GET", "/service/ai/conversation/{id}/record", Feature::Conversations),
    ("POST", "/service/ai/conversation/{id}/interrupt", Feature::Conversations),
    ("DELETE", "/service/ai/conversation/{id}/record/{id}", Feature::Conversations),
    ("GET", "/users/anonymousId", Feature::Conversations),
    ("GET", "/bookparse/usageInfo", Feature::BookParse),
    ("GET", "/bookparse/log", Feature::BookParse),
    ("GET", "/bookparse/query", Feature::BookParse),
    ("GET", "/bookparse/record/{id}", Feature::BookParse),
    ("POST", "/bookparse/activate", Feature::BookParse),
    ("POST", "/bookparse/async", Feature::BookParse),
    ("POST", FILES, Feature::BookParse),
    ("GET", "/service/ai/meetings/options", Feature::Minutes),
    ("GET", "/service/ai/meetings/queryMinutes", Feature::Minutes),
    ("POST", "/service/ai/meetings/minutes", Feature::Minutes),
    ("GET", "/service/asr/languages", Feature::Asr),
    ("POST", "/service/asr/createTask", Feature::Asr),
    ("POST", "/service/asr/getTask", Feature::Asr),
    ("GET", "/service/asr/result/{id}", Feature::Asr),
];

/// Whether `pattern` matches `key` segment by segment (`{id}`: any non-empty segment).
fn matches(pattern: &str, key: &str) -> bool {
    let (mut p, mut k) = (pattern.split('/'), key.split('/'));
    loop {
        match (p.next(), k.next()) {
            (None, None) => return true,
            (Some("{id}"), Some(s)) if !s.is_empty() => {}
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
}

/// The route `key` (API-relative path, or [`FILES`]) matches for `method`: its pattern and feature.
pub fn route(method: &Method, key: &str) -> Option<(&'static str, Feature)> {
    ROUTES.iter().find(|(m, p, _)| method.as_str() == *m && matches(p, key)).map(|(_, p, f)| (*p, *f))
}

/// The feature that answers `method` and `key`, if libreboox answers it (see [`ROUTES`]).
pub fn owns(method: &Method, key: &str) -> Option<Feature> {
    route(method, key).map(|(_, f)| f)
}

/// The routes that take no device bearer: the model list (R§3), the files upload (it checks the
/// raw files key, R§6.2) and the transcription result (an unguessable 128-bit id, R§9b).
pub fn open_route(pattern: &str) -> bool {
    matches!(pattern, "/service/ai/modelConfig" | FILES | "/service/asr/result/{id}")
}

/// Segment `n` of `key` (0 is the first after the leading `/`), percent-decoded; `None` if absent
/// or not UTF-8. For `/service/ai/conversation/{id}/record/{id}` the ids are segments 3 and 5.
pub fn segment(key: &str, n: usize) -> Option<String> {
    let raw = key.strip_prefix('/')?.split('/').nth(n)?;
    percent_encoding::percent_decode_str(raw).decode_utf8().ok().map(|s| s.into_owned())
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// Body limits (SEC-12) by feature ([`Feature::as_str`]), plus `files` (the book upload, streamed
/// to disk), `image` (one image read from the own store) and `audio` (one recording read from
/// it). Over a body limit is a `413` envelope.
pub const LIMITS: &[(&str, usize)] = &[
    ("chat", MIB),
    ("translate", MIB),
    ("reading", 4 * MIB),
    ("conversations", 256 * KIB),
    ("minutes", 256 * KIB),
    ("bookparse", 256 * KIB),
    ("asr", 64 * KIB),
    // GETs only; no body is expected.
    ("lists", 64 * KIB),
    ("files", 128 * MIB),
    ("image", 10 * MIB),
    ("audio", 100 * MIB),
];

/// The [`LIMITS`] entry for `feature`; an unknown name gets the smallest (64 KiB).
pub fn limit(feature: &str) -> usize {
    LIMITS.iter().find(|(f, _)| *f == feature).map_or(64 * KIB, |(_, n)| *n)
}

/// At most this many images per message are sent upstream ([`images`]).
pub const IMAGES_MAX: usize = 10;

/// AI is not set up for the feature (R§0 `NO_USAGE_PERMISSION`).
pub const NOT_SET_UP: i64 = 100_004;
/// The upstream failed or timed out (R§0 `GENERATE_EXCEPTIONAL`).
pub const UPSTREAM_FAILED: i64 = 100_008;
/// Anything else (R§0 `UNKNOWN`).
pub const OTHER: i64 = -1;
pub const MSG_NOT_SET_UP: &str = "AI is not set up in libreboox.";
pub const MSG_NO_ANSWER: &str = "The AI endpoint did not answer.";
pub const MSG_REFUSED: &str = "The AI endpoint refused the request.";
pub const MSG_NO_LIVE: &str = "Live transcription is not available.";

/// The code and message the tablet gets for an upstream failure: `100008`, and "refused" when the
/// endpoint turned the call down (key, request, rate limit, redirect), else "did not answer".
pub fn upstream_failure(e: &AiError) -> (i64, &'static str) {
    let msg = match e {
        AiError::Auth | AiError::Refused(_) | AiError::Busy | AiError::Redirect => MSG_REFUSED,
        _ => MSG_NO_ANSWER,
    };
    (UPSTREAM_FAILED, msg)
}

/// `200` with `{"code":0,"result_code":0,"message":"","data":data}`.
pub fn ok(data: Value) -> Response {
    Json(json!({"code": 0, "result_code": 0, "message": "", "data": data})).into_response()
}

/// `200` with `{"code":code,"result_code":code,"message":message,"data":null}`.
pub fn fail(code: i64, message: &str) -> Response {
    Json(json!({"code": code, "result_code": code, "message": message, "data": null})).into_response()
}

/// `fail(100004, "AI is not set up in libreboox.")`.
pub fn not_set_up() -> Response {
    fail(NOT_SET_UP, MSG_NOT_SET_UP)
}

/// `status` with the envelope, code `-1` and `message`.
pub fn http_fail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"code": OTHER, "result_code": OTHER, "message": message, "data": null}))).into_response()
}

fn too_large() -> Response {
    http_fail(StatusCode::PAYLOAD_TOO_LARGE, "The request is too large.")
}

fn bad_request() -> Response {
    http_fail(StatusCode::BAD_REQUEST, "The request is not valid.")
}

/// What `docs/endpoints.md` lists as "Today" for a path: refused paths `404`, recorded as refused;
/// other account-API paths `501`, recorded as unknown; anything else `404`, recorded as unknown.
pub async fn today(st: &AppState, method: &Method, path: &str) -> Response {
    match super::listed(path) {
        Some(cat) => sinks::refuse(&st.store, method, path, cat).await,
        None if super::account_route(path) => {
            sinks::record(&st.store, method, path, Category::Unknown).await;
            envelope::fail(StatusCode::NOT_IMPLEMENTED)
        }
        None => {
            sinks::record(&st.store, method, path, Category::Unknown).await;
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// The device bearer of a live, unrevoked tablet; else the `401` envelope (`503` when the
/// database cannot be read).
pub async fn device(st: &AppState, h: &HeaderMap) -> Result<(), Response> {
    account::authenticate(st, h).await.map_err(|status| http_fail(status, status.canonical_reason().unwrap_or("Error")))
}

/// The request headers a capture entry keeps (the same allowlist the capture writer applies).
fn capture_headers(h: &HeaderMap) -> Vec<(String, String)> {
    ["content-type", "accept", "version", "language", "device-lang"]
        .into_iter()
        .filter_map(|n| h.get(n).and_then(|v| v.to_str().ok()).map(|v| (n.to_owned(), v.to_owned())))
        .collect()
}

fn content_type(h: &HeaderMap) -> String {
    h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned()
}

/// The body length the request declares (`Content-Length`, else an exact size hint).
fn declared_len(req: &Request) -> Option<u64> {
    let header = req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.trim().parse().ok());
    header.or_else(|| req.body().size_hint().exact())
}

fn record_omitted(cap: &Capture, route: &'static str, parts_headers: &HeaderMap, bytes: u64) {
    cap.record(Entry {
        route,
        dir: Dir::FromTablet,
        status: None,
        headers: capture_headers(parts_headers),
        body: capture::Body::Omitted { bytes, content_type: content_type(parts_headers) },
    });
}

/// The whole body, at most `max` bytes: `413` over it, `400` when it breaks off.
async fn read_body(st: &AppState, route: &'static str, req: Request, max: usize) -> Result<(Parts, Bytes), Response> {
    let declared = declared_len(&req);
    let (parts, body) = req.into_parts();
    let cap = &st.ai.capture;
    if let Some(n) = declared.filter(|n| *n > max as u64) {
        record_omitted(cap, route, &parts.headers, n);
        return Err(too_large());
    }
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return Err(bad_request());
        };
        if buf.len() + chunk.len() > max {
            record_omitted(cap, route, &parts.headers, (buf.len() + chunk.len()) as u64);
            return Err(too_large());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((parts, Bytes::from(buf)))
}

/// Reads a JSON body of at most `max` bytes (use [`limit`]) and parses it as `T`: `413` over the
/// limit, `400` when it is not `T`. The body is recorded for capture under `route` first.
pub async fn read_json<T: DeserializeOwned>(
    st: &AppState,
    route: &'static str,
    req: Request,
    max: usize,
) -> Result<(Parts, T), Response> {
    let (parts, bytes) = read_body(st, route, req, max).await?;
    let body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(_) => capture::Body::Json(bytes.clone()),
        Err(_) => capture::Body::Text(String::from_utf8_lossy(&bytes).into_owned()),
    };
    st.ai.capture.record(Entry {
        route,
        dir: Dir::FromTablet,
        status: None,
        headers: capture_headers(&parts.headers),
        body,
    });
    let v = serde_json::from_slice::<T>(&bytes).map_err(|_| bad_request())?;
    Ok((parts, v))
}

/// Reads a form body (`application/x-www-form-urlencoded`) of at most `max` bytes: its fields in
/// order (`413` over the limit). Recorded for capture under `route`.
pub async fn read_form(
    st: &AppState,
    route: &'static str,
    req: Request,
    max: usize,
) -> Result<(Parts, Vec<(String, String)>), Response> {
    let (parts, bytes) = read_body(st, route, req, max).await?;
    st.ai.capture.record(Entry {
        route,
        dir: Dir::FromTablet,
        status: None,
        headers: capture_headers(&parts.headers),
        body: capture::Body::Text(String::from_utf8_lossy(&bytes).into_owned()),
    });
    let fields = url::form_urlencoded::parse(&bytes).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    Ok((parts, fields))
}

/// An NDJSON answer to the tablet (R§1): `Content-Type: text/plain; charset=utf-8`, one JSON object
/// per line, ended at EOF.
pub struct Ndjson;

impl Ndjson {
    /// The response to return now, and the sender that writes its lines. The answer ends when the
    /// [`NdjsonTx`] (and every clone) is dropped; move it into the task that streams.
    pub fn response(st: &AppState, route: &'static str) -> (NdjsonTx, Response) {
        let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
        let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|b| (Ok::<_, Infallible>(b), rx))
        }));
        let mut res = Response::new(body);
        let h = res.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        // nginx would otherwise hold lines back until its buffer fills.
        h.insert("x-accel-buffering", HeaderValue::from_static("no"));
        let tx = NdjsonTx {
            tx,
            capture: st.ai.capture.clone(),
            route,
            keepalive: st.ai.timings.keepalive,
            last: Arc::new(Mutex::new(Instant::now())),
        };
        (tx, res)
    }
}

/// Writes the lines of an [`Ndjson`] answer.
#[derive(Clone)]
pub struct NdjsonTx {
    tx: mpsc::UnboundedSender<Bytes>,
    capture: Capture,
    route: &'static str,
    keepalive: Duration,
    /// When the last line went out (or the answer started).
    last: Arc<Mutex<Instant>>,
}

impl NdjsonTx {
    /// Sends `v` as one line (recorded for capture). `false` when the tablet has gone; stop then.
    pub fn line(&self, v: &Value) -> bool {
        let mut line = v.to_string();
        line.push('\n');
        self.capture.record(Entry {
            route: self.route,
            dir: Dir::ToTablet,
            status: Some(200),
            headers: Vec::new(),
            body: capture::Body::Text(line.clone()),
        });
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        self.tx.send(Bytes::from(line)).is_ok()
    }

    /// Whether a keepalive line is due: no line for `Timings::keepalive` (20 s; the tablet's read
    /// timeout is 60 s, R§1).
    pub fn keepalive_due(&self) -> bool {
        Instant::now() >= self.next_keepalive()
    }

    /// When the next keepalive line is due unless a line goes out before: wait on it with
    /// `tokio::time::sleep_until` next to the upstream stream.
    pub fn next_keepalive(&self) -> Instant {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) + self.keepalive
    }

    /// Whether the tablet has gone (the answer's body was dropped).
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// One `AssistantResponseInfo` line (R§1):
/// `{"result_code":code,"message":message,"final":final_,"follow_up_start":…,"data":{"resList":…,"totalWord":…,"userRecordId":…,"aiRecordId":…}}`.
#[allow(clippy::too_many_arguments)]
pub fn stream_line(
    code: i64,
    message: &str,
    final_: bool,
    follow_up_start: bool,
    res_list: Vec<String>,
    total_word: usize,
    user_record: &str,
    ai_record: &str,
) -> Value {
    json!({
        "result_code": code,
        "message": message,
        "final": final_,
        "follow_up_start": follow_up_start,
        "data": {
            "resList": res_list,
            "totalWord": total_word,
            "userRecordId": user_record,
            "aiRecordId": ai_record,
        },
    })
}

/// The image MIME type of a stored object: its content type if it is `image/*`, else sniffed from
/// the first bytes (PNG, JPEG, GIF, WebP); `None` if it is no image.
fn image_mime(content_type: &str, bytes: &[u8]) -> Option<String> {
    let ct = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if ct.starts_with("image/") && ct.len() > 6 {
        return Some(ct);
    }
    let sniffed = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        return None;
    };
    Some(sniffed.to_owned())
}

/// The images `urls` name, as upstream parts, in order: only objects of libreboox's own store
/// (`oss::read_own`; nothing is fetched), at most [`IMAGES_MAX`], each at most the `image` limit
/// (10 MiB) and an image. The others are dropped; a warning says how many, nothing more.
pub async fn images(st: &AppState, urls: &[String]) -> Vec<Part> {
    let max = limit("image") as u64;
    let mut parts = Vec::new();
    let mut dropped = 0usize;
    for url in urls {
        if parts.len() == IMAGES_MAX {
            dropped += 1;
            continue;
        }
        match super::oss::read_own(st, url, max).await {
            Ok(Some(blob)) => match image_mime(&blob.content_type, &blob.bytes) {
                Some(mime) => parts.push(Part::Image { mime, bytes: blob.bytes }),
                None => dropped += 1,
            },
            Ok(None) => dropped += 1,
            Err(e) => {
                tracing::warn!(error = %e, "AI: an own image could not be read");
                dropped += 1;
            }
        }
    }
    if dropped > 0 {
        tracing::warn!(dropped, "AI: images dropped (not in libreboox's own store, too large, or over 10)");
    }
    parts
}

/// Answers an AI route: device check, body limit, then the feature (see the module docs).
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let Some((pattern, feature)) = route(req.method(), key) else {
        return today(st, req.method(), req.uri().path()).await;
    };
    if !open_route(pattern)
        && let Err(res) = device(st, req.headers()).await
    {
        return captured(st, pattern, res).await;
    }
    let max = limit(if pattern == FILES { "files" } else { feature.as_str() });
    if let Some(n) = declared_len(&req).filter(|n| *n > max as u64) {
        record_omitted(&st.ai.capture, pattern, req.headers(), n);
        return captured(st, pattern, too_large()).await;
    }
    let res = match feature {
        Feature::Lists => lists::handle(st, key, req).await,
        Feature::Conversations => conversations::handle(st, key, req).await,
        Feature::Chat => chat::handle(st, key, req).await,
        Feature::Reading => reading::handle(st, key, req).await,
        Feature::Translate => translate::handle(st, key, req).await,
        Feature::BookParse => bookparse::handle(st, key, req).await,
        Feature::Minutes => minutes::handle(st, key, req).await,
        Feature::Asr => asr::handle(st, key, req).await,
    };
    captured(st, pattern, res).await
}

/// Answers above this size are recorded as `Omitted`.
const CAPTURE_INLINE: u64 = 256 * KIB as u64;

/// Records a JSON answer for capture and returns it unchanged. Streamed answers ([`Ndjson`]) record
/// their own lines; other content types are not recorded.
async fn captured(st: &AppState, route: &'static str, res: Response) -> Response {
    let ct = content_type(res.headers());
    if !ct.starts_with("application/json") {
        return res;
    }
    let status = Some(res.status().as_u16());
    let Some(len) = res.body().size_hint().exact() else {
        return res;
    };
    if len > CAPTURE_INLINE {
        st.ai.capture.record(Entry {
            route,
            dir: Dir::ToTablet,
            status,
            headers: Vec::new(),
            body: capture::Body::Omitted { bytes: len, content_type: ct },
        });
        return res;
    }
    let (parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, CAPTURE_INLINE as usize).await else {
        return http_fail(StatusCode::INTERNAL_SERVER_ERROR, "The answer could not be built.");
    };
    st.ai.capture.record(Entry {
        route,
        dir: Dir::ToTablet,
        status,
        headers: Vec::new(),
        body: capture::Body::Json(bytes.clone()),
    });
    Response::from_parts(parts, Body::from(bytes))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn routes_match_whole_segments() {
        let m = |s: &str| Method::from_bytes(s.as_bytes()).unwrap();
        assert_eq!(owns(&m("POST"), "/service/sendMessageWithStream"), Some(Feature::Chat));
        assert_eq!(owns(&m("GET"), "/service/sendMessageWithStream"), None);
        assert_eq!(
            route(&m("DELETE"), "/service/ai/conversation/a/record/b"),
            Some(("/service/ai/conversation/{id}/record/{id}", Feature::Conversations))
        );
        assert_eq!(owns(&m("DELETE"), "/service/ai/conversation//record/b"), None);
        assert_eq!(owns(&m("GET"), "/service/ai/conversation/a/record/b"), None);
        assert_eq!(owns(&m("GET"), "/service/asr/result/"), None);
        assert_eq!(owns(&m("GET"), "/service/asr/result/x/y"), None);
        assert_eq!(owns(&m("POST"), FILES), Some(Feature::BookParse));
        assert_eq!(owns(&m("POST"), "/service/ai/meetings/push"), None);
        assert!(open_route("/service/asr/result/{id}") && open_route(FILES) && open_route("/service/ai/modelConfig"));
        assert!(!open_route("/service/ai/conversation"));
        for (_, p, f) in ROUTES {
            assert!(LIMITS.iter().any(|(n, _)| n == &f.as_str()), "{p}");
        }
    }

    #[test]
    fn segment_decodes() {
        let k = "/service/ai/conversation/a%20b/record/r1";
        assert_eq!(segment(k, 3).as_deref(), Some("a b"));
        assert_eq!(segment(k, 5).as_deref(), Some("r1"));
        assert_eq!(segment(k, 6), None);
    }

    #[test]
    fn stream_line_has_the_r1_shape() {
        let v = stream_line(0, "", true, false, vec!["Hi".into()], 2, "u", "a");
        assert_eq!(
            v,
            json!({"result_code": 0, "message": "", "final": true, "follow_up_start": false,
                   "data": {"resList": ["Hi"], "totalWord": 2, "userRecordId": "u", "aiRecordId": "a"}})
        );
    }

    #[test]
    fn upstream_failures_map_to_100008() {
        assert_eq!(upstream_failure(&AiError::Auth), (100_008, MSG_REFUSED));
        assert_eq!(upstream_failure(&AiError::Refused(400)), (100_008, MSG_REFUSED));
        assert_eq!(upstream_failure(&AiError::Timeout), (100_008, MSG_NO_ANSWER));
        assert_eq!(upstream_failure(&AiError::Status(500)), (100_008, MSG_NO_ANSWER));
    }

    #[test]
    fn image_mime_trusts_image_types_and_sniffs_the_rest() {
        assert_eq!(image_mime("image/png; x=y", b"").as_deref(), Some("image/png"));
        assert_eq!(image_mime("application/octet-stream", &[0xff, 0xd8, 0xff, 0]).as_deref(), Some("image/jpeg"));
        assert_eq!(image_mime("", b"RIFF\0\0\0\0WEBPVP8 ").as_deref(), Some("image/webp"));
        assert_eq!(image_mime("text/html", b"<html>"), None);
        assert_eq!(image_mime("image/", b"x"), None);
    }

    #[tokio::test]
    async fn envelopes() {
        let body = |r: Response| async {
            let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            serde_json::from_slice::<Value>(&b).unwrap()
        };
        assert_eq!(body(ok(json!([1]))).await, json!({"code": 0, "result_code": 0, "message": "", "data": [1]}));
        let r = not_set_up();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            body(r).await,
            json!({"code": 100_004, "result_code": 100_004, "message": "AI is not set up in libreboox.", "data": null})
        );
        let r = http_fail(StatusCode::UNAUTHORIZED, "Unauthorized");
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(body(r).await["code"], -1);
    }
}
