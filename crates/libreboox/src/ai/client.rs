//! A client for the owner's OpenAI-compatible endpoint: chat (streamed and one-shot), audio
//! transcription and the model list.
//!
//! Outbound only to the endpoint the owner set; redirects are never followed (a `3xx` is
//! `AiError::Redirect`). The API key travels as `Authorization: Bearer` and appears in no error
//! text, `Debug` output or log line; errors and log lines name no URL. Log lines carry the
//! operation and the error kind only.

use std::collections::VecDeque;
use std::time::Duration;

use base64::Engine;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};
use reqwest::{Method, Response, header, redirect};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

/// Cap on a one-shot answer body (16 MiB); larger is `TooLarge`.
const MAX_BODY: usize = 16 * 1024 * 1024;
/// Cap on one server-sent-events line (1 MiB); longer is `TooLarge`.
const MAX_LINE: usize = 1024 * 1024;
/// The most pages of a paged models list that are read.
const MAX_MODEL_PAGES: usize = 20;
/// The `anthropic-version` sent to Anthropic's models list (its OpenAI-compatible chat needs none).
const ANTHROPIC_VERSION: &str = "2026-10-21";

/// The owner's endpoint: the base including `/v1`, and the API key if any.
#[derive(Clone)]
pub struct Upstream {
    /// Always ends in `/`; no user info, query or fragment.
    pub base: Url,
    key: Option<String>,
}

impl Upstream {
    /// User info, query and fragment are dropped; an empty key counts as none.
    pub fn new(mut base: Url, key: Option<String>) -> Self {
        let _ = base.set_username("");
        let _ = base.set_password(None);
        base.set_query(None);
        base.set_fragment(None);
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        Self { base, key: key.filter(|k| !k.is_empty()) }
    }

    fn url(&self, rel: &str) -> Result<Url, AiError> {
        self.base.join(rel).map_err(|_| AiError::Unreachable)
    }

    /// Anthropic's own API, whose models list is not OpenAI-shaped in its headers and paging.
    fn is_anthropic(&self) -> bool {
        self.base.host_str().is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
    }
}

impl std::fmt::Debug for Upstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upstream").field("base", &self.base.as_str()).finish_non_exhaustive()
    }
}

/// Every timeout of the AI features, in one place (tests shorten them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    /// Connecting to the endpoint.
    pub connect: Duration,
    /// Streaming: the longest wait for the answer's headers or between two body chunks.
    pub idle: Duration,
    /// Streaming to the tablet: a keepalive line after this long without one (used by the routes).
    pub keepalive: Duration,
    /// One-shot calls (`chat`, `transcribe`): the whole call.
    pub total: Duration,
    /// Listing an endpoint's models (`models`, the AI page's Refresh): the whole call.
    pub check: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            idle: Duration::from_secs(50),
            keepalive: Duration::from_secs(20),
            total: Duration::from_secs(600),
            check: Duration::from_secs(6),
        }
    }
}

/// Never carries the key or a URL; every kind answers the tablet with `code()`.
#[derive(Debug, thiserror::Error)]
pub enum AiError {
    #[error("The AI endpoint refused the API key.")]
    Auth,
    #[error("The AI endpoint refused the request (status {0}).")]
    Refused(u16),
    #[error("The AI endpoint is busy or over its limit.")]
    Busy,
    #[error("The AI endpoint answered with status {0}.")]
    Status(u16),
    #[error("The AI endpoint did not answer in time.")]
    Timeout,
    #[error("The AI endpoint could not be reached or broke off the answer.")]
    Unreachable,
    #[error("The AI endpoint redirected to another address; not followed.")]
    Redirect,
    #[error("The AI endpoint sent an answer that could not be read.")]
    Parse,
    #[error("The AI endpoint sent an answer that is too large.")]
    TooLarge,
}

impl AiError {
    /// The BOOX error code for an upstream failure or timeout (R§0).
    pub fn code(&self) -> i64 {
        100008
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Refused(_) => "refused",
            Self::Busy => "busy",
            Self::Status(_) => "status",
            Self::Timeout => "timeout",
            Self::Unreachable => "unreachable",
            Self::Redirect => "redirect",
            Self::Parse => "parse",
            Self::TooLarge => "too-large",
        }
    }
}

