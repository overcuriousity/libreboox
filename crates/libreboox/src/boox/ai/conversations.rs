//! Conversation storage (R§4): `service/ai/conversation[/{id}[/record|/interrupt|/record/{id}]]` and `GET users/anonymousId`.
//!
//! Pure storage over [`super::store`], served with or without an AI endpoint. Answers are the AI
//! envelope ([`super::ok`]); `PUT`, `DELETE` and `interrupt` carry the text `"ok"` as `data` (R§4
//! says "String"; the text itself is a guess). Lists are `ResultData`: `count` is every match (a
//! guess), `recordId` is a cursor meaning "older than that one" (inferred), `pageSize` defaults to
//! 20 and is at most 100, `query` matches the conversation's name or the record's content (a
//! plain "contains"; only ASCII letters are case-folded, as SQLite's `lower()` does for names).
//!
//! `interrupt` cancels the stream registered for the conversation ([`crate::ai::AiState::interrupt`]);
//! the stream's own handler ends it and stores status 5.

use axum::extract::Request;
use axum::http::Method;
use axum::response::Response;
use serde_json::{Value, json};

use super::store::ConversationIn;
use super::{limit, ok, read_json, route, segment, today};
use crate::app::AppState;

/// The page size when the tablet sends none (or junk).
const PAGE_DEFAULT: i64 = 20;
/// The largest page.
const PAGE_MAX: i64 = 100;
/// Records read from the store per step while a `query` scans a conversation.
const SCAN_STEP: i64 = 1000;

/// What a list call asks for: `recordId`, `pageSize`, `query`.
struct ListQuery {
    cursor: Option<String>,
    size: i64,
    query: String,
}

impl ListQuery {
    fn of(req: &Request) -> Self {
        let mut q = Self { cursor: None, size: PAGE_DEFAULT, query: String::new() };
        for (k, v) in url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes()) {
            match &*k {
                "recordId" if !v.is_empty() => q.cursor = Some(v.into_owned()),
                "pageSize" => {
                    if let Ok(n) = v.trim().parse::<i64>() {
                        q.size = n.clamp(1, PAGE_MAX);
                    }
                }
                "query" => q.query = v.into_owned(),
                _ => {}
            }
        }
        q
    }
}

fn list(count: i64, list: Vec<Value>) -> Response {
    ok(json!({"count": count, "list": list}))
}

fn storage_failed(pattern: &str, e: &crate::error::Error) -> Response {
    super::internal(pattern, super::error_kind(e))
}

/// Records of `id` newest first after the cursor, the ones whose content contains `query`
/// (everything when it is empty), and how many records match in the whole conversation.
async fn records(st: &AppState, id: &str, q: &ListQuery) -> Result<(i64, Vec<Value>), crate::error::Error> {
    if q.query.is_empty() {
        return st.store.ai_records(id, q.cursor.as_deref(), q.size).await;
    }
    // The store has no content filter: walk the conversation newest first, count the matches and
    // keep only one page of them. Two candidate pages are kept (after the cursor record, and from
    // the newest) because only the end of the walk says whether the cursor is a record of it.
    let needle = q.query.to_ascii_lowercase();
    let size = q.size as usize;
    let (mut count, mut seen_cursor) = (0i64, q.cursor.is_none());
    let (mut after, mut from_newest): (Vec<Value>, Vec<Value>) = (Vec::new(), Vec::new());
    let mut before: Option<String> = None;
    loop {
        let (_, page) = st.store.ai_records(id, before.as_deref(), SCAN_STEP).await?;
        let Some(last) = page.last().and_then(|r| r["uniqueId"].as_str()).map(str::to_owned) else {
            break;
        };
        let full = page.len() as i64 == SCAN_STEP;
        for r in page {
            let is_cursor = q.cursor.as_deref() == r["uniqueId"].as_str();
            if r["content"].as_str().is_some_and(|c| c.to_ascii_lowercase().contains(&needle)) {
                count += 1;
                if from_newest.len() < size {
                    from_newest.push(r.clone());
                }
                if seen_cursor && after.len() < size {
                    after.push(r);
                }
            }
            seen_cursor |= is_cursor;
        }
        if !full {
            break;
        }
        before = Some(last);
    }
    // A cursor that is not one of this conversation's records starts from the newest.
    let cursor_found = q.cursor.is_none() || seen_cursor;
    Ok((count, if cursor_found { after } else { from_newest }))
}

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let Some((pattern, _)) = route(req.method(), key) else {
        return today(st, req.method(), req.uri().path()).await;
    };
    let method = req.method().clone();
    match (method, pattern) {
        (Method::GET, "/users/anonymousId") => ok(json!({"anonymousId": st.store.uid()})),
        (Method::POST, "/service/ai/conversation") => {
            let c: ConversationIn = match read_json(st, pattern, req, limit("conversations")).await {
                Ok((_, c)) => c,
                Err(res) => return res,
            };
            match st.store.ai_conversation_put(None, &c).await {
                Ok(m) => ok(m),
                Err(e) => storage_failed(pattern, &e),
            }
        }
        (Method::PUT, "/service/ai/conversation/{id}") => {
            let Some(id) = segment(key, 3) else { return today(st, req.method(), req.uri().path()).await };
            let c: ConversationIn = match read_json(st, pattern, req, limit("conversations")).await {
                Ok((_, c)) => c,
                Err(res) => return res,
            };
            match st.store.ai_conversation_put(Some(&id), &c).await {
                Ok(_) => ok(json!("ok")),
                Err(e) => storage_failed(pattern, &e),
            }
        }
        (Method::GET, "/service/ai/conversation") => {
            let q = ListQuery::of(&req);
            match st.store.ai_conversations(q.cursor.as_deref(), q.size, &q.query).await {
                Ok((n, rows)) => list(n, rows),
                Err(e) => storage_failed(pattern, &e),
            }
        }
        (Method::DELETE, "/service/ai/conversation") => match st.store.ai_conversation_delete(None).await {
            Ok(()) => ok(json!("ok")),
            Err(e) => storage_failed(pattern, &e),
        },
        (Method::DELETE, "/service/ai/conversation/{id}") => {
            let Some(id) = segment(key, 3) else { return today(st, req.method(), req.uri().path()).await };
            match st.store.ai_conversation_delete(Some(&id)).await {
                Ok(()) => ok(json!("ok")),
                Err(e) => storage_failed(pattern, &e),
            }
        }
        (Method::GET, "/service/ai/conversation/{id}/record") => {
            let Some(id) = segment(key, 3) else { return today(st, req.method(), req.uri().path()).await };
            match records(st, &id, &ListQuery::of(&req)).await {
                Ok((n, rows)) => list(n, rows),
                Err(e) => storage_failed(pattern, &e),
            }
        }
        (Method::POST, "/service/ai/conversation/{id}/interrupt") => {
            let Some(id) = segment(key, 3) else { return today(st, req.method(), req.uri().path()).await };
            st.ai.interrupt(&id);
            ok(json!("ok"))
        }
        (Method::DELETE, "/service/ai/conversation/{id}/record/{id}") => {
            let (Some(cid), Some(rid)) = (segment(key, 3), segment(key, 5)) else {
                return today(st, req.method(), req.uri().path()).await;
            };
            match st.store.ai_record_delete(&cid, &rid).await {
                Ok(()) => ok(json!("ok")),
                Err(e) => storage_failed(pattern, &e),
            }
        }
        _ => today(st, req.method(), req.uri().path()).await,
    }
}
