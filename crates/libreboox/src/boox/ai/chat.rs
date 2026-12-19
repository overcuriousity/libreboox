//! The chat stream `POST service/sendMessageWithStream` (R§1).
//!
//! The tablet's `AssistantRequestInfo` (PascalCase) becomes one streamed chat completion:
//! - system: the owner's prompt named `PromptType`, else the built-in one for `ClusterType`
//!   (`ai::prompt::resolve`; the owner may have changed its text), rendered with author, book, text, language and word count; then `CustomPrompt`
//!   and the language hint (`WordCount` only fills `{words}`, see `prompt::lang_hint`), each as its own paragraph;
//! - then `HistoryMessages` (roles `user` and `ai`, the tablet's name for answers, or `assistant`;
//!   the last [`HISTORY_MAX`]);
//! - then the user's text from `TextList`: `reading` the 3rd item (page text), `asking` the 4th,
//!   `docProcessing` the 3rd; otherwise the last non-empty item, and with none `CustomPrompt` (then
//!   not repeated in the system text). An empty text sends no user message.
//!
//! Model: the owner's tablet model whose id is `Model` gives its upstream model, else the chat model.
//!
//! An empty `ConversationId` gets a new id; the tablet never learns it (the lines carry only the
//! record ids), so it cannot interrupt that stream, and the conversation is stored under an id the
//! tablet does not know.
//!
//! The conversation is created if needed (named after the first 40 characters of the text), a
//! user record and an AI record are added, and their ids go out in every line. Lines carry the
//! answer so far (cumulative, one `resList` item), at most one per [`THROTTLE`]; the last line is
//! `final:true` with the whole text. With no line for `Timings::keepalive` the last line is sent
//! again (`resList:[]` before any text). An upstream failure before any text is one final `100008`
//! line; after some text the text so far ends the answer as usual. An interrupt (or the tablet
//! hanging up) stops the upstream call and marks the AI record interrupted; the AI record always
//! gets the text the tablet saw.
//!
//! Not set up, or a failure inside libreboox before the records exist: one final line with an
//! empty `resList` and record ids, code `100004` or `-1` (as `service/ai/reading`).
//!
//! engram (only once the owner set it up, `ai::engram`): the own prompt is the one `PromptType`
//! names, else the chat prompt whose title opens the text (a chip types only its title,
//! `prompt::by_title`). Of kind `engram_ask` it is answered by engram from the notes, of kind
//! `engram_keep` the text after the title (else the conversation's last answer) is kept in engram;
//! neither calls the chat model, and both are stored and streamed like an answer. A template with
//! `{notes}` gets engram's excerpts for the question; when engram cannot be searched the request is
//! refused (`100008`, `engram::MSG_NOTES_FAILED`) and the chat model is not called.

use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use axum::extract::Request;
use axum::response::Response;
use futures_util::StreamExt;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::store::{STATUS_DONE, STATUS_INTERRUPTED};
use super::{
    MSG_INTERNAL, MSG_NOT_SET_UP, NOT_SET_UP, Ndjson, NdjsonTx, OTHER, UPSTREAM_FAILED, stream_line, upstream_failure,
};
use crate::ai::client::{AiError, ChatRequest, Content, Message, Role, Upstream};
use crate::ai::engram::{self, MSG_ENGRAM_FAILED, MSG_ENGRAM_NOT_SET_UP, MSG_NOTES_FAILED, NOTES_HITS};
use crate::ai::jobs::new_id;
use crate::ai::prompt::{self, Vars};
use crate::ai::seen::{self, Kind};
use crate::app::AppState;
use crate::settings::{AiSettings, Feature, ModelRef, Prompt, PromptKind};

const ROUTE: &str = "/service/sendMessageWithStream";
/// At most one text line per this long.
const THROTTLE: Duration = Duration::from_millis(250);
/// History messages forwarded.
const HISTORY_MAX: usize = 40;
/// A new conversation's name: the text's first characters.
const NAME_CHARS: usize = 40;

