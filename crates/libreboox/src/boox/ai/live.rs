//! Live dictation: the WebSocket the sync app's speech service streams the microphone to, for the
//! BOOX keyboard's microphone key.
//!
//! The tablet has several speech engines and picks the one the `asr` cloud-config document names
//! (`ai::cloud_config`). libreboox names `aliyunNLP`, whose address (`wssUrl`) comes from that
//! document and whose protocol is public (Alibaba Cloud "Intelligent Speech Interaction"): JSON
//! commands and events as text frames, the audio as binary frames. Nothing goes to Alibaba. The
//! audio is split at the pauses (`ai::speech`) and each piece goes to the owner's
//! `audio/transcriptions`; while someone speaks, the piece so far is transcribed now and then for
//! the interim text.
//!
//! - `StartRecognition` (one sentence): `RecognitionStarted`, `RecognitionResultChanged`…,
//!   `RecognitionCompleted` with the whole text, at `StopRecognition` or, with
//!   `enable_voice_detection`, at the first pause.
//! - `StartTranscription` (open end): `TranscriptionStarted`, then per sentence `SentenceBegin`,
//!   `TranscriptionResultChanged`…, `SentenceEnd`; `TranscriptionCompleted` after
//!   `StopTranscription`.
//! - A failure is `TaskFailed`, and the connection closes.
//!
//! **Access.** The sync app asks for `service/asr/languages` and `service/asr/token` without a
//! bearer (proven from the vendor code), so the token it gets is a constant and guards nothing. The
//! key is in the address instead: [`PATH`]`/<speech key>`, which only a tablet that replicates the
//! document knows; a revoke replaces it, and running dictation ends at its next sentence.
//!
//! Proven from the vendor code: the engine choice, the address, the result beans, 16 kHz. From the
//! protocol's documentation: the messages. The engine itself is a native library that is not in the
//! APK, so what it sends beyond that is unconfirmed until a tablet has been tried.
//!
//! Nothing here logs audio, text, or the address.

use std::collections::VecDeque;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::{MSG_NO_ANSWER, MSG_NOT_SET_UP, asr, error_kind, internal, ok, today, upstream_failure};
use crate::ai::client::Upstream;
use crate::ai::cloud_config;
use crate::ai::jobs::new_id;
use crate::ai::speech::{Segmenter, Utterance};
use crate::app::AppState;
use crate::boox::envelope;

/// The WebSocket's path, before `/<speech key>`. Below `/replicate`, which every reverse proxy in
/// front of libreboox already passes WebSockets for.
pub const PATH: &str = "/replicate/speech";
/// At most this many connections at once.
const SESSIONS_MAX: usize = 4;
/// The largest message taken (the tablet sends a fraction of a second of audio at a time).
const MESSAGE_MAX: usize = 1024 * 1024;
/// A connection on which nothing arrives for this long is closed.
const IDLE: Duration = Duration::from_secs(30);
/// One piece's transcription, the wait for a permit included. Long, because a server that loads its
/// model on demand took 30 seconds for the first answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(90);
/// Audio waiting for its transcription before no more is read (and pings go unanswered).
const WAITING_MAX_MS: usize = 300_000;
/// Interim text: the first after this much speech, then after this much more, or a third of the
/// piece if that is longer (each request sends the whole piece again).
const INTERIM_MS: usize = 1200;
/// The pause that ends a sentence when the tablet names none, and the bounds for what it names.
const PAUSE_MS: u64 = 800;
const PAUSE_BOUNDS: (u64, u64) = (300, 6000);

const OK: u32 = 20_000_000;
const FAILED_IDLE: u32 = 40_000_004;
const FAILED_REQUEST: u32 = 40_000_002;
const FAILED_SERVER: u32 = 50_000_000;
const MSG_BAD_START: &str = "The dictation request is not valid.";
const MSG_BAD_FORMAT: &str = "libreboox takes dictation as 16-bit PCM at 8 or 16 kHz only.";
const MSG_IDLE: &str = "No audio arrived.";
const MSG_REVOKED: &str = "This tablet is no longer connected to libreboox.";

static SESSIONS: Semaphore = Semaphore::const_new(SESSIONS_MAX);