impl From<reqwest::Error> for AiError {
    fn from(e: reqwest::Error) -> Self {
        let e = e.without_url();
        if e.is_timeout() {
            Self::Timeout
        } else if e.is_redirect() {
            Self::Redirect
        } else {
            Self::Unreachable
        }
    }
}

/// Logs the operation and the error kind, nothing else.
pub(super) fn logged(op: &'static str, e: AiError) -> AiError {
    tracing::warn!(op, kind = e.kind(), status = status_of(&e), "AI endpoint call failed");
    e
}

fn status_of(e: &AiError) -> u16 {
    match e {
        AiError::Refused(c) | AiError::Status(c) => *c,
        _ => 0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// One OpenAI content part; an image is sent inline as a `data:` URL.
#[derive(Clone, PartialEq, Eq)]
pub enum Part {
    Text(String),
    Image { mime: String, bytes: Vec<u8> },
}

impl std::fmt::Debug for Part {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(t) => f.debug_tuple("Text").field(&t.len()).finish(),
            Self::Image { mime, bytes } => {
                f.debug_struct("Image").field("mime", mime).field("len", &bytes.len()).finish()
            }
        }
    }
}

impl Part {
    fn to_json(&self) -> Value {
        match self {
            Self::Text(t) => json!({"type": "text", "text": t}),
            Self::Image { mime, bytes } => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{b64}")}})
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Parts(Vec<Part>),
}

/// Lengths only: prompts never reach a log line through `Debug`.
impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(t) => f.debug_tuple("Text").field(&t.len()).finish(),
            Self::Parts(p) => f.debug_tuple("Parts").field(p).finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub content: Content,
}

impl Message {
    fn to_json(&self) -> Value {
        let content = match &self.content {
            Content::Text(t) => Value::String(t.clone()),
            Content::Parts(p) => Value::Array(p.iter().map(Part::to_json).collect()),
        };
        json!({"role": self.role.as_str(), "content": content})
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub max_tokens: Option<u32>,
}

impl ChatRequest {
    fn to_json(&self, stream: bool) -> Value {
        let mut m = Map::new();
        m.insert("model".into(), Value::String(self.model.clone()));
        m.insert("messages".into(), Value::Array(self.messages.iter().map(Message::to_json).collect()));
        m.insert("stream".into(), Value::Bool(stream));
        if let Some(n) = self.max_tokens {
            m.insert("max_tokens".into(), Value::from(n));
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ChatReply {
    pub text: String,
    /// Zero when the endpoint reports none.
    pub usage: Usage,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    pub duration_ms: Option<u64>,
    /// Empty when the endpoint answers `{text}` only.
    pub segments: Vec<Segment>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Segment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

// Answers and transcripts print their text's length only, like prompts.
impl std::fmt::Debug for ChatReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatReply").field("text_len", &self.text.len()).field("usage", &self.usage).finish()
    }
}

impl std::fmt::Debug for Transcript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transcript")
            .field("text_len", &self.text.len())
            .field("language", &self.language)
            .field("duration_ms", &self.duration_ms)
            .field("segments", &self.segments)
            .finish()
    }
}

impl std::fmt::Debug for Segment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Segment")
            .field("start_ms", &self.start_ms)
            .field("end_ms", &self.end_ms)
            .field("text_len", &self.text.len())
            .finish()
    }
}

/// One HTTP client for every call: no redirects, no proxy, rustls, connect timeout from `Timings`.
///
/// `no_proxy()` is deliberate (PRI-06): libreboox connects only to the endpoint's origin, so a
/// `HTTP(S)_PROXY`/`ALL_PROXY` in the service's environment never routes the API key through a
/// third host.
#[derive(Debug, Clone)]
pub struct AiClient {
    /// `None` only if the TLS backend failed to start; every call is then `Unreachable`.
    http: Option<reqwest::Client>,
    t: Timings,
}

