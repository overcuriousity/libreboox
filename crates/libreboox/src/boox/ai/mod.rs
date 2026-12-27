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
//! 1. checks the device bearer ([`device`]), except for the six [`open_route`]s (`modelConfig`,
//!    `ai/prompt/list`, the files upload with its own key, the transcription result URL): a missing or wrong bearer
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
//! [`OTHER`] `-1`; a failure inside libreboox is [`internal`] (`200`, `-1`, [`MSG_INTERNAL`]) on
//! every route, or a final line with that code and message on a stream. Streams are NDJSON ([`Ndjson`], lines from [`stream_line`]). Images the tablet
//! names by URL are read from the own store only ([`images`], `oss::read_own`).
//!
//! # Capture
//!
//! With capture on (`ai::capture`), [`read_json`] and [`read_form`] record what the tablet sent
//! (a body over its limit as `Omitted`), every [`Ndjson`] line is queued as it is sent and
//! recorded in order by its own task (so the capture file never holds up the stream), and
//! [`handle`] records each JSON answer (its `ToTablet` entry). All go through
//! `ai::capture::record` with every request header: the writer keeps its allowlist and removes the
//! other headers' values (the device bearer, ids) from the entry. A feature that reads a body
//! another way (multipart, audio) records its own `Omitted` entry.
//!
//! # Streamed bodies
//!
//! [`handle`] refuses only a body whose *declared* length is over the limit. A body read without
//! [`read_json`] / [`read_form`] (the [`FILES`] multipart, audio) must be capped chunk by chunk by
//! its reader: [`capped`] with `limit("files")` / `limit("audio")` (or [`read_capped`] to read it
//! into memory), so a chunked body without `Content-Length` cannot pass the cap.
//!
//! Nothing here logs a body, a prompt, an answer, a URL with its query, a key or a device id.

pub mod asr;
pub mod bookparse;
pub mod chat;
pub mod conversations;
pub mod lists;
pub mod live;
pub mod minutes;
pub mod ocr;
pub mod reading;
pub mod store;
pub mod translate;

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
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
use crate::ai::capture::{self, Dir, Entry};
use crate::ai::client::{AiError, Part};
use crate::ai::jobs::{FailKind, JobError};
use crate::app::AppState;

/// Which feature file answers a route. (Not `settings::Feature`, which names upstream models.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handler {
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
    /// `service/ocr`, `service/ocr/file` (`ocr.rs`).
    Ocr,
}

impl Handler {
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
            Self::Ocr => "ocr",
        }
    }
}

/// The one route at the root of libreboox's origin, not below the API: the book upload (R§6.2).
pub const FILES: &str = "/compatible-mode/v1/files";