/// `GET service/asr/token`: the tablet wants one before it connects. See the module's **Access**.
pub(super) async fn token(st: &AppState, path: &str) -> Response {
    match asr::set_up(st, "/service/asr/token").await {
        Ok(Some(_)) => {}
        Ok(None) => return today(st, &Method::GET, path).await,
        Err(res) => return res,
    }
    let day = 86_400;
    let expires = st.store.now() + day;
    // Both spellings: the bean's setters and its fields differ in case.
    ok(json!({
        "Id": "libreboox", "id": "libreboox",
        "Duration": day, "duration": day,
        "ExpireTime": expires, "expireTime": expires,
    }))
}

/// The WebSocket itself: `403` for a wrong key, `404` while transcription is off.
pub async fn handle(st: &AppState, req: Request) -> Response {
    let route = "/replicate/speech";
    let key = req.uri().path().strip_prefix(PATH).and_then(|r| r.strip_prefix('/')).unwrap_or_default().to_owned();
    match cloud_config::speech_key_matches(st, &key).await {
        Ok(true) => {}
        Ok(false) => return envelope::fail(StatusCode::FORBIDDEN),
        Err(e) => return internal(route, error_kind(&e)),
    }
    match asr::set_up(st, route).await {
        Ok(Some(_)) => {}
        Ok(None) => return envelope::fail(StatusCode::NOT_FOUND),
        Err(res) => return res,
    }
    let Ok(permit) = SESSIONS.try_acquire() else {
        return envelope::fail(StatusCode::SERVICE_UNAVAILABLE);
    };
    let (mut parts, _) = req.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, st).await {
        Ok(u) => u.max_message_size(MESSAGE_MAX).max_frame_size(MESSAGE_MAX),
        Err(e) => return e.into_response(),
    };
    let st = st.clone();
    upgrade.on_upgrade(move |socket| async move {
        serve(&st, socket, &key).await;
        drop(permit);
    })
}