impl AiClient {
    pub fn new(t: Timings) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(t.connect)
            .redirect(redirect::Policy::none())
            .no_proxy()
            .user_agent("libreboox")
            .build()
            .ok();
        if http.is_none() {
            tracing::error!("AI client could not start its HTTP stack");
        }
        Self { http, t }
    }

    /// The HTTP stack and timings, for the engram client (`super::engram`).
    pub(super) fn parts(&self) -> (Option<&reqwest::Client>, Timings) {
        (self.http.as_ref(), self.t)
    }

    fn request(&self, up: &Upstream, method: Method, rel: &str) -> Result<reqwest::RequestBuilder, AiError> {
        let http = self.http.as_ref().ok_or(AiError::Unreachable)?;
        let rb = http.request(method, up.url(rel)?);
        Ok(match &up.key {
            Some(k) => rb.bearer_auth(k),
            None => rb,
        })
    }

    /// Streams the answer's text: each item is a `choices[0].delta.content` delta (empty deltas
    /// and reasoning deltas are skipped). An endpoint that ignores `stream: true` and answers one
    /// JSON body yields its whole content once. The wait for the answer and every gap between
    /// chunks is bounded by `Timings::idle`; after an error item the stream ends.
    pub async fn chat_stream(
        &self,
        up: &Upstream,
        req: &ChatRequest,
    ) -> Result<impl Stream<Item = Result<String, AiError>> + Send + 'static, AiError> {
        let op = "chat_stream";
        let rb = self.request(up, Method::POST, "chat/completions").map_err(|e| logged(op, e))?;
        let resp = match tokio::time::timeout(self.t.idle, rb.json(&req.to_json(true)).send()).await {
            Err(_) => Err(AiError::Timeout),
            Ok(r) => r.map_err(AiError::from),
        }
        .and_then(checked)
        .map_err(|e| logged(op, e))?;
        let state = StreamState {
            sse: is_event_stream(&resp),
            body: resp.bytes_stream().boxed(),
            lines: SseLines::default(),
            json: Vec::new(),
            queue: VecDeque::new(),
            done: false,
        };
        let idle = self.t.idle;
        Ok(futures_util::stream::unfold(state, move |mut st| async move {
            loop {
                if let Some(item) = st.queue.pop_front() {
                    return Some((item.map_err(|e| logged(op, e)), st));
                }
                if st.done {
                    return None;
                }
                match tokio::time::timeout(idle, st.body.next()).await {
                    Err(_) => st.fail(AiError::Timeout),
                    Ok(Some(Err(e))) => st.fail(e.into()),
                    Ok(Some(Ok(bytes))) => st.feed(&bytes),
                    Ok(None) => st.finish(),
                }
            }
        }))
    }

    /// One answer, whole (`stream: false`), within `Timings::total`. An endpoint that streams
    /// anyway is read to the end and its deltas joined (usage then zero).
    pub async fn chat(&self, up: &Upstream, req: &ChatRequest) -> Result<ChatReply, AiError> {
        let call = async {
            let resp = self
                .request(up, Method::POST, "chat/completions")?
                .json(&req.to_json(false))
                .timeout(self.t.total)
                .send()
                .await?;
            let resp = checked(resp)?;
            let sse = is_event_stream(&resp);
            let body = read_capped(resp).await?;
            if sse {
                let mut lines = SseLines::default();
                let mut out = Vec::new();
                lines.push(&body, &mut out)?;
                lines.finish(&mut out)?;
                let text = out.into_iter().filter_map(|e| if let Event::Delta(s) = e { Some(s) } else { None });
                return Ok(ChatReply { text: text.collect(), usage: Usage::default() });
            }
            let v: Value = serde_json::from_slice(&body).map_err(|_| AiError::Parse)?;
            let usage = match v.get("usage") {
                Some(u) if !u.is_null() => Usage::deserialize(u).map_err(|_| AiError::Parse)?,
                _ => Usage::default(),
            };
            Ok(ChatReply { text: completion_text(&v)?, usage })
        };
        call.await.map_err(|e| logged("chat", e))
    }

    /// `audio/transcriptions` with `response_format=verbose_json` and segment timestamps, within
    /// `Timings::total`. An endpoint that answers `{text}` only gives a transcript without
    /// language, duration or segments. Seconds become milliseconds.
    pub async fn transcribe(
        &self,
        up: &Upstream,
        model: &str,
        audio: Vec<u8>,
        filename: &str,
        language: Option<&str>,
    ) -> Result<Transcript, AiError> {
        let call = async {
            let file = reqwest::multipart::Part::bytes(audio)
                .file_name(filename.to_owned())
                .mime_str(audio_mime(filename))
                .map_err(|_| AiError::Parse)?;
            let mut form = reqwest::multipart::Form::new()
                .text("model", model.to_owned())
                .text("response_format", "verbose_json")
                .text("timestamp_granularities[]", "segment");
            if let Some(l) = language {
                form = form.text("language", l.to_owned());
            }
            let form = form.part("file", file);
            let resp = self
                .request(up, Method::POST, "audio/transcriptions")?
                .multipart(form)
                .timeout(self.t.total)
                .send()
                .await?;
            let body = read_capped(checked(resp)?).await?;
            let v: Value = serde_json::from_slice(&body).map_err(|_| AiError::Parse)?;
            parse_transcript(&v)
        };
        call.await.map_err(|e| logged("transcribe", e))
    }

    /// The endpoint's model ids, each page within `Timings::check`; `None` when it answers `404`
    /// (it lists none). A page with `has_more: true` and a `last_id` (Anthropic's models list) is
    /// followed by the next one (`after_id`), at most `MAX_MODEL_PAGES` pages.
    pub async fn models(&self, up: &Upstream) -> Result<Option<Vec<String>>, AiError> {
        let call = async {
            let mut ids: Vec<String> = Vec::new();
            let mut after: Option<String> = None;
            for _ in 0..MAX_MODEL_PAGES {
                let mut rb = self.models_request(up)?;
                if let Some(a) = &after {
                    rb = rb.query(&[("after_id", a.as_str())]);
                }
                let resp = rb.timeout(self.t.check).send().await?;
                if resp.status().as_u16() == 404 {
                    return Ok(if after.is_none() { None } else { Some(ids) });
                }
                let body = read_capped(checked(resp)?).await?;
                let v: Value = serde_json::from_slice(&body).map_err(|_| AiError::Parse)?;
                let data = v.get("data").and_then(Value::as_array).ok_or(AiError::Parse)?;
                for id in data.iter().filter_map(|m| m.get("id").and_then(Value::as_str)) {
                    if !ids.iter().any(|i| i == id) {
                        ids.push(id.to_owned());
                    }
                }
                let next = v.get("last_id").and_then(Value::as_str).filter(|l| !l.is_empty());
                match next {
                    Some(l) if v.get("has_more") == Some(&Value::Bool(true)) && after.as_deref() != Some(l) => {
                        after = Some(l.to_owned());
                    }
                    _ => break,
                }
            }
            Ok(Some(ids))
        };
        call.await.map_err(|e| logged("models", e))
    }

    /// `GET models`; for Anthropic's API (`api.anthropic.com`) with the `anthropic-version`
    /// header it requires and the largest page (`limit=1000`).
    fn models_request(&self, up: &Upstream) -> Result<reqwest::RequestBuilder, AiError> {
        let rb = self.request(up, Method::GET, "models")?;
        Ok(if up.is_anthropic() {
            rb.header("anthropic-version", ANTHROPIC_VERSION).query(&[("limit", "1000")])
        } else {
            rb
        })
    }
}