/// `AssistantRequestInfo` (R§1). Fields the tablet adds are ignored; a missing, `null` or numeric
/// text field reads as text.
#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ChatIn {
    #[serde(deserialize_with = "text")]
    cluster_type: String,
    #[serde(deserialize_with = "text")]
    conversation_id: String,
    #[serde(deserialize_with = "text")]
    custom_prompt: String,
    #[serde(deserialize_with = "text")]
    engine: String,
    #[serde(deserialize_with = "text")]
    model: String,
    options: Value,
    #[serde(deserialize_with = "text")]
    prompt_type: String,
    text_list: Value,
    history_messages: Value,
}

fn text<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(as_text(&Value::deserialize(d)?))
}

fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// What the request asks for, mapped.
struct Plan {
    request: ChatRequest,
    /// The user's text (also the user record's content).
    question: String,
    /// The tablet model chosen, if any.
    tablet: Option<ModelRef>,
}

/// Item `n` of `TextList`, as text.
fn item(list: &Value, n: usize) -> String {
    list.get(n).map(as_text).unwrap_or_default()
}

/// The user's text, and whether it is `CustomPrompt` (no other text was sent).
fn question_of(r: &ChatIn) -> (String, bool) {
    let list = &r.text_list;
    let mut question = match r.cluster_type.as_str() {
        "reading" | "docProcessing" => item(list, 2),
        "asking" => item(list, 3),
        _ => String::new(),
    };
    if question.trim().is_empty() {
        question =
            list.as_array().and_then(|a| a.iter().map(as_text).rfind(|s| !s.trim().is_empty())).unwrap_or_default();
    }
    let custom = r.custom_prompt.trim();
    let custom_is_question = question.trim().is_empty() && !custom.is_empty();
    if custom_is_question {
        question = custom.to_owned();
    }
    (question, custom_is_question)
}

/// The own prompt that answers: the one `PromptType` names, else the chat prompt whose title opens
/// the text, with the text after the title.
fn own<'a>(ai: &'a AiSettings, r: &ChatIn, question: &str) -> Option<(&'a Prompt, String)> {
    match ai.prompts.iter().find(|p| !r.prompt_type.is_empty() && p.name == r.prompt_type) {
        Some(p) => Some((p, question.to_owned())),
        None => prompt::by_title(ai, question),
    }
}

/// The request with `chat_model`, or with the tablet model the tablet chose (then `Plan::tablet`
/// names it, and its endpoint serves the request). `notes` fills `{notes}`.
fn plan(ai: &AiSettings, r: &ChatIn, chat_model: String, notes: &str) -> Plan {
    let list = &r.text_list;
    let author = item(list, 0);
    let book = item(list, 1);
    let (question, custom_is_question) = question_of(r);
    let custom = r.custom_prompt.trim();
    let lang = r.options.get("Lang").map(as_text).unwrap_or_default();
    let words = match r.options.get("WordCount") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    };
    let words = u32::try_from(words).unwrap_or(u32::MAX);
    let template = match own(ai, r, &question) {
        Some((p, _)) => p.template.as_str(),
        None => prompt::base(ai, &r.cluster_type).template(),
    };
    let vars = Vars { author: &author, book: &book, text: &question, lang: &lang, words, notes };
    let mut system = vec![prompt::render(template, &vars)];
    if !custom_is_question && !custom.is_empty() {
        system.push(custom.to_owned());
    }
    let hint = prompt::lang_hint(&lang);
    if !hint.is_empty() {
        system.push(hint);
    }
    let system = system.into_iter().filter(|s| !s.trim().is_empty()).collect::<Vec<_>>().join("\n\n");

    let mut messages = Vec::new();
    if !system.is_empty() {
        messages.push(Message { role: Role::System, content: Content::Text(system) });
    }
    let history: Vec<Message> = r
        .history_messages
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let role = match m.get("role").and_then(Value::as_str) {
                        Some("user") => Role::User,
                        // The tablet names a turn by the record's owner: `ai` for answers.
                        Some("ai" | "assistant") => Role::Assistant,
                        _ => return None,
                    };
                    Some(Message { role, content: Content::Text(m.get("content").map(as_text).unwrap_or_default()) })
                })
                .collect()
        })
        .unwrap_or_default();
    let skip = history.len().saturating_sub(HISTORY_MAX);
    messages.extend(history.into_iter().skip(skip));
    if !question.trim().is_empty() {
        messages.push(Message { role: Role::User, content: Content::Text(question.clone()) });
    }
    let tablet = ai.tablet_models.iter().find(|m| !r.model.is_empty() && m.id == r.model).map(|m| m.upstream.clone());
    let model = tablet.as_ref().map_or(chat_model, |m| m.model.clone());
    Plan { request: ChatRequest { model, messages, max_tokens: None }, question, tablet }
}