/// One task after another on the same connection, as the protocol allows.
async fn serve(st: &AppState, mut socket: WebSocket, key: &str) {
    while let Some(text) = next_text(&mut socket).await {
        let Ok(cmd) = serde_json::from_str::<Command>(&text) else {
            break;
        };
        let kind = match cmd.header.name.as_str() {
            "StartRecognition" => Kind::Sentence,
            "StartTranscription" => Kind::Stream,
            // A stop for a task that has completed by itself.
            _ => continue,
        };
        let task = Task { id: cmd.header.task_id.chars().take(64).collect(), kind };
        let end = match Session::start(st, key, &cmd, task.kind).await {
            Ok(mut s) => s.run(&mut socket, &task).await,
            Err(f) => Err(End::Failed(f)),
        };
        match end {
            Ok(()) => {}
            Err(End::Gone) => return,
            Err(End::Failed(Failed(status, message))) => {
                tracing::info!(status, "Dictation failed: {message}");
                let _ = task.send(&mut socket, "TaskFailed", status, message, json!({})).await;
                break;
            }
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

/// The next text message; audio between two tasks is dropped. `None` ends the connection.
async fn next_text(socket: &mut WebSocket) -> Option<String> {
    let next = async {
        loop {
            match socket.recv().await? {
                Ok(Message::Text(t)) => return Some(t.as_str().to_owned()),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    };
    tokio::time::timeout(IDLE, next).await.ok().flatten()
}

#[derive(Deserialize)]
struct Command {
    header: Header,
    #[serde(default)]
    payload: Payload,
}

#[derive(Deserialize)]
struct Header {
    name: String,
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    appkey: String,
}

/// The start parameters libreboox follows; the rest (punctuation, numbers) is the model's business.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Payload {
    format: Option<String>,
    sample_rate: Option<u32>,
    enable_intermediate_result: bool,
    /// One sentence only: end the task at the first pause.
    enable_voice_detection: bool,
    /// How long to wait for the first word, with `enable_voice_detection`.
    max_start_silence: Option<u64>,
    max_end_silence: Option<u64>,
    /// `max_end_silence` as `StartTranscription` names it.
    max_sentence_silence: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sentence,
    Stream,
}

struct Failed(u32, &'static str);

enum End {
    /// The tablet closed the connection or it broke.
    Gone,
    Failed(Failed),
}

/// What every event of one task repeats.
struct Task {
    id: String,
    kind: Kind,
}

impl Task {
    async fn event(&self, socket: &mut WebSocket, name: &str, payload: Value) -> Result<(), End> {
        self.send(socket, name, OK, "Gateway:SUCCESS:Success.", payload).await
    }

    async fn send(&self, s: &mut WebSocket, name: &str, status: u32, text: &str, payload: Value) -> Result<(), End> {
        let namespace = match self.kind {
            Kind::Sentence => "SpeechRecognizer",
            Kind::Stream => "SpeechTranscriber",
        };
        let msg = json!({
            "header": {
                "namespace": namespace, "name": name, "status": status, "status_text": text,
                "message_id": new_id(), "task_id": self.id,
            },
            "payload": payload,
        });
        s.send(Message::Text(msg.to_string().into())).await.map_err(|_| End::Gone)
    }
}

/// A transcription under way.
struct Work {
    /// `None`: interim text of the piece still being spoken.
    done: Option<Span>,
    answer: BoxFuture<'static, Result<String, Failed>>,
}

#[derive(Clone, Copy)]
struct Span {
    start_ms: u64,
    end_ms: u64,
}

struct Session<'a> {
    st: &'a AppState,
    key: &'a str,
    up: Upstream,
    model: String,
    language: Option<&'static str>,
    rate: u32,
    interim: bool,
    /// `Some`: the task ends at the first pause, or after this long without a word.
    first_word_within: Option<u64>,
    audio: Segmenter,
    /// The first byte of a sample whose second has not arrived.
    odd: Option<u8>,
    waiting: VecDeque<Utterance>,
    work: Option<Work>,
    /// How many samples of the open piece the last interim request had.
    interim_at: usize,
    /// No more audio is taken; the task completes once nothing waits.
    ending: bool,
    /// The sentence being shown (its `index`, from 1) and whether it was announced.
    index: u32,
    begun: bool,
    shown: String,
    /// One sentence: the text of the pieces so far.
    text: String,
}

impl<'a> Session<'a> {
    async fn start(st: &'a AppState, key: &'a str, cmd: &Command, kind: Kind) -> Result<Session<'a>, Failed> {
        let p = &cmd.payload;
        let rate = p.sample_rate.unwrap_or(16_000);
        let format = p.format.as_deref().unwrap_or("pcm");
        if !format.eq_ignore_ascii_case("pcm") || !matches!(rate, 8_000 | 16_000) {
            return Err(Failed(FAILED_REQUEST, MSG_BAD_FORMAT));
        }
        if cmd.header.task_id.is_empty() {
            return Err(Failed(FAILED_REQUEST, MSG_BAD_START));
        }
        let (up, model) = match asr::set_up(st, PATH).await {
            Ok(Some(u)) => u,
            Ok(None) => return Err(Failed(FAILED_SERVER, MSG_NOT_SET_UP)),
            Err(_) => return Err(Failed(FAILED_SERVER, super::MSG_INTERNAL)),
        };
        let pause = p.max_end_silence.or(p.max_sentence_silence).unwrap_or(PAUSE_MS);
        let one_pause = kind == Kind::Sentence && p.enable_voice_detection;
        Ok(Session {
            st,
            key,
            up,
            model,
            language: asr::app_key_language(&cmd.header.appkey),
            rate,
            interim: p.enable_intermediate_result,
            first_word_within: one_pause.then(|| p.max_start_silence.filter(|ms| *ms > 0).unwrap_or(10_000)),
            audio: Segmenter::new(rate, pause.clamp(PAUSE_BOUNDS.0, PAUSE_BOUNDS.1)),
            odd: None,
            waiting: VecDeque::new(),
            work: None,
            interim_at: 0,
            ending: false,
            index: 1,
            begun: false,
            shown: String::new(),
            text: String::new(),
        })
    }

    async fn run(&mut self, socket: &mut WebSocket, task: &Task) -> Result<(), End> {
        let started = if task.kind == Kind::Sentence { "RecognitionStarted" } else { "TranscriptionStarted" };
        task.event(socket, started, json!({})).await?;
        loop {
            self.next_work();
            if self.ending && self.work.is_none() {
                let (name, payload) = match task.kind {
                    Kind::Sentence => {
                        let ms = self.audio.heard_ms();
                        ("RecognitionCompleted", json!({"result": self.text, "duration": ms}))
                    }
                    Kind::Stream => ("TranscriptionCompleted", json!({})),
                };
                return task.event(socket, name, payload).await;
            }
            let waiting: usize = self.waiting.iter().map(|u| u.samples.len()).sum();
            // Also while ending: reading is what answers pings and notices that the tablet has gone.
            let reading = waiting < WAITING_MAX_MS * self.rate as usize / 1000;
            let ending = self.ending;
            let message = async {
                if ending { Ok(socket.recv().await) } else { tokio::time::timeout(IDLE, socket.recv()).await }
            };
            tokio::select! {
                (span, answer) = finished(&mut self.work) => {
                    self.work = None;
                    match (span, answer) {
                        (Some(span), answer) => self.sentence(socket, task, span, answer.map_err(End::Failed)?).await?,
                        (None, Ok(text)) => self.interim(socket, task, text).await?,
                        // The sentence's own request will tell.
                        (None, Err(_)) => {}
                    }
                }
                msg = message, if reading => match msg {
                    Err(_) => return Err(End::Failed(Failed(FAILED_IDLE, MSG_IDLE))),
                    Ok(None | Some(Err(_) | Ok(Message::Close(_)))) => return Err(End::Gone),
                    Ok(Some(Ok(_))) if ending => {}
                    Ok(Some(Ok(Message::Binary(b)))) => self.hear(&b),
                    Ok(Some(Ok(Message::Text(t)))) => self.command(&t),
                    Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
                },
            }
        }
    }

    /// Takes audio: 16-bit little-endian samples, split anywhere.
    fn hear(&mut self, bytes: &[u8]) {
        let mut samples = Vec::with_capacity(bytes.len() / 2 + 1);
        for b in bytes {
            match self.odd.take() {
                Some(low) => samples.push(i16::from_le_bytes([low, *b])),
                None => self.odd = Some(*b),
            }
        }
        for u in self.audio.push(&samples) {
            self.piece(u);
            if self.ending {
                return;
            }
        }
        if let Some(ms) = self.first_word_within
            && self.audio.open().is_none()
            && self.audio.heard_ms() >= ms
        {
            self.ending = true;
        }
    }

    fn piece(&mut self, u: Utterance) {
        self.interim_at = 0;
        self.ending |= self.first_word_within.is_some() && !u.cut;
        self.waiting.push_back(u);
    }

    fn command(&mut self, text: &str) {
        let name = serde_json::from_str::<Command>(text).map(|c| c.header.name).unwrap_or_default();
        if matches!(name.as_str(), "StopRecognition" | "StopTranscription") {
            if let Some(u) = self.audio.finish() {
                self.piece(u);
            }
            self.ending = true;
        }
    }

    /// Starts the next transcription: a finished piece first (interim text under way is then
    /// dropped), else interim text when enough new speech has come.
    fn next_work(&mut self) {
        if self.work.as_ref().is_some_and(|w| w.done.is_some()) {
            return;
        }
        if let Some(u) = self.waiting.pop_front() {
            let done = Some(Span { start_ms: u.start_ms, end_ms: u.end_ms });
            self.work = Some(Work { done, answer: self.transcribe(&u.samples, true) });
            return;
        }
        if self.ending {
            self.work = None;
            return;
        }
        if self.work.is_some() || !self.interim {
            return;
        }
        let Some((samples, _)) = self.audio.open() else {
            return;
        };
        let step = (INTERIM_MS * self.rate as usize / 1000).max(samples.len() / 3);
        if samples.len() >= self.interim_at + step {
            let answer = self.transcribe(samples, false);
            self.interim_at = samples.len();
            self.work = Some(Work { done: None, answer });
        }
    }

    /// One request to the owner's endpoint. Interim text (`wait` false) never queues for a permit.
    fn transcribe(&self, samples: &[i16], wait: bool) -> BoxFuture<'static, Result<String, Failed>> {
        let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let audio = asr::wav(pcm, self.rate);
        let (st, up, model, language) = (self.st.clone(), self.up.clone(), self.model.clone(), self.language);
        Box::pin(async move {
            let none = || Failed(FAILED_SERVER, MSG_NO_ANSWER);
            let call = async {
                let _permit = if wait {
                    st.ai.upstream.acquire().await.map_err(|_| none())?
                } else {
                    st.ai.upstream.try_acquire().map_err(|_| none())?
                };
                let t = st.ai.client.transcribe(&up, &model, audio, "dictation.wav", language).await;
                t.map(|t| one_line(&t.text)).map_err(|e| Failed(FAILED_SERVER, upstream_failure(&e).1))
            };
            tokio::time::timeout(ANSWER_WITHIN, call).await.unwrap_or_else(|_| Err(none()))
        })
    }

    async fn interim(&mut self, socket: &mut WebSocket, task: &Task, text: String) -> Result<(), End> {
        if text.is_empty() || text == self.shown {
            return Ok(());
        }
        let start = self.audio.open().map_or(0, |(_, start)| start);
        let payload = match task.kind {
            Kind::Sentence => json!({"result": format!("{}{text}", self.text)}),
            Kind::Stream => {
                self.begin(socket, task, start).await?;
                json!({"index": self.index, "time": self.audio.heard_ms(), "result": text})
            }
        };
        self.shown = text;
        let name = if task.kind == Kind::Sentence { "RecognitionResultChanged" } else { "TranscriptionResultChanged" };
        task.event(socket, name, payload).await
    }

    /// A finished piece's text. Pieces without words (a cough) leave no sentence, unless interim
    /// text for them is on the screen already.
    async fn sentence(&mut self, s: &mut WebSocket, task: &Task, span: Span, text: String) -> Result<(), End> {
        match cloud_config::speech_key_matches(self.st, self.key).await {
            Ok(true) => {}
            Ok(false) => return Err(End::Failed(Failed(FAILED_REQUEST, MSG_REVOKED))),
            Err(_) => return Err(End::Failed(Failed(FAILED_SERVER, super::MSG_INTERNAL))),
        }
        self.shown.clear();
        let text = spaced(text);
        if task.kind == Kind::Sentence {
            self.text.push_str(&text);
            return Ok(());
        }
        if text.is_empty() && !self.begun {
            return Ok(());
        }
        self.begin(s, task, span.start_ms).await?;
        let payload = json!({
            "index": self.index, "begin_time": span.start_ms, "time": span.end_ms, "result": text, "confidence": 1.0,
        });
        self.index += 1;
        self.begun = false;
        task.event(s, "SentenceEnd", payload).await
    }

    async fn begin(&mut self, socket: &mut WebSocket, task: &Task, start_ms: u64) -> Result<(), End> {
        if self.begun {
            return Ok(());
        }
        self.begun = true;
        task.event(socket, "SentenceBegin", json!({"index": self.index, "time": start_ms})).await
    }
}

/// Waits for `work`'s answer, forever without work.
async fn finished(work: &mut Option<Work>) -> (Option<Span>, Result<String, Failed>) {
    match work {
        Some(w) => (w.done, (&mut w.answer).await),
        None => std::future::pending().await,
    }
}

/// `text` on one line: some servers put a line break after each segment. whisper.cpp breaks inside
/// words too and starts each new word with a space, so there the break itself stands for nothing.
fn one_line(text: &str) -> String {
    let marked = text.lines().any(|l| l.starts_with(' '));
    let text = if marked { text.replace(['\r', '\n'], "") } else { text.to_owned() };
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` with a space after it, so that the next sentence does not stick to it: the sync app adds
/// one for its other engines, not for this one. None after Chinese or Japanese.
fn spaced(mut text: String) -> String {
    let wide = |c: char| matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ff00}'..='\u{ff60}');
    if text.chars().next_back().is_some_and(|c| !wide(c)) {
        text.push(' ');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_are_spaced_except_in_chinese_and_japanese() {
        for (text, want) in [("Hello.", "Hello. "), ("", ""), ("你好。", "你好。"), ("はい", "はい"), ("네", "네 ")]
        {
            assert_eq!(spaced(text.to_owned()), want);
        }
    }

    #[test]
    fn line_breaks_go_without_splitting_words() {
        for (text, want) in [
            (" Hello\n there.\n", "Hello there."),
            // whisper.cpp breaks a line anywhere; a new word starts with its own space.
            (
                " die Herstellung von Masch\ninen zur\n Automatisierung",
                "die Herstellung von Maschinen zur Automatisierung",
            ),
            ("One line.\nAnother.\r\nThird.", "One line. Another. Third."),
            (" \n", ""),
        ] {
            assert_eq!(one_line(text), want);
        }
    }

    #[test]
    fn a_start_with_only_the_required_fields_is_read() {
        let c: Command = serde_json::from_str(r#"{"header":{"name":"StartRecognition"},"context":{}}"#)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!c.payload.enable_voice_detection && c.payload.format.is_none());
    }
}