/// `2xx` passes; every other status is an error.
pub(super) fn checked(resp: Response) -> Result<Response, AiError> {
    match resp.status().as_u16() {
        200..=299 => Ok(resp),
        300..=399 => Err(AiError::Redirect),
        401 => Err(AiError::Auth),
        429 => Err(AiError::Busy),
        c @ 400..=499 => Err(AiError::Refused(c)),
        c => Err(AiError::Status(c)),
    }
}

fn is_event_stream(resp: &Response) -> bool {
    resp.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("text/event-stream"))
}

pub(super) async fn read_capped(mut resp: Response) -> Result<Vec<u8>, AiError> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if out.len() + chunk.len() > MAX_BODY {
            return Err(AiError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// `choices[0].message.content` of a chat completion; a `null` content is empty.
fn completion_text(v: &Value) -> Result<String, AiError> {
    let choice = v.pointer("/choices/0").ok_or(AiError::Parse)?;
    Ok(choice.pointer("/message/content").and_then(Value::as_str).unwrap_or_default().to_owned())
}

fn audio_mime(filename: &str) -> &'static str {
    let ext = filename.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "mp3" | "mpga" | "mpeg" => "audio/mpeg",
        "m4a" | "mp4" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "amr" => "audio/amr",
        _ => "application/octet-stream",
    }
}

/// Seconds to milliseconds; negative or not finite is `None`.
fn ms(secs: Option<f64>) -> Option<u64> {
    let s = secs?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (s.is_finite() && s >= 0.0).then(|| (s * 1000.0).round() as u64)
}