/// Answers `POST service/sendMessageWithStream`.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let _ = key;
    let (_, body) = match super::read_json::<ChatIn>(st, ROUTE, req, super::limit("chat")).await {
        Ok(v) => v,
        Err(res) => return res,
    };
    seen::record(&st.store, Kind::PromptType, &body.prompt_type).await;
    seen::record(&st.store, Kind::ChatType, &body.cluster_type).await;
    let integ = st.settings.current();
    let (question, _) = question_of(&body);
    let chosen = own(&integ.ai, &body, &question);
    if let Some((p, rest)) = &chosen
        && p.kind != PromptKind::Model
    {
        return from_engram(st, &body, p.kind, rest).await;
    }
    let template = match &chosen {
        Some((p, _)) => p.template.clone(),
        None => prompt::base(&integ.ai, &body.cluster_type).template().to_owned(),
    };
    let (up, chat_model) = match crate::ai::upstream(st, Feature::Chat).await {
        Ok(Some(u)) => u,
        Ok(None) => return last_line(st, NOT_SET_UP, MSG_NOT_SET_UP),
        Err(e) => {
            super::log_internal(ROUTE, super::error_kind(&e));
            return last_line(st, OTHER, MSG_INTERNAL);
        }
    };
    let notes = if template.contains(prompt::NOTES) {
        match notes(st, &question).await {
            Ok(n) => n,
            Err(line) => return line,
        }
    } else {
        String::new()
    };
    let plan = plan(&integ.ai, &body, chat_model, &notes);
    // A tablet model is served by its own endpoint (the Chat endpoint when it names that one).
    let up = match &plan.tablet {
        None => up,
        Some(r) => match crate::ai::resolve(st, r).await {
            Ok(Some((u, _))) => u,
            Ok(None) => up,
            Err(e) => {
                super::log_internal(ROUTE, super::error_kind(&e));
                return last_line(st, OTHER, MSG_INTERNAL);
            }
        },
    };
    let conversation = if body.conversation_id.is_empty() { new_id() } else { body.conversation_id.clone() };
    let ids = match records(st, &conversation, &body, &plan.question).await {
        Ok(ids) => ids,
        Err(e) => {
            super::log_internal(ROUTE, super::error_kind(&e));
            return last_line(st, OTHER, MSG_INTERNAL);
        }
    };
    let guard = st.ai.register(&conversation);
    let (tx, res) = Ndjson::response(st, ROUTE);
    let st = st.clone();
    tokio::spawn(async move {
        let mut s = Answer::new(tx, ids);
        let end = s.run(&st, &up, &plan.request, guard.token()).await;
        let status = s.finish(end);
        if let Err(e) = st.store.ai_record_finish(&s.ids.ai, &s.text, status, &[]).await {
            tracing::warn!(route = ROUTE, kind = super::error_kind(&e), "AI chat: the answer could not be stored");
        }
        drop(guard);
    });
    res
}

/// `{notes}` for `question`: engram's excerpts, empty while engram is not set up; the refusal
/// line when engram cannot be searched.
async fn notes(st: &AppState, question: &str) -> Result<String, Response> {
    match engram::connection(st).await {
        Ok(None) => Ok(String::new()),
        Ok(Some(e)) => match st.ai.client.engram_search(&e, question, NOTES_HITS).await {
            Ok(hits) => Ok(engram::excerpts(&hits)),
            Err(_) => Err(last_line(st, UPSTREAM_FAILED, MSG_NOTES_FAILED)),
        },
        Err(e) => {
            super::log_internal(ROUTE, super::error_kind(&e));
            Err(last_line(st, OTHER, MSG_INTERNAL))
        }
    }
}