/// Every AI route: method, path pattern (API-relative; `{id}` is one non-empty segment), feature.
#[rustfmt::skip]
pub const ROUTES: &[(&str, &str, Handler)] = &[
    ("POST", "/service/sendMessageWithStream", Handler::Chat),
    ("POST", "/service/ai/reading", Handler::Reading),
    ("POST", "/service/translateViaStream", Handler::Translate),
    ("POST", "/service/translate", Handler::Translate),
    ("GET", "/service/ai/modelConfig", Handler::Lists),
    ("GET", "/ai/prompt/list", Handler::Lists),
    ("GET", "/service/ai/conversation", Handler::Conversations),
    ("POST", "/service/ai/conversation", Handler::Conversations),
    ("DELETE", "/service/ai/conversation", Handler::Conversations),
    ("PUT", "/service/ai/conversation/{id}", Handler::Conversations),
    ("DELETE", "/service/ai/conversation/{id}", Handler::Conversations),
    ("GET", "/service/ai/conversation/{id}/record", Handler::Conversations),
    ("POST", "/service/ai/conversation/{id}/interrupt", Handler::Conversations),
    ("DELETE", "/service/ai/conversation/{id}/record/{id}", Handler::Conversations),
    ("GET", "/users/anonymousId", Handler::Conversations),
    ("GET", "/bookparse/usageInfo", Handler::BookParse),
    ("GET", "/bookparse/log", Handler::BookParse),
    ("GET", "/bookparse/query", Handler::BookParse),
    ("GET", "/bookparse/record/{id}", Handler::BookParse),
    ("POST", "/bookparse/activate", Handler::BookParse),
    ("POST", "/bookparse/async", Handler::BookParse),
    ("POST", FILES, Handler::BookParse),
    ("GET", "/service/ai/meetings/options", Handler::Minutes),
    ("GET", "/service/ai/meetings/queryMinutes", Handler::Minutes),
    ("POST", "/service/ai/meetings/minutes", Handler::Minutes),
    ("GET", "/service/asr/languages", Handler::Asr),
    ("GET", "/service/asr/token", Handler::Asr),
    ("POST", "/service/asr/createTask", Handler::Asr),
    ("POST", "/service/asr/getTask", Handler::Asr),
    ("GET", "/service/asr/result/{id}", Handler::Asr),
    ("POST", "/service/ocr", Handler::Ocr),
    ("POST", "/service/ocr/file", Handler::Ocr),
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
pub fn route(method: &Method, key: &str) -> Option<(&'static str, Handler)> {
    ROUTES.iter().find(|(m, p, _)| method.as_str() == *m && matches(p, key)).map(|(_, p, f)| (*p, *f))
}

/// The feature that answers `method` and `key`, if libreboox answers it (see [`ROUTES`]).
pub fn owns(method: &Method, key: &str) -> Option<Handler> {
    route(method, key).map(|(_, f)| f)
}

/// The routes that take no device bearer: the model and prompt lists (R§3; ksync's
/// `getModelList(page, pageSize)` and `getPromptList(page, pageSize, scene)` send no token, and a
/// refused prompt list leaves the tablet without a permission, so every question is turned down
/// as "Insufficient remaining quota"), the files upload (it checks the raw files key, R§6.2) the transcription result (an unguessable 128-bit id, R§9b), and what dictation asks for before it
/// connects (the speech service sends no token; neither answer is secret, see `live`).
pub fn open_route(pattern: &str) -> bool {
    matches!(
        pattern,
        "/service/ai/modelConfig"
            | "/ai/prompt/list"
            | FILES
            | "/service/asr/result/{id}"
            | "/service/asr/languages"
            | "/service/asr/token"
    )
}

/// Segment `n` of `key` (0 is the first after the leading `/`), percent-decoded; `None` if absent
/// or not UTF-8. For `/service/ai/conversation/{id}/record/{id}` the ids are segments 3 and 5.
pub fn segment(key: &str, n: usize) -> Option<String> {
    let raw = key.strip_prefix('/')?.split('/').nth(n)?;
    percent_encoding::percent_decode_str(raw).decode_utf8().ok().map(|s| s.into_owned())
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// Body limits (SEC-12) by feature ([`Handler::as_str`]), plus `files` (the book upload, streamed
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
    // A page as PNG, sent or read from the own store.
    ("ocr", 64 * MIB),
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
pub const MSG_RATE_LIMITED: &str = "The AI endpoint is rate-limiting; try again later.";
pub const MSG_NO_LIVE: &str = "Live transcription is not available.";
/// libreboox itself failed (its store, its settings): the same sentence on every AI route.
pub const MSG_INTERNAL: &str = "libreboox could not answer.";

/// What failed inside libreboox, for a log line: the error's kind, never its text (which may name
/// a path or a value).
pub fn error_kind(e: &crate::error::Error) -> &'static str {
    use crate::error::Error;
    use oc_kit::OcError;
    match e {
        Error::Config(_) | Error::Restart => "config",
        Error::Gateway(_) => "gateway",
        Error::Invalid { .. } => "invalid",
        Error::Kit(OcError::Internal(_)) => "store",
        Error::Kit(OcError::Config(_)) => "config",
        Error::Kit(_) => "request",
    }
}

/// Logs an internal failure of `route` by its kind only (see [`error_kind`]). For a stream, which
/// answers [`MSG_INTERNAL`] in its own line shape, with code [`OTHER`].
pub fn log_internal(route: &str, kind: &str) {
    tracing::warn!(route, kind, "AI: libreboox failed to answer");
}

/// libreboox failed (store, settings, a closed permit): `200`, code `-1`, [`MSG_INTERNAL`]; logged
/// by route and kind only. Every AI route answers an internal failure this way (NDJSON routes send
/// a final line with the same code and message instead).
pub fn internal(route: &str, kind: &str) -> Response {
    log_internal(route, kind);
    fail(OTHER, MSG_INTERNAL)
}

/// The code and message the tablet gets for an upstream failure: `100008`, and "rate-limiting"
/// for HTTP 429, "refused" when the endpoint turned the call down (key, request, redirect), else
/// "did not answer".
pub fn upstream_failure(e: &AiError) -> (i64, &'static str) {
    let msg = match e {
        AiError::Busy => MSG_RATE_LIMITED,
        AiError::Auth | AiError::Refused(_) | AiError::Redirect => MSG_REFUSED,
        _ => MSG_NO_ANSWER,
    };
    (UPSTREAM_FAILED, msg)
}

/// A job's error for an upstream failure: kind `Upstream`, the sentence of [`upstream_failure`].
pub fn upstream_job_error(e: &AiError) -> JobError {
    JobError::new(FailKind::Upstream, upstream_failure(e).1)
}

/// The tablet's error code for a failed job's kind: `100004`, `100008` or `-1`.
pub fn job_error_code(kind: FailKind) -> i64 {
    match kind {
        FailKind::NotSetUp => NOT_SET_UP,
        FailKind::Upstream => UPSTREAM_FAILED,
        FailKind::Other => OTHER,
    }
}

/// `200` with `{"code":0,"result_code":0,"message":"","data":data}`.
pub fn ok(data: Value) -> Response {
    ok_with_message(data, "")
}

/// [`ok`] with a `message`: a poll of a failed job carries the job's sentence there when its bean
/// has no field for it (the code stays `0`, so the tablet still reads the bean's status).
pub fn ok_with_message(data: Value, message: &str) -> Response {
    Json(json!({"code": 0, "result_code": 0, "message": message, "data": data})).into_response()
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

/// Every request header, for a capture entry: the writer keeps only its allowlist and removes the
/// values of the others (the device bearer, cookies, ids) wherever they appear in the entry.
fn capture_headers(h: &HeaderMap) -> Vec<(String, String)> {
    h.iter().filter_map(|(n, v)| v.to_str().ok().map(|v| (n.as_str().to_owned(), v.to_owned()))).collect()
}

fn content_type(h: &HeaderMap) -> String {
    h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned()
}

/// The body length the request declares (`Content-Length`, else an exact size hint).
fn declared_len(req: &Request) -> Option<u64> {
    let header = req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.trim().parse().ok());
    header.or_else(|| req.body().size_hint().exact())
}

async fn record_omitted(st: &AppState, route: &'static str, parts_headers: &HeaderMap, bytes: u64) {
    let e = Entry {
        route,
        dir: Dir::FromTablet,
        status: None,
        headers: capture_headers(parts_headers),
        body: capture::Body::Omitted { bytes, content_type: content_type(parts_headers) },
    };
    capture::record(st, e).await;
}

/// Why [`read_capped`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapError {
    /// More than the cap arrived; the bytes counted when it was noticed.
    TooLarge(u64),
    /// The body broke off.
    Broken,
}