fn parse_transcript(v: &Value) -> Result<Transcript, AiError> {
    let text = v.get("text").and_then(Value::as_str).ok_or(AiError::Parse)?.to_owned();
    let segments = v
        .get("segments")
        .and_then(Value::as_array)
        .map(|segs| {
            segs.iter()
                .map(|s| Segment {
                    start_ms: ms(s.get("start").and_then(Value::as_f64)).unwrap_or(0),
                    end_ms: ms(s.get("end").and_then(Value::as_f64)).unwrap_or(0),
                    text: s.get("text").and_then(Value::as_str).unwrap_or_default().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Transcript {
        text,
        language: v.get("language").and_then(Value::as_str).filter(|l| !l.is_empty()).map(str::to_owned),
        duration_ms: ms(v.get("duration").and_then(Value::as_f64)),
        segments,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Delta(String),
    Done,
}

/// Server-sent events, line by line: bytes are buffered until a whole line (`\n`, optional
/// `\r`), then decoded as UTF-8, so a chunk may end anywhere, even inside a character. `data:`
/// lines carry chat-completion chunks; `data: [DONE]` ends; comments (`:`) and other fields are
/// ignored.
#[derive(Default)]
struct SseLines {
    buf: Vec<u8>,
}

impl SseLines {
    /// Stops at `Done`; bytes after it are ignored.
    fn push(&mut self, bytes: &[u8], out: &mut Vec<Event>) -> Result<(), AiError> {
        self.buf.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(i) = self.buf[start..].iter().position(|b| *b == b'\n') {
            let end = start + i;
            let done = line(&self.buf[start..end], out)?;
            start = end + 1;
            if done {
                self.buf.clear();
                return Ok(());
            }
        }
        self.buf.drain(..start);
        if self.buf.len() > MAX_LINE {
            return Err(AiError::TooLarge);
        }
        Ok(())
    }

    /// End of body: a last line without `\n` still counts.
    fn finish(&mut self, out: &mut Vec<Event>) -> Result<(), AiError> {
        let rest = std::mem::take(&mut self.buf);
        if !rest.is_empty() {
            line(&rest, out)?;
        }
        Ok(())
    }
}

/// One line; `true` at `[DONE]`. Only `data:` lines are decoded: any other line (a comment, `id:`,
/// `event:`) is skipped even when it is not valid UTF-8.
fn line(raw: &[u8], out: &mut Vec<Event>) -> Result<bool, AiError> {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let Some(data) = raw.strip_prefix(b"data:") else { return Ok(false) };
    let data = std::str::from_utf8(data).map_err(|_| AiError::Parse)?.trim();
    if data == "[DONE]" {
        out.push(Event::Done);
        return Ok(true);
    }
    if data.is_empty() {
        return Ok(false);
    }
    let v: Value = serde_json::from_str(data).map_err(|_| AiError::Parse)?;
    // An error event in place of a chunk.
    if v.get("error").is_some_and(|e| !e.is_null()) {
        return Err(AiError::Parse);
    }
    if let Some(s) = v.pointer("/choices/0/delta/content").and_then(Value::as_str)
        && !s.is_empty()
    {
        out.push(Event::Delta(s.to_owned()));
    }
    Ok(false)
}

struct StreamState {
    sse: bool,
    body: BoxStream<'static, reqwest::Result<hyper::body::Bytes>>,
    lines: SseLines,
    /// A non-SSE answer, collected whole.
    json: Vec<u8>,
    queue: VecDeque<Result<String, AiError>>,
    done: bool,
}

impl StreamState {
    fn fail(&mut self, e: AiError) {
        self.queue.push_back(Err(e));
        self.done = true;
    }

    fn take(&mut self, events: Vec<Event>) {
        for e in events {
            match e {
                Event::Delta(s) => self.queue.push_back(Ok(s)),
                Event::Done => self.done = true,
            }
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if !self.sse {
            if self.json.len() + bytes.len() > MAX_BODY {
                return self.fail(AiError::TooLarge);
            }
            return self.json.extend_from_slice(bytes);
        }
        let mut out = Vec::new();
        let r = self.lines.push(bytes, &mut out);
        self.take(out);
        if let Err(e) = r {
            self.fail(e);
        }
    }

    fn finish(&mut self) {
        self.done = true;
        if self.sse {
            let mut out = Vec::new();
            let r = self.lines.finish(&mut out);
            self.take(out);
            if let Err(e) = r {
                self.fail(e);
            }
            return;
        }
        let text =
            serde_json::from_slice::<Value>(&self.json).map_err(|_| AiError::Parse).and_then(|v| completion_text(&v));
        match text {
            Ok(t) if t.is_empty() => {}
            Ok(t) => self.queue.push_back(Ok(t)),
            Err(e) => self.fail(e),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn parse(chunks: &[&[u8]]) -> Result<Vec<Event>, AiError> {
        let mut lines = SseLines::default();
        let mut out = Vec::new();
        for c in chunks {
            lines.push(c, &mut out)?;
        }
        lines.finish(&mut out)?;
        Ok(out)
    }

    #[test]
    fn sse_line_too_long_is_too_large() {
        let big = vec![b'a'; MAX_LINE + 1];
        assert!(matches!(parse(&[&big]), Err(AiError::TooLarge)));
    }

    #[test]
    fn sse_stops_at_done() {
        let out = parse(&[b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\ndata: [DONE]\ndata: junk\n"]);
        assert_eq!(out.unwrap(), [Event::Delta("a".into()), Event::Done]);
    }

    #[test]
    fn sse_byte_by_byte_keeps_multibyte_chars() {
        let input = "event: x\n: c\ndata: {\"choices\":[{\"delta\":{\"content\":\"grün €\"}}]}\r\ndata: [DONE]\n";
        let mut lines = SseLines::default();
        let mut out = Vec::new();
        for b in input.as_bytes() {
            lines.push(std::slice::from_ref(b), &mut out).unwrap();
        }
        lines.finish(&mut out).unwrap();
        assert_eq!(out, [Event::Delta("grün €".into()), Event::Done]);
    }

    #[test]
    fn sse_undecodable_non_data_line_is_skipped() {
        let out = parse(&[b": \xff\xfe\nid: \xc3\ndata: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n"]);
        assert_eq!(out.unwrap(), [Event::Delta("a".into())]);
        assert!(matches!(parse(&[b"data: \xff\n"]), Err(AiError::Parse)));
    }

    #[test]
    fn debug_shows_lengths_not_text() {
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![
                Message { role: Role::User, content: Content::Text("secret prompt".into()) },
                Message { role: Role::User, content: Content::Parts(vec![Part::Text("secret part".into())]) },
            ],
            max_tokens: None,
        };
        let reply = ChatReply { text: "secret answer".into(), usage: Usage::default() };
        let t = Transcript {
            text: "secret words".into(),
            language: None,
            duration_ms: None,
            segments: vec![Segment { start_ms: 0, end_ms: 1, text: "secret seg".into() }],
        };
        let d = format!("{req:?} {reply:?} {t:?}");
        assert!(!d.contains("secret"), "{d}");
    }

    #[test]
    fn sse_error_event_is_parse() {
        assert!(matches!(parse(&[b"data: {\"error\":{\"message\":\"x\"}}\n"]), Err(AiError::Parse)));
    }

    #[test]
    fn upstream_debug_hides_key_and_userinfo() {
        let up = Upstream::new("https://u:p@ai.example/v1?x=1".parse().unwrap(), Some("sk-secret".into()));
        let d = format!("{up:?}");
        assert!(!d.contains("sk-secret") && !d.contains("u:p") && !d.contains("x=1"), "{d}");
        assert_eq!(up.base.as_str(), "https://ai.example/v1/");
        assert_eq!(up.url("models").unwrap().as_str(), "https://ai.example/v1/models");
    }

    #[test]
    fn anthropic_models_request_carries_version_and_limit() {
        let client = AiClient::new(Timings::default());
        let up = Upstream::new("https://api.anthropic.com/v1".parse().unwrap(), Some("k".into()));
        let r = client.models_request(&up).unwrap().build().unwrap();
        assert_eq!(r.headers().get("anthropic-version").unwrap(), ANTHROPIC_VERSION);
        assert_eq!(r.headers().get("authorization").unwrap(), "Bearer k");
        assert_eq!(r.url().as_str(), "https://api.anthropic.com/v1/models?limit=1000");
        let other = Upstream::new("https://ai.example/v1".parse().unwrap(), Some("k".into()));
        let r = client.models_request(&other).unwrap().build().unwrap();
        assert!(r.headers().get("anthropic-version").is_none());
        assert_eq!(r.url().as_str(), "https://ai.example/v1/models");
    }
}