/// An `engram_ask` or `engram_keep` prompt: `rest` is the text after its title. Stored and streamed
/// like a chat answer; no chat-model call.
async fn from_engram(st: &AppState, body: &ChatIn, kind: PromptKind, rest: &str) -> Response {
    let e = match engram::connection(st).await {
        Ok(Some(e)) => e,
        Ok(None) => return last_line(st, NOT_SET_UP, MSG_ENGRAM_NOT_SET_UP),
        Err(e) => {
            super::log_internal(ROUTE, super::error_kind(&e));
            return last_line(st, OTHER, MSG_INTERNAL);
        }
    };
    // Keep without text keeps the conversation's last answer.
    let text = if rest.trim().is_empty() && kind == PromptKind::EngramKeep {
        last_answer(&body.history_messages)
    } else {
        rest.trim().to_owned()
    };
    let (question, _) = question_of(body);
    let conversation = if body.conversation_id.is_empty() { new_id() } else { body.conversation_id.clone() };
    let ids = match records(st, &conversation, body, &question).await {
        Ok(ids) => ids,
        Err(e) => {
            super::log_internal(ROUTE, super::error_kind(&e));
            return last_line(st, OTHER, MSG_INTERNAL);
        }
    };
    let guard = st.ai.register(&conversation);
    let (tx, res) = Ndjson::response(st, ROUTE);
    let st = st.clone();
    tokio::spawn(async move {
        let mut s = Answer::new(tx, ids);
        s.fail_msg = Some(MSG_ENGRAM_FAILED);
        let client = st.ai.client.clone();
        let reply = async move {
            let r = match (kind, text.is_empty()) {
                (PromptKind::EngramKeep, true) => Ok("Nothing to keep: write the text after the title.".to_owned()),
                (PromptKind::EngramKeep, false) => engram::keep(&client, &e, &text).await,
                (_, true) => Ok("Write your question after the title.".to_owned()),
                (_, false) => engram::ask(&client, &e, &text).await,
            };
            r.map(|t| futures_util::stream::iter([Ok(t)]))
        };
        let end = s.relay(guard.token(), reply).await;
        let status = s.finish(end);
        if let Err(e) = st.store.ai_record_finish(&s.ids.ai, &s.text, status, &[]).await {
            tracing::warn!(route = ROUTE, kind = super::error_kind(&e), "AI chat: the answer could not be stored");
        }
        drop(guard);
    });
    res
}

