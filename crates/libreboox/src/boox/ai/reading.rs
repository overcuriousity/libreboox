//! The reading assistant `POST service/ai/reading` (R§2): `init` enveloped, `chat` and `highlight`
//! streamed.
//!
//! - `Action:"init"` (a Retrofit call, not streamed) answers `ok({"systemPrompt": s})`: the built-in
//!   `reading` template with the book's author and name. The tablet stores it and sends it back as
//!   `SystemInfo`. No upstream call.
//! - Any other action is a question (`chat`, or `highlight` with `HighlightText`), streamed as NDJSON:
//!   - system = `SystemInfo`, else the owner prompt named by `Scene` (`HighlightType` for
//!     `highlight`), else the built-in `reading` template; then the `Options` language and length
//!     hint; then `BookContent`, cut to `ContextWindow` characters (32 000 when missing or not a
//!     number);
//!   - user = the `UserMessage` text parts, `HighlightText` for `highlight`, then the images, read
//!     from libreboox's own store only (`super::images`; any other URL is dropped, never fetched);
//!   - model: the images model when an image remains, else the chat model.
//! - Lines (R§2, emission order inferred): one delta line per upstream chunk (`resList:[delta]`),
//!   a `final:true` line with the whole text, then, with `Params.EnableFollowUp`, a
//!   `follow_up_start:true` line and up to 3 question lines from a second, non-streamed chat call
//!   (its failure only skips the questions), then `final:true` with an empty `resList`. A keepalive
//!   is an empty delta line. An upstream failure before any text is one `100008` line; after some
//!   text the stream ends as if the answer were complete.
//! - Records: the conversation `ConversationId` (created if needed) gets a user record and an AI
//!   record; the AI record holds the text (status 5 when the stream was interrupted or the tablet
//!   left) and the follow-up questions.
//!
//! Nothing here logs a prompt, an answer, a URL or an id.

use std::pin::pin;

use axum::extract::Request;
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::time::sleep_until;

use super::store::{STATUS_DONE, STATUS_INTERRUPTED};
use super::{MSG_NOT_SET_UP, NOT_SET_UP, Ndjson, NdjsonTx, limit, not_set_up, ok, read_json, stream_line};
use crate::ai::client::{AiError, ChatRequest, Content, Message, Part, Role};
use crate::ai::jobs::new_id;
use crate::ai::prompt::{self, Vars};
use crate::ai::upstream;
use crate::app::AppState;
use crate::settings::Feature;

const ROUTE: &str = "/service/ai/reading";
/// `ContextWindow` when the tablet sends none, or no number.
const CONTEXT_DEFAULT: usize = 32_000;
/// The follow-up request, as the second call's last user message.
const FOLLOW_UP_ASK: &str = "Give 3 follow-up questions, one per line.";
const FOLLOW_UPS: usize = 3;
/// A conversation the stream creates is named after the question's first characters.
const NAME_CHARS: usize = 40;

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let _ = key;
    let body = match read_json::<Value>(st, ROUTE, req, limit("reading")).await {
        Ok((_, v)) => v,
        Err(res) => return res,
    };
    let params = body.get("Params").cloned().unwrap_or(Value::Null);
    if text(&body, "Action") == "init" {
        return init(st, &params).await;
    }
    ask(st, &body, &params).await
}

