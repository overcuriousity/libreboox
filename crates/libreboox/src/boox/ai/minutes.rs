//! Meeting minutes (R§7): `service/ai/meetings/options|minutes|queryMinutes`.
//!
//! `options` is a fixed list of three keys (the query parameter is ignored). `minutes` stores a
//! job (`JobKind::Minutes`) and answers its ticket; the job makes one vision call: the system
//! message is built from the selected keys' fragments and "Write in {lang}.", the user message is
//! the content plus the page images (own OSS store only, at most ten). `queryMinutes` maps the
//! job to the tablet's status: 0 waiting, 3 running, 1 done (result is markdown), 2 failed (result
//! empty, the job's sentence in the envelope's `message`), -1 unknown ticket. Not set up: `minutes` answers `100004`; the other two keep today's
//! answer.

use axum::extract::Request;
use axum::http::Method;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{MSG_NO_ANSWER, MSG_NOT_SET_UP, images, limit, ok, read_json, route, today};
use crate::ai::client::{ChatRequest, Content, Message, Part, Role};
use crate::ai::jobs::{self, FailKind, JobError, JobKind, JobStatus};
use crate::ai::upstream;
use crate::app::AppState;
use crate::settings::Feature;

const NO_INPUT: &str = "There is no text or page to write minutes from.";
const BASE: &str = "You write meeting minutes from the notes the user shares (text and photos or scans of handwritten pages). Reply in Markdown.";

/// The options the tablet shows: key, label, whether it is enabled and preselected.
const OPTIONS: &[(&str, &str, bool)] =
    &[("summary", "Summary", true), ("todos", "To-dos", true), ("decisions", "Decisions", false)];

/// The instruction a selected key adds to the system message.
fn fragment(key: &str) -> Option<&'static str> {
    match key {
        "summary" => Some("Start with a short summary of the meeting."),
        "todos" => Some("List the To-dos: who does what, and by when if it is named."),
        "decisions" => Some("List the Decisions that were made."),
        _ => None,
    }
}

/// `MinutesInputBean`; the fields libreboox does not use are not read.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MinutesIn {
    content: Option<String>,
    images: Vec<Value>,
    lang: Option<String>,
    prompts: Vec<String>,
}

/// The system message for the selected `keys` (unknown keys are ignored; none selected: summary).
pub(crate) fn system(keys: &[String], lang: &str) -> String {
    let mut frags: Vec<&str> = keys.iter().filter_map(|k| fragment(k)).collect();
    if frags.is_empty() {
        frags.push("Start with a short summary of the meeting.");
    }
    let mut out = format!("{BASE} {}", frags.join(" "));
    let lang = lang.trim();
    if !lang.is_empty() {
        out.push_str(&format!(" Write in {lang}."));
    }
    out
}

fn status(ticket: &str, status: i64, result: &str) -> Response {
    ok(json!({"ticket": ticket, "status": status, "result": result}))
}

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let Some((pattern, _)) = route(req.method(), key) else {
        return today(st, req.method(), req.uri().path()).await;
    };
    // `ROUTES` holds the pattern as a `'static` string, which `read_json` needs as its route.
    let set_up = matches!(upstream(st, Feature::Minutes).await, Ok(Some(_)));
    match (req.method(), pattern) {
        (&Method::GET, "/service/ai/meetings/options") if set_up => {
            let list: Vec<Value> = OPTIONS
                .iter()
                .map(|(k, d, sel)| json!({"key": k, "desc": d, "enable": true, "selected": sel}))
                .collect();
            ok(Value::Array(list))
        }
        (&Method::GET, "/service/ai/meetings/queryMinutes") if set_up => query(st, ticket(&req)).await,
        (&Method::POST, "/service/ai/meetings/minutes") => {
            if !set_up {
                return super::not_set_up();
            }
            create(st, pattern, req).await
        }
        _ => today(st, req.method(), req.uri().path()).await,
    }
}

/// The `ticket` query parameter ("" when absent).
fn ticket(req: &Request) -> String {
    req.uri()
        .query()
        .and_then(|q| {
            url::form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "ticket").map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default()
}

async fn query(st: &AppState, ticket: String) -> Response {
    let ticket = ticket.as_str();
    let job = match st.store.ai_job(ticket).await {
        Ok(j) => j.filter(|j| j.kind == JobKind::Minutes),
        Err(e) => return super::internal("/service/ai/meetings/queryMinutes", super::error_kind(&e)),
    };
    let Some(job) = job else {
        return status(ticket, -1, "");
    };
    match job.status {
        JobStatus::Waiting => status(ticket, 0, ""),
        JobStatus::Running => status(ticket, 3, ""),
        JobStatus::Done => status(ticket, 1, job.result.as_ref().and_then(Value::as_str).unwrap_or("")),
        // The bean has no message field: the job's sentence goes in the envelope's.
        JobStatus::Failed => super::ok_with_message(
            json!({"ticket": ticket, "status": 2, "result": ""}),
            job.error.as_deref().unwrap_or(""),
        ),
    }
}

async fn create(st: &AppState, pattern: &'static str, req: Request) -> Response {
    let (_, input) = match read_json::<MinutesIn>(st, pattern, req, limit("minutes")).await {
        Ok(v) => v,
        Err(res) => return res,
    };
    let urls: Vec<String> = input.images.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
    let stored = json!({
        "content": input.content.unwrap_or_default(),
        "images": urls,
        "lang": input.lang.unwrap_or_default(),
        "prompts": input.prompts,
    });
    let id = match st.store.ai_job_create(JobKind::Minutes, &stored).await {
        Ok(id) => id,
        Err(e) => return super::internal(pattern, super::error_kind(&e)),
    };
    let work = run(st.clone(), stored);
    jobs::spawn(st, id.clone(), work);
    status(&id, 0, "")
}

/// The job: one vision call; its text, or its error.
async fn run(st: AppState, input: Value) -> Result<Value, JobError> {
    let text = |k: &str| input[k].as_str().unwrap_or("").to_owned();
    let content = text("content");
    let urls: Vec<String> =
        input["images"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect();
    let keys: Vec<String> =
        input["prompts"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect();
    let pages = images(&st, &urls).await;
    if pages.is_empty() && content.trim().is_empty() {
        return Err(JobError::other(NO_INPUT));
    }
    let (up, model) = match upstream(&st, Feature::Minutes).await {
        Ok(Some(u)) => u,
        Ok(None) => return Err(JobError::new(FailKind::NotSetUp, MSG_NOT_SET_UP)),
        Err(e) => {
            super::log_internal("/service/ai/meetings/minutes", super::error_kind(&e));
            return Err(JobError::other(super::MSG_INTERNAL));
        }
    };
    let mut parts = Vec::new();
    if !content.trim().is_empty() {
        parts.push(Part::Text(content));
    }
    parts.extend(pages);
    let req = ChatRequest {
        model,
        messages: vec![
            Message { role: Role::System, content: Content::Text(system(&keys, &text("lang"))) },
            Message { role: Role::User, content: Content::Parts(parts) },
        ],
        max_tokens: None,
    };
    let Ok(_permit) = st.ai.upstream.acquire().await else {
        return Err(JobError::new(FailKind::Upstream, MSG_NO_ANSWER));
    };
    match st.ai.client.chat(&up, &req).await {
        Ok(reply) => Ok(Value::String(reply.text)),
        Err(e) => Err(super::upstream_job_error(&e)),
    }
}
