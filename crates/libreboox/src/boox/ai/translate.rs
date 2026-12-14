//! Translation `POST service/translateViaStream` (NDJSON) and `POST service/translate` (R§8).
//!
//! The body is `{"SourceLanguage","TargetLanguage","TextList":[…],"Options":{…}}` (at most
//! [`ITEMS_MAX`] items; `Options` is ignored). Each item is one upstream call, in order, with the
//! system message "Translate the user's text from … to …. Return only the translation.". A blank
//! item is answered with an empty translation and no call.
//!
//! Every answer, line or body, has the shape
//! `{"result_code":0,"message":"","data":{"TranslationList":[{"Translation","DetectedSourceLanguage"}],"ResponseMetadata":{"Error":null}}}`.
//! The stream sends the finished items plus the current item's text so far (cumulative, the last
//! line wins): a line per upstream chunk but at most one per [`LINE_EVERY`], a line when an item
//! is done (the last one is the complete answer), and the same line again after a keepalive
//! period of silence. A failure (or "not set up") sets `result_code` and
//! `data.ResponseMetadata.Error = {"Code","Message"}` and keeps the finished items; a failure inside
//! libreboox is code `-1` with `super::MSG_INTERNAL` in that shape.
//! `DetectedSourceLanguage` is the request's `SourceLanguage`, or `""` for auto.

use std::pin::pin;
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};

use super::{
    MSG_INTERNAL, MSG_NOT_SET_UP, NOT_SET_UP, Ndjson, NdjsonTx, OTHER, http_fail, limit, read_json, upstream_failure,
};
use crate::ai::client::{ChatRequest, Content, Message, Role};
use crate::app::AppState;
use crate::settings::Feature;

/// At most this many items in one request.
pub const ITEMS_MAX: usize = 50;
/// The stream's lines are at least this far apart (the last line is always sent).
const LINE_EVERY: Duration = Duration::from_millis(250);

const STREAM: &str = "/service/translateViaStream";
const PLAIN: &str = "/service/translate";

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct In {
    source_language: Option<String>,
    target_language: Option<String>,
    text_list: Vec<String>,
}

/// The system message: from `source` (empty: the detected language) to `target`.
pub(crate) fn system(source: &str, target: &str) -> String {
    let from = if source.is_empty() { "the detected language" } else { source };
    format!("Translate the user's text from {from} to {target}. Return only the translation.")
}

/// What one request translates and how.
struct Job {
    items: Vec<String>,
    /// The request's `SourceLanguage`, trimmed; empty for auto.
    source: String,
    target: String,
}

impl Job {
    fn request(&self, model: &str, text: &str) -> ChatRequest {
        let system = system(&self.source, &self.target);
        ChatRequest {
            model: model.to_owned(),
            messages: vec![
                Message { role: Role::System, content: Content::Text(system) },
                Message { role: Role::User, content: Content::Text(text.to_owned()) },
            ],
            max_tokens: None,
        }
    }

    /// One answer: `texts` as the list, `code` 0 for success.
    fn answer<'a>(&self, texts: impl IntoIterator<Item = &'a str>, code: i64, message: &str) -> Value {
        answer(&self.source, texts, code, message)
    }
}

fn answer<'a>(source: &str, texts: impl IntoIterator<Item = &'a str>, code: i64, message: &str) -> Value {
    let list: Vec<Value> =
        texts.into_iter().map(|t| json!({"Translation": t, "DetectedSourceLanguage": source})).collect();
    let error = if code == 0 { Value::Null } else { json!({"Code": code.to_string(), "Message": message}) };
    json!({
        "result_code": code,
        "message": message,
        "data": {"TranslationList": list, "ResponseMetadata": {"Error": error}},
    })
}

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let stream = key == STREAM;
    let route = if stream { STREAM } else { PLAIN };
    let (_, body) = match read_json::<In>(st, route, req, limit("translate")).await {
        Ok(v) => v,
        Err(res) => return res,
    };
    if body.text_list.len() > ITEMS_MAX {
        return http_fail(StatusCode::BAD_REQUEST, "The request is not valid.");
    }
    let job = Job {
        items: body.text_list,
        source: body.source_language.unwrap_or_default().trim().to_owned(),
        target: body.target_language.unwrap_or_default().trim().to_owned(),
    };
    let (up, model) = match crate::ai::upstream(st, Feature::Translation).await {
        Ok(Some(v)) => v,
        Ok(None) => return failed(st, route, stream, &job, NOT_SET_UP, MSG_NOT_SET_UP),
        Err(e) => {
            super::log_internal(route, super::error_kind(&e));
            return failed(st, route, stream, &job, OTHER, MSG_INTERNAL);
        }
    };
    if !stream {
        return plain(st, &job, &up, &model).await;
    }
    let (tx, res) = Ndjson::response(st, STREAM);
    let st = st.clone();
    tokio::spawn(async move { run_stream(&st, &job, &up, &model, &tx).await });
    res
}