/// A field as text: a string as is, a number or boolean written out, anything else empty.
fn text(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// The book's author: `Author` (init) or `AuthorName` (questions).
fn author(params: &Value) -> String {
    let a = text(params, "AuthorName");
    if a.is_empty() { text(params, "Author") } else { a }
}

fn flag(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// `ContextWindow` as a character count: a non-negative number or a string holding one.
fn context_window(params: &Value) -> usize {
    let n = match params.get("ContextWindow") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    n.map_or(CONTEXT_DEFAULT, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

async fn init(st: &AppState, params: &Value) -> Response {
    match upstream(st, Feature::Chat).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_set_up(),
        Err(e) => {
            tracing::warn!(error = %e, "AI reading: settings could not be read");
            return super::fail(super::OTHER, "The request could not be served.");
        }
    }
    let (a, book) = (author(params), text(params, "BookName"));
    let s = prompt::render(prompt::builtin("reading"), &Vars { author: &a, book: &book, ..Vars::default() });
    ok(json!({"systemPrompt": s}))
}

/// What a question asks for, from the request.
struct Question {
    conversation: String,
    action: String,
    scene: String,
    highlight_type: String,
    highlight_text: String,
    engine: String,
    model: String,
    /// The `UserMessage` text parts joined, plus the highlighted text.
    texts: Vec<String>,
    follow_up: bool,
}

impl Question {
    /// The record's content: the question, else the highlighted text.
    fn summary(&self) -> String {
        self.texts.join("\n")
    }
}

/// The system text for a question (see the module docs).
fn system_text(st: &AppState, body: &Value, params: &Value, q: &Question) -> String {
    let own = text(params, "SystemInfo");
    let (a, book) = (author(params), text(params, "BookName"));
    let mut s = if own.trim().is_empty() {
        let name = if q.action == "highlight" && !q.highlight_type.is_empty() { &q.highlight_type } else { &q.scene };
        let integ = st.settings.current();
        let template = integ
            .ai
            .prompts
            .iter()
            .find(|p| !name.is_empty() && &p.name == name)
            .map_or_else(|| prompt::builtin("reading").to_owned(), |p| p.template.clone());
        let vars = Vars { author: &a, book: &book, text: &q.highlight_text, ..Vars::default() };
        prompt::render(&template, &vars)
    } else {
        own
    };
    let options = body.get("Options").cloned().unwrap_or(Value::Null);
    let words = options.get("WordCount").and_then(Value::as_u64).map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
    let hint = prompt::lang_hint(&text(&options, "Lang"), words);
    if !hint.is_empty() {
        s.push_str("\n\n");
        s.push_str(&hint);
    }
    let content: String = text(params, "BookContent").chars().take(context_window(params)).collect();
    if !content.trim().is_empty() {
        s.push_str("\n\n");
        s.push_str(&content);
    }
    s
}

/// The `UserMessage` parts: their texts and their image URLs, in order.
fn user_parts(body: &Value) -> (Vec<String>, Vec<String>) {
    let (mut texts, mut urls) = (Vec::new(), Vec::new());
    for p in body.get("UserMessage").and_then(Value::as_array).into_iter().flatten() {
        match p.get("type").and_then(Value::as_str) {
            Some("text") => {
                let t = text(p, "text");
                if !t.is_empty() {
                    texts.push(t);
                }
            }
            Some("image_url") => {
                let url = match p.get("image_url") {
                    Some(Value::String(u)) => Some(u.clone()),
                    Some(o) => o.get("url").and_then(Value::as_str).map(str::to_owned),
                    None => None,
                };
                urls.extend(url);
            }
            _ => {}
        }
    }
    (texts, urls)
}

async fn ask(st: &AppState, body: &Value, params: &Value) -> Response {
    let (mut texts, urls) = user_parts(body);
    let action = text(body, "Action");
    let highlight_text = text(params, "HighlightText");
    if action == "highlight" && !highlight_text.is_empty() {
        texts.push(highlight_text.clone());
    }
    let images = if urls.is_empty() { Vec::new() } else { super::images(st, &urls).await };
    let feature = if images.is_empty() { Feature::Chat } else { Feature::Vision };
    let (tx, res) = Ndjson::response(st, ROUTE);
    let up = match upstream(st, feature).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            tx.line(&stream_line(NOT_SET_UP, MSG_NOT_SET_UP, true, false, vec![], 0, "", ""));
            return res;
        }
        Err(e) => {
            tracing::warn!(error = %e, "AI reading: settings could not be read");
            tx.line(&stream_line(super::OTHER, "The request could not be served.", true, false, vec![], 0, "", ""));
            return res;
        }
    };
    let conversation = Some(text(body, "ConversationId")).filter(|c| !c.is_empty()).unwrap_or_else(new_id);
    let q = Question {
        conversation,
        action,
        scene: text(params, "Scene"),
        highlight_type: text(params, "HighlightType"),
        highlight_text,
        engine: text(body, "Engine"),
        model: text(body, "Model"),
        texts,
        follow_up: flag(params, "EnableFollowUp"),
    };
    let system = system_text(st, body, params, &q);
    let user = if images.is_empty() {
        Content::Text(q.texts.join("\n"))
    } else {
        Content::Parts(q.texts.iter().cloned().map(Part::Text).chain(images).collect())
    };
    let req = ChatRequest {
        model: up.1.clone(),
        messages: vec![
            Message { role: Role::System, content: Content::Text(system) },
            Message { role: Role::User, content: user },
        ],
        max_tokens: None,
    };
    let st = st.clone();
    tokio::spawn(async move { answer(st, tx, up.0, req, q).await });
    res
}

/// The record ids, or empty ids when the records could not be stored (the answer still streams).
async fn records(st: &AppState, q: &Question) -> (String, String) {
    let name: String = q.summary().chars().take(NAME_CHARS).collect();
    let common = json!({
        "action": q.action,
        "scene": q.scene,
        "highlightType": q.highlight_type,
        "highlightText": q.highlight_text,
        "engine": q.engine,
        "model": q.model,
        "recordType": 0,
    });
    let stored = async {
        st.store.ai_conversation_ensure(&q.conversation, &name).await?;
        let user = st.store.ai_record_add(&q.conversation, "user", &q.summary(), &common).await?;
        let mut fields = common.clone();
        fields["userRecord"] = json!(user);
        let ai = st.store.ai_record_add(&q.conversation, "ai", "", &fields).await?;
        Ok::<_, crate::error::Error>((user, ai))
    };
    match stored.await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(error = %e, "AI reading: the records could not be stored");
            (String::new(), String::new())
        }
    }
}