/// The last answer in `HistoryMessages`, or empty.
fn last_answer(history: &Value) -> String {
    history
        .as_array()
        .and_then(|a| {
            a.iter().rev().find(|m| matches!(m.get("role").and_then(Value::as_str), Some("ai" | "assistant")))
        })
        .and_then(|m| m.get("content"))
        .map(as_text)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// The answer before any record exists: one final line with `code` and `message` (the tablet
/// reads this route line by line, as `service/ai/reading`).
fn last_line(st: &AppState, code: i64, message: &str) -> Response {
    let (tx, res) = Ndjson::response(st, ROUTE);
    tx.line(&stream_line(code, message, true, false, Vec::new(), 0, "", ""));
    res
}

struct Ids {
    user: String,
    ai: String,
}

/// Creates the conversation if needed and adds the user and AI records.
async fn records(st: &AppState, conversation: &str, r: &ChatIn, question: &str) -> Result<Ids, crate::error::Error> {
    let name: String = question.trim().chars().take(NAME_CHARS).collect();
    st.store.ai_conversation_ensure(conversation, &name).await?;
    let fields = json!({
        "action": "chat",
        "scene": r.cluster_type,
        "engine": r.engine,
        "model": r.model,
        "recordType": 0,
    });
    let user = st.store.ai_record_add(conversation, "user", question, &fields).await?;
    let mut ai_fields = fields;
    ai_fields["userRecord"] = json!(user);
    let ai = st.store.ai_record_add(conversation, "ai", "", &ai_fields).await?;
    Ok(Ids { user, ai })
}

/// How the upstream call ended.
enum End {
    Done,
    Failed(AiError),
    /// The tablet interrupted the conversation or hung up.
    Interrupted,
}

/// The answer being streamed to the tablet.
struct Answer {
    tx: NdjsonTx,
    ids: Ids,
    /// The text so far.
    text: String,
    /// The last line sent (or, before any, the empty one): what a keepalive repeats.
    last: Value,
    /// Text not sent yet.
    pending: bool,
    /// When the last text line went out.
    sent_at: Option<Instant>,
    /// The message for a failure before any text, in place of the chat model's.
    fail_msg: Option<&'static str>,
}

impl Answer {
    fn new(tx: NdjsonTx, ids: Ids) -> Self {
        let last = stream_line(0, "", false, false, Vec::new(), 0, &ids.user, &ids.ai);
        Self { tx, ids, text: String::new(), last, pending: false, sent_at: None, fail_msg: None }
    }

    fn line(&self, code: i64, message: &str, final_: bool, list: Vec<String>) -> Value {
        let words = self.text.chars().count();
        stream_line(code, message, final_, false, list, words, &self.ids.user, &self.ids.ai)
    }

    fn keepalive(&mut self) {
        self.tx.line(&self.last);
    }

    /// The text so far as `resList`: none before any text (the keepalive's shape).
    fn list(&self) -> Vec<String> {
        if self.text.is_empty() { Vec::new() } else { vec![self.text.clone()] }
    }

    /// Sends the text so far.
    fn emit(&mut self) {
        self.last = self.line(0, "", false, vec![self.text.clone()]);
        self.pending = false;
        self.sent_at = Some(Instant::now());
        self.tx.line(&self.last);
    }

    /// When the pending text is due, if any.
    fn flush_at(&self) -> Option<Instant> {
        self.pending.then(|| self.sent_at.map_or_else(Instant::now, |t| t + THROTTLE))
    }

    /// Waits for `fut`, sending keepalives meanwhile; `Err` when the tablet interrupts or hangs up.
    async fn wait<F: Future>(&mut self, token: &CancellationToken, fut: F) -> Result<F::Output, End> {
        let tx = self.tx.clone();
        let mut fut = pin!(fut);
        loop {
            tokio::select! {
                biased;
                () = tx.closed() => return Err(End::Interrupted),
                () = token.cancelled() => return Err(End::Interrupted),
                out = &mut fut => return Ok(out),
                () = sleep_until(self.tx.next_keepalive()) => self.keepalive(),
            }
        }
    }

    /// Calls the upstream and streams its text until it ends, fails, or the tablet stops it.
    async fn run(&mut self, st: &AppState, up: &Upstream, req: &ChatRequest, token: &CancellationToken) -> End {
        // Held until the upstream call ends.
        let _permit = match self.wait(token, st.ai.upstream.clone().acquire_owned()).await {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => return End::Failed(AiError::Unreachable),
            Err(end) => return end,
        };
        self.relay(token, st.ai.client.chat_stream(up, req)).await
    }

    /// Streams the text of the stream `open` gives until it ends, fails, or the tablet stops it.
    async fn relay<S, F>(&mut self, token: &CancellationToken, open: F) -> End
    where
        S: futures_util::Stream<Item = Result<String, AiError>>,
        F: Future<Output = Result<S, AiError>>,
    {
        let stream = match self.wait(token, open).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return End::Failed(e),
            Err(end) => return end,
        };
        let mut stream = pin!(stream);
        let tx = self.tx.clone();
        loop {
            let flush_at = self.flush_at();
            tokio::select! {
                biased;
                () = tx.closed() => return End::Interrupted,
                () = token.cancelled() => return End::Interrupted,
                item = stream.next() => match item {
                    None => return End::Done,
                    Some(Err(e)) => return End::Failed(e),
                    Some(Ok(delta)) if delta.is_empty() => {}
                    Some(Ok(delta)) => {
                        self.text.push_str(&delta);
                        self.pending = true;
                        if self.flush_at().is_some_and(|t| t <= Instant::now()) {
                            self.emit();
                        }
                    }
                },
                () = sleep_until(flush_at.unwrap_or_else(Instant::now)), if flush_at.is_some() => self.emit(),
                () = sleep_until(self.tx.next_keepalive()) => self.keepalive(),
            }
        }
    }

    /// Sends the last line for `end`; the AI record's status.
    fn finish(&mut self, end: End) -> i64 {
        let (line, status) = match end {
            End::Failed(e) if self.text.is_empty() => {
                let (code, message) = upstream_failure(&e);
                (self.line(code, self.fail_msg.unwrap_or(message), true, Vec::new()), STATUS_DONE)
            }
            End::Done | End::Failed(_) => (self.line(0, "", true, self.list()), STATUS_DONE),
            End::Interrupted => (self.line(0, "", true, self.list()), STATUS_INTERRUPTED),
        };
        self.tx.line(&line);
        status
    }
}