impl CapError {
    /// The tablet's answer: `413` or `400` in the envelope.
    pub fn response(self) -> Response {
        match self {
            Self::TooLarge(_) => too_large(),
            Self::Broken => bad_request(),
        }
    }
}

/// Reads a whole body into memory, at most `max` bytes, counting chunk by chunk (a body with no
/// declared length is cut off as soon as it passes the cap).
pub async fn read_capped(body: Body, max: usize) -> Result<Bytes, CapError> {
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| CapError::Broken)?;
        if buf.len() + chunk.len() > max {
            return Err(CapError::TooLarge((buf.len() + chunk.len()) as u64));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

/// Set by [`capped`] when its body passed the cap.
#[derive(Debug, Clone, Default)]
pub struct CapFlag(Arc<AtomicBool>);

impl CapFlag {
    /// Whether the capped body went over its cap (then answer `413`, not `400`).
    pub fn exceeded(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// `body` passed through, chunk by chunk, but ending in an error once more than `max` bytes went
/// by. For bodies streamed to disk or into a parser (the [`FILES`] multipart with
/// `limit("files")`, audio with `limit("audio")`): give the returned body to the consumer (for
/// multipart: `Request::from_parts(parts, body)` into `axum::extract::Multipart`); when it fails,
/// [`CapFlag::exceeded`] says whether the cap was the reason.
pub fn capped(body: Body, max: usize) -> (Body, CapFlag) {
    let flag = CapFlag::default();
    let set = flag.clone();
    let state = (body.into_data_stream(), 0usize, false);
    let stream = futures_util::stream::unfold(state, move |(mut s, seen, done)| {
        let set = set.clone();
        async move {
            if done {
                return None;
            }
            match s.next().await? {
                Ok(chunk) if seen + chunk.len() > max => {
                    set.0.store(true, Ordering::SeqCst);
                    Some((Err(std::io::Error::other("the body is over its limit")), (s, seen, true)))
                }
                Ok(chunk) => {
                    let seen = seen + chunk.len();
                    Some((Ok(chunk), (s, seen, false)))
                }
                Err(_) => Some((Err(std::io::Error::other("the body broke off")), (s, seen, true))),
            }
        }
    });
    (Body::from_stream(stream), flag)
}

/// The whole body, at most `max` bytes: `413` over it (declared or counted), `400` when it breaks
/// off. Over the cap is recorded for capture as `Omitted`.
async fn read_body(st: &AppState, route: &'static str, req: Request, max: usize) -> Result<(Parts, Bytes), Response> {
    let declared = declared_len(&req);
    let (parts, body) = req.into_parts();
    if let Some(n) = declared.filter(|n| *n > max as u64) {
        record_omitted(st, route, &parts.headers, n).await;
        return Err(too_large());
    }
    match read_capped(body, max).await {
        Ok(bytes) => Ok((parts, bytes)),
        Err(e) => {
            if let CapError::TooLarge(n) = e {
                record_omitted(st, route, &parts.headers, n).await;
            }
            Err(e.response())
        }
    }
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
    let e = Entry {
        route,
        dir: Dir::FromTablet,
        status: None,
        headers: capture_headers(&parts.headers),
        body: capture::Body::of(&content_type(&parts.headers), &bytes),
    };
    capture::record(st, e).await;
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
    let e = Entry {
        route,
        dir: Dir::FromTablet,
        status: None,
        headers: capture_headers(&parts.headers),
        body: capture::Body::of(&content_type(&parts.headers), &bytes),
    };
    capture::record(st, e).await;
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
            capture: capture_queue(st),
            route,
            keepalive: st.ai.timings.keepalive,
            last: Arc::new(Mutex::new(Instant::now())),
        };
        (tx, res)
    }
}

/// While capture is on when an answer starts: a queue whose entries one task records in order
/// (until every sender is dropped).
fn capture_queue(st: &AppState) -> Option<mpsc::UnboundedSender<Entry>> {
    if !st.ai.capture.active((st.store.clock)()) {
        return None;
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Entry>();
    let st = st.clone();
    tokio::spawn(async move {
        while let Some(e) = rx.recv().await {
            capture::record(&st, e).await;
        }
    });
    Some(tx)
}

/// Writes the lines of an [`Ndjson`] answer.
#[derive(Clone)]
pub struct NdjsonTx {
    tx: mpsc::UnboundedSender<Bytes>,
    /// Lines for capture, written in order by their own task; `None` while capture is off.
    capture: Option<mpsc::UnboundedSender<Entry>>,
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
        if let Some(c) = &self.capture {
            // Queued, never awaited: the capture file's lock must not hold up the tablet's stream.
            let _ = c.send(Entry {
                route: self.route,
                dir: Dir::ToTablet,
                status: Some(200),
                headers: Vec::new(),
                body: capture::Body::Text(line.clone()),
            });
        }
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        self.tx.send(Bytes::from(line)).is_ok()
    }

    /// When the next keepalive line is due unless a line goes out before (no line for
    /// `Timings::keepalive`, 20 s; the tablet's read timeout is 60 s, R§1): wait on it with
    /// `tokio::time::sleep_until` next to the upstream stream.
    pub fn next_keepalive(&self) -> Instant {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) + self.keepalive
    }

    /// Whether the tablet has gone (the answer's body was dropped).
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Completes when the tablet has gone: a `tokio::select!` branch that stops the upstream call.
    pub async fn closed(&self) {
        self.tx.closed().await;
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
                tracing::warn!(kind = error_kind(&e), "AI: an own image could not be read");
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
        record_omitted(st, pattern, req.headers(), n).await;
        return captured(st, pattern, too_large()).await;
    }
    let res = match feature {
        Handler::Lists => lists::handle(st, key, req).await,
        Handler::Conversations => conversations::handle(st, key, req).await,
        Handler::Chat => chat::handle(st, key, req).await,
        Handler::Reading => reading::handle(st, key, req).await,
        Handler::Translate => translate::handle(st, key, req).await,
        Handler::BookParse => bookparse::handle(st, key, req).await,
        Handler::Minutes => minutes::handle(st, key, req).await,
        Handler::Asr => asr::handle(st, key, req).await,
        Handler::Ocr => ocr::handle(st, key, req).await,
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
        let e = Entry {
            route,
            dir: Dir::ToTablet,
            status,
            headers: Vec::new(),
            body: capture::Body::Omitted { bytes: len, content_type: ct },
        };
        capture::record(st, e).await;
        return res;
    }
    let (parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, CAPTURE_INLINE as usize).await else {
        return http_fail(StatusCode::INTERNAL_SERVER_ERROR, "The answer could not be built.");
    };
    let e = Entry { route, dir: Dir::ToTablet, status, headers: Vec::new(), body: capture::Body::of(&ct, &bytes) };
    capture::record(st, e).await;
    Response::from_parts(parts, Body::from(bytes))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn internal_is_one_answer() {
        let res = internal("/service/ai/reading", "store");
        assert_eq!(res.status(), StatusCode::OK);
        let b = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v, json!({"code": -1, "result_code": -1, "message": MSG_INTERNAL, "data": null}));
        let e = crate::error::Error::Kit(oc_kit::OcError::Internal("database at /secret/path".into()));
        assert_eq!(error_kind(&e), "store");
    }

    #[test]
    fn routes_match_whole_segments() {
        let m = |s: &str| Method::from_bytes(s.as_bytes()).unwrap();
        assert_eq!(owns(&m("POST"), "/service/sendMessageWithStream"), Some(Handler::Chat));
        assert_eq!(owns(&m("GET"), "/service/sendMessageWithStream"), None);
        assert_eq!(
            route(&m("DELETE"), "/service/ai/conversation/a/record/b"),
            Some(("/service/ai/conversation/{id}/record/{id}", Handler::Conversations))
        );
        assert_eq!(owns(&m("DELETE"), "/service/ai/conversation//record/b"), None);
        assert_eq!(owns(&m("GET"), "/service/ai/conversation/a/record/b"), None);
        assert_eq!(owns(&m("GET"), "/service/asr/result/"), None);
        assert_eq!(owns(&m("GET"), "/service/asr/result/x/y"), None);
        assert_eq!(owns(&m("POST"), FILES), Some(Handler::BookParse));
        assert_eq!(owns(&m("POST"), "/service/ai/meetings/push"), None);
        assert!(open_route("/service/asr/result/{id}") && open_route(FILES) && open_route("/service/ai/modelConfig"));
        assert!(open_route("/ai/prompt/list"));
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

    fn chunked(sizes: &[usize]) -> Body {
        let chunks: Vec<Result<Bytes, std::io::Error>> =
            sizes.iter().map(|n| Ok(Bytes::from(vec![b'x'; *n]))).collect();
        Body::from_stream(futures_util::stream::iter(chunks))
    }

    #[tokio::test]
    async fn read_capped_counts_chunks_without_a_declared_length() {
        assert_eq!(chunked(&[100, 100]).size_hint().exact(), None);
        assert_eq!(read_capped(chunked(&[100, 100]), 200).await.unwrap().len(), 200);
        assert_eq!(read_capped(chunked(&[100, 100, 1]), 200).await, Err(CapError::TooLarge(201)));
        let (body, flag) = capped(chunked(&[100, 100]), 200);
        assert_eq!(axum::body::to_bytes(body, usize::MAX).await.unwrap().len(), 200);
        assert!(!flag.exceeded());
        let (body, flag) = capped(chunked(&[150, 150]), 200);
        assert!(axum::body::to_bytes(body, usize::MAX).await.is_err());
        assert!(flag.exceeded());
    }

    /// `read_body` (through `read_json`) on a chunked body with no `Content-Length`: `413` past
    /// the cap, the body below it parsed.
    #[tokio::test]
    async fn read_body_caps_a_chunked_body() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libreboox.toml");
        let toml = format!(
            "public_url = \"https://libreboox.test\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
            dir.path().join("data")
        );
        std::fs::write(&path, toml).unwrap();
        let st = AppState::open(crate::config::load(&path).unwrap()).await.unwrap();
        let req = |body: Body| Request::builder().method(Method::POST).uri("/x").body(body).unwrap();
        let r = read_json::<Value>(&st, "/x", req(chunked(&[1024, 1024, 1])), 2048).await.unwrap_err();
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let small = Body::from_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"{\"a\":")),
            Ok(Bytes::from_static(b"1}")),
        ]));
        let (_, v) = read_json::<Value>(&st, "/x", req(small), 2048).await.unwrap();
        assert_eq!(v, json!({"a": 1}));
        let broken = Body::from_stream(futures_util::stream::iter([
            Ok(Bytes::from_static(b"{")),
            Err(std::io::Error::other("cut")),
        ]));
        assert_eq!(
            read_json::<Value>(&st, "/x", req(broken), 2048).await.unwrap_err().status(),
            StatusCode::BAD_REQUEST
        );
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