/// How the upstream answer ended.
enum End {
    /// The whole answer (or the text before the upstream broke off).
    Done,
    /// Interrupted by the tablet, or the tablet left.
    Stopped,
    /// Failed before any text.
    Failed(AiError),
}

/// Streams the answer to the tablet and stores it.
async fn answer(st: AppState, tx: NdjsonTx, up: crate::ai::client::Upstream, req: ChatRequest, q: Question) {
    let (user_id, ai_id) = records(&st, &q).await;
    let guard = st.ai.register(&q.conversation);
    let token = guard.token().clone();
    let line = |code: i64, msg: &str, fin: bool, start: bool, list: Vec<String>, total: usize| {
        stream_line(code, msg, fin, start, list, total, &user_id, &ai_id)
    };
    let mut full = String::new();
    let mut total = 0usize;
    let end = 'run: {
        // A permit per upstream call; keepalives while waiting for one, too.
        let _permit = {
            let mut acquire = pin!(st.ai.upstream.clone().acquire_owned());
            loop {
                tokio::select! {
                    p = &mut acquire => break p.ok(),
                    () = tx.closed() => break 'run End::Stopped,
                    () = token.cancelled() => break 'run End::Stopped,
                    () = sleep_until(tx.next_keepalive()) => { tx.line(&line(0, "", false, false, vec![], 0)); }
                }
            }
        };
        let call = st.ai.client.chat_stream(&up, &req);
        let mut call = pin!(call);
        let stream = loop {
            tokio::select! {
                r = &mut call => break r,
                () = tx.closed() => break 'run End::Stopped,
                () = token.cancelled() => break 'run End::Stopped,
                () = sleep_until(tx.next_keepalive()) => { tx.line(&line(0, "", false, false, vec![], 0)); }
            }
        };
        let mut stream = match stream {
            Ok(s) => pin!(s),
            Err(e) => break 'run End::Failed(e),
        };
        loop {
            tokio::select! {
                item = stream.next() => match item {
                    Some(Ok(delta)) => {
                        total += delta.chars().count();
                        full.push_str(&delta);
                        if !tx.line(&line(0, "", false, false, vec![delta], total)) {
                            break 'run End::Stopped;
                        }
                    }
                    Some(Err(e)) if full.is_empty() => break 'run End::Failed(e),
                    Some(Err(_)) | None => break 'run End::Done,
                },
                () = tx.closed() => break 'run End::Stopped,
                () = token.cancelled() => break 'run End::Stopped,
                () = sleep_until(tx.next_keepalive()) => { tx.line(&line(0, "", false, false, vec![], total)); }
            }
        }
    };
    let mut follow_ups = Vec::new();
    let failed = matches!(end, End::Failed(_));
    let status = match end {
        End::Failed(e) => {
            let (code, msg) = super::upstream_failure(&e);
            tx.line(&line(code, msg, true, false, vec![], 0));
            STATUS_DONE
        }
        End::Stopped => {
            tx.line(&line(0, "", true, false, vec![full.clone()], total));
            STATUS_INTERRUPTED
        }
        End::Done => {
            tx.line(&line(0, "", true, false, vec![full.clone()], total));
            if q.follow_up && !full.is_empty() && !tx.is_closed() {
                tx.line(&line(0, "", false, true, vec![], total));
                follow_ups = follow_up(&st, &tx, &q, &full, &token, &line, total).await;
                for f in &follow_ups {
                    tx.line(&line(0, "", false, false, vec![f.clone()], total));
                }
            }
            STATUS_DONE
        }
    };
    if !ai_id.is_empty()
        && let Err(e) = st.store.ai_record_finish(&ai_id, &full, status, &follow_ups).await
    {
        tracing::warn!(error = %e, "AI reading: the answer could not be stored");
    }
    if !failed {
        tx.line(&line(0, "", true, false, vec![], total));
    }
    drop(guard);
}