/// The answer for a failure before any item: one line (stream) or body, no items.
fn failed(st: &AppState, route: &'static str, stream: bool, job: &Job, code: i64, message: &str) -> Response {
    let v = job.answer([], code, message);
    if !stream {
        return axum::Json(v).into_response();
    }
    let (tx, res) = Ndjson::response(st, route);
    tx.line(&v);
    res
}

async fn plain(st: &AppState, job: &Job, up: &crate::ai::client::Upstream, model: &str) -> Response {
    let mut done: Vec<String> = Vec::new();
    for text in &job.items {
        if text.trim().is_empty() {
            done.push(String::new());
            continue;
        }
        let Ok(_permit) = st.ai.upstream.acquire().await else {
            super::log_internal(PLAIN, "permit");
            return axum::Json(job.answer(done.iter().map(String::as_str), OTHER, MSG_INTERNAL)).into_response();
        };
        match st.ai.client.chat(up, &job.request(model, text)).await {
            Ok(r) => done.push(r.text),
            Err(e) => {
                let (code, msg) = upstream_failure(&e);
                return axum::Json(job.answer(done.iter().map(String::as_str), code, msg)).into_response();
            }
        }
    }
    axum::Json(job.answer(done.iter().map(String::as_str), 0, "")).into_response()
}

/// Streams the items one after the other; returns when everything is sent or the tablet has gone.
async fn run_stream(st: &AppState, job: &Job, up: &crate::ai::client::Upstream, model: &str, tx: &NdjsonTx) {
    let mut done: Vec<String> = Vec::new();
    let view =
        |done: &[String], current: Option<&str>| job.answer(done.iter().map(String::as_str).chain(current), 0, "");
    if job.items.is_empty() {
        tx.line(&view(&done, None));
        return;
    }
    // When the last line went out; lines for a finished item wait out `LINE_EVERY` (the next line
    // or the last one carries them).
    let mut sent: Option<Instant> = None;
    let n = job.items.len();
    for (i, text) in job.items.iter().enumerate() {
        let last = i + 1 == n;
        if text.trim().is_empty() {
            done.push(String::new());
            if last || due(sent) {
                if !tx.line(&view(&done, None)) {
                    return;
                }
                sent = Some(Instant::now());
            }
            continue;
        }
        // The permit wait and the call's headers can take long: keepalive lines go out meanwhile.
        let chat = job.request(model, text);
        let open = async {
            let permit = st.ai.upstream.acquire().await.ok()?;
            Some((permit, st.ai.client.chat_stream(up, &chat).await))
        };
        let mut open = pin!(open);
        let opened = loop {
            tokio::select! {
                () = tx.closed() => return,
                () = sleep_until(tx.next_keepalive()) => {
                    if !tx.line(&view(&done, Some(""))) { return; }
                }
                r = &mut open => break r,
            }
        };
        let Some((_permit, opened)) = opened else { return };
        let upstream = match opened {
            Ok(s) => s,
            Err(e) => {
                let (code, msg) = upstream_failure(&e);
                tx.line(&job.answer(done.iter().map(String::as_str), code, msg));
                return;
            }
        };
        let mut upstream = pin!(upstream);
        let mut current = String::new();
        // Whether a chunk is still unsent.
        let mut dirty = false;
        loop {
            let flush_at = sent.map_or_else(Instant::now, |t| t + LINE_EVERY);
            tokio::select! {
                () = tx.closed() => return,
                () = sleep_until(tx.next_keepalive()) => {
                    // Nothing new: the same cumulative line keeps the tablet's read timeout away.
                    if !tx.line(&view(&done, Some(&current))) { return; }
                }
                () = sleep_until(flush_at), if dirty => {
                    if !tx.line(&view(&done, Some(&current))) { return; }
                    sent = Some(Instant::now());
                    dirty = false;
                }
                next = upstream.next() => match next {
                    None => break,
                    Some(Ok(delta)) => {
                        current.push_str(&delta);
                        dirty = true;
                    }
                    Some(Err(e)) => {
                        let (code, msg) = upstream_failure(&e);
                        tx.line(&job.answer(done.iter().map(String::as_str), code, msg));
                        return;
                    }
                },
            }
        }
        done.push(current);
        if last || due(sent) {
            if !tx.line(&view(&done, None)) {
                return;
            }
            sent = Some(Instant::now());
        }
    }
}

/// Whether a line may go out now: none yet, or the last one is at least `LINE_EVERY` old.
fn due(sent: Option<Instant>) -> bool {
    sent.is_none_or(|t| t.elapsed() >= LINE_EVERY)
}