/// Up to 3 follow-up questions from a second, non-streamed chat call; none when it fails.
async fn follow_up(
    st: &AppState,
    tx: &NdjsonTx,
    q: &Question,
    answer: &str,
    token: &tokio_util::sync::CancellationToken,
    line: &impl Fn(i64, &str, bool, bool, Vec<String>, usize) -> Value,
    total: usize,
) -> Vec<String> {
    let up = match upstream(st, Feature::Chat).await {
        Ok(Some(u)) => u,
        _ => return Vec::new(),
    };
    let req = ChatRequest {
        model: up.1,
        messages: vec![
            Message { role: Role::User, content: Content::Text(q.summary()) },
            Message { role: Role::Assistant, content: Content::Text(answer.to_owned()) },
            Message { role: Role::User, content: Content::Text(FOLLOW_UP_ASK.to_owned()) },
        ],
        max_tokens: None,
    };
    let call = async {
        let _permit = st.ai.upstream.clone().acquire_owned().await.ok();
        st.ai.client.chat(&up.0, &req).await
    };
    let mut call = pin!(call);
    let reply = loop {
        tokio::select! {
            r = &mut call => break r,
            () = tx.closed() => return Vec::new(),
            () = token.cancelled() => return Vec::new(),
            () = sleep_until(tx.next_keepalive()) => { tx.line(&line(0, "", false, false, vec![], total)); }
        }
    };
    match reply {
        Ok(r) => questions(&r.text),
        Err(_) => Vec::new(),
    }
}

/// The first 3 non-empty lines, without list markers ("1.", "2)", "-", "*", "•").
fn questions(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| {
            let l = l.trim();
            let digits = l.trim_start_matches(|c: char| c.is_ascii_digit());
            let l = if digits.len() < l.len() && (digits.starts_with('.') || digits.starts_with(')')) {
                &digits[1..]
            } else {
                l.trim_start_matches(['-', '*', '•'])
            };
            l.trim().to_owned()
        })
        .filter(|l| !l.is_empty())
        .take(FOLLOW_UPS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_drop_markers_and_blank_lines() {
        assert_eq!(questions("1. A?\n\n2) B?\n- C?\nD?"), vec!["A?", "B?", "C?"]);
        assert_eq!(questions("  \n* Only?"), vec!["Only?"]);
        assert_eq!(questions("2024 was a year?"), vec!["2024 was a year?"]);
    }

    #[test]
    fn context_window_reads_numbers_and_strings() {
        assert_eq!(context_window(&json!({"ContextWindow": "10"})), 10);
        assert_eq!(context_window(&json!({"ContextWindow": 7})), 7);
        assert_eq!(context_window(&json!({"ContextWindow": "x"})), CONTEXT_DEFAULT);
        assert_eq!(context_window(&json!({"ContextWindow": -3})), CONTEXT_DEFAULT);
        assert_eq!(context_window(&json!({})), CONTEXT_DEFAULT);
    }
}
