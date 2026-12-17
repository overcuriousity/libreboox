//! An in-process stand-in for the Sync Gateway admin API, for tests only. It answers just the calls
//! `gateway::Client` makes and can be told to fail. Shared by the unit tests in `gateway.rs` and the
//! integration tests (included there with `#[path]`), so it uses no crate-internal items.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::{Value, json};

pub const MARKER_SYNC: &str = "function(doc,oldDoc){ // libreboox-native-v1\nchannel(doc.user);}";

#[derive(Default)]
pub struct FakeState {
    /// Every admin call answers `503` while set.
    pub fail: bool,
    /// The database's sync function, as `GET /{db}/_config` reports it.
    pub sync: String,
    /// Users by name, the last `PUT` body each.
    pub users: BTreeMap<String, Value>,
    /// Live sessions: id -> user name.
    pub sessions: BTreeMap<String, String>,
    /// `METHOD /path` of every call, in order.
    pub calls: Vec<String>,
    /// The cookie name `POST /_session` answers with.
    pub cookie_name: Option<String>,
    /// Documents by id, each with its `_id` and `_rev` (`<n>-fake`).
    pub docs: BTreeMap<String, Value>,
    /// The sequence of each document's last write (`_changes`).
    pub seqs: BTreeMap<String, u64>,
    /// `_bulk_docs` answers `503` once, after this many calls have succeeded (`None`: never).
    pub fail_after_imports: Option<usize>,
    /// How many `_bulk_docs` calls still fail once the threshold is reached.
    pub fail_times: usize,
    /// Every `_bulk_docs` call waits this many milliseconds first.
    pub import_delay_ms: u64,
    imports: usize,
    next: u64,
    seq: u64,
}

#[derive(Clone)]
pub struct FakeGateway {
    /// `http://127.0.0.1:<port>`
    pub url: String,
    pub db: String,
    pub state: Arc<Mutex<FakeState>>,
}

type St = State<(String, Arc<Mutex<FakeState>>)>;

impl FakeGateway {
    /// Starts the fake on `127.0.0.1:0` for database `db`, with a sync function carrying the marker.
    pub async fn start(db: &str) -> Self {
        let state = Arc::new(Mutex::new(FakeState { sync: MARKER_SYNC.into(), ..FakeState::default() }));
        let app = Router::new()
            .route("/", get(root))
            .route("/{db}/_config", get(config))
            .route("/{db}/_user/{name}", get(get_user).put(put_user).delete(delete_user))
            .route("/{db}/_user/{name}/_session", delete(delete_user_sessions))
            .route("/{db}/_session", post(create_session))
            .route("/{db}/_session/{id}", delete(delete_session))
            .route("/{db}/_changes", get(changes))
            .route("/{db}/_bulk_docs", post(bulk_docs))
            .route("/{db}/_purge", post(purge))
            .route("/{db}/{id}", get(get_doc).put(put_doc))
            .with_state((db.to_owned(), state.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { url, db: db.to_owned(), state }
    }

    pub fn set_fail(&self, fail: bool) {
        self.state.lock().unwrap().fail = fail;
    }

    pub fn user(&self, name: &str) -> Option<Value> {
        self.state.lock().unwrap().users.get(name).cloned()
    }

    pub fn sessions_of(&self, name: &str) -> Vec<String> {
        self.state.lock().unwrap().sessions.iter().filter(|(_, u)| *u == name).map(|(id, _)| id.clone()).collect()
    }

    pub fn doc(&self, id: &str) -> Option<Value> {
        self.state.lock().unwrap().docs.get(id).cloned()
    }

    /// Stores `doc` as document `id` directly (no size limit, no `_rev` check), as the next change.
    pub fn put_raw(&self, id: &str, mut doc: Value) {
        let mut s = self.state.lock().unwrap();
        let rev = format!("{}-fake", s.docs.get(id).map_or(0, |_| 1) + 1);
        if let Some(o) = doc.as_object_mut() {
            o.insert("_id".into(), json!(id));
            o.insert("_rev".into(), json!(rev));
        }
        s.docs.insert(id.to_owned(), doc);
        s.seq += 1;
        let seq = s.seq;
        s.seqs.insert(id.to_owned(), seq);
    }

    /// Answers `503` to `_bulk_docs` after `n` successful calls.
    pub fn fail_imports_after(&self, n: usize) {
        self.fail_imports_after_times(n, 1);
    }

    pub fn delay_imports(&self, ms: u64) {
        self.state.lock().unwrap().import_delay_ms = ms;
    }

    /// Answers `503` to `times` `_bulk_docs` calls after `n` successful ones.
    pub fn fail_imports_after_times(&self, n: usize, times: usize) {
        let mut s = self.state.lock().unwrap();
        s.fail_after_imports = Some(n);
        s.fail_times = times;
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }
}

/// Records the call; `Some(response)` when the fake must answer with an error instead.
fn enter(st: &(String, Arc<Mutex<FakeState>>), db: &str, call: String) -> Option<Response> {
    let mut s = st.1.lock().unwrap();
    s.calls.push(call);
    if s.fail {
        return Some((StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "fake failure"}))).into_response());
    }
    if db != st.0 {
        return Some((StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response());
    }
    None
}

async fn root(State(st): St) -> Response {
    let mut s = st.1.lock().unwrap();
    s.calls.push("GET /".into());
    if s.fail {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    Json(json!({"couchdb": "Welcome", "vendor": {"name": "Couchbase Sync Gateway"}})).into_response()
}

async fn config(State(st): St, Path(db): Path<String>) -> Response {
    if let Some(r) = enter(&st, &db, format!("GET /{db}/_config")) {
        return r;
    }
    let sync = st.1.lock().unwrap().sync.clone();
    Json(json!({"name": db, "bucket": db, "sync": sync})).into_response()
}

async fn get_user(State(st): St, Path((db, name)): Path<(String, String)>) -> Response {
    if let Some(r) = enter(&st, &db, format!("GET /{db}/_user/{name}")) {
        return r;
    }
    match st.1.lock().unwrap().users.get(&name) {
        Some(u) => {
            let mut u = u.clone();
            if let Some(o) = u.as_object_mut() {
                o.remove("password");
            }
            Json(u).into_response()
        }
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response(),
    }
}

async fn put_user(State(st): St, Path((db, name)): Path<(String, String)>, Json(body): Json<Value>) -> Response {
    if let Some(r) = enter(&st, &db, format!("PUT /{db}/_user/{name}")) {
        return r;
    }
    let mut s = st.1.lock().unwrap();
    let mut body = body;
    if let (Some(old), Some(o)) = (s.users.get(&name), body.as_object_mut())
        && !o.contains_key("password")
        && let Some(p) = old.get("password")
    {
        o.insert("password".into(), p.clone());
    }
    let created = s.users.insert(name, body).is_none();
    if created { StatusCode::CREATED } else { StatusCode::OK }.into_response()
}

async fn delete_user(State(st): St, Path((db, name)): Path<(String, String)>) -> Response {
    if let Some(r) = enter(&st, &db, format!("DELETE /{db}/_user/{name}")) {
        return r;
    }
    let mut s = st.1.lock().unwrap();
    if s.users.remove(&name).is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response();
    }
    s.sessions.retain(|_, u| *u != name);
    StatusCode::OK.into_response()
}

async fn create_session(State(st): St, Path(db): Path<String>, Json(body): Json<Value>) -> Response {
    if let Some(r) = enter(&st, &db, format!("POST /{db}/_session")) {
        return r;
    }
    let mut s = st.1.lock().unwrap();
    let name = body["name"].as_str().unwrap_or_default().to_owned();
    if !s.users.contains_key(&name) {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response();
    }
    let ttl = body["ttl"].as_i64().unwrap_or(86_400);
    s.next += 1;
    let id = format!("{:040x}", s.next);
    s.sessions.insert(id.clone(), name);
    let expires = time::OffsetDateTime::now_utc() + time::Duration::seconds(ttl);
    let expires = expires.format(&time::format_description::well_known::Rfc3339).unwrap();
    let cookie = s.cookie_name.clone().unwrap_or_else(|| "SyncGatewaySession".into());
    Json(json!({"session_id": id, "expires": expires, "cookie_name": cookie})).into_response()
}

async fn delete_session(State(st): St, Path((db, id)): Path<(String, String)>) -> Response {
    if let Some(r) = enter(&st, &db, format!("DELETE /{db}/_session/{id}")) {
        return r;
    }
    match st.1.lock().unwrap().sessions.remove(&id) {
        Some(_) => StatusCode::OK.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn delete_user_sessions(State(st): St, Path((db, name)): Path<(String, String)>) -> Response {
    if let Some(r) = enter(&st, &db, format!("DELETE /{db}/_user/{name}/_session")) {
        return r;
    }
    let mut s = st.1.lock().unwrap();
    if !s.users.contains_key(&name) {
        return StatusCode::NOT_FOUND.into_response();
    }
    s.sessions.retain(|_, u| *u != name);
    StatusCode::OK.into_response()
}

async fn get_doc(
    State(st): St,
    Path((db, id)): Path<(String, String)>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let mut query: Vec<_> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
    query.sort();
    let call = if query.is_empty() { format!("GET /{db}/{id}") } else { format!("GET /{db}/{id}?{}", query.join("&")) };
    if let Some(r) = enter(&st, &db, call) {
        return r;
    }
    if let Some(rev) = q.get("rev") {
        // An export: the stored revision, deleted or not, with its history as stored (or just itself).
        return match st.1.lock().unwrap().docs.get(&id) {
            Some(d) if d["_rev"].as_str() == Some(rev) => {
                let mut d = d.clone();
                if q.get("revs").map(String::as_str) == Some("true")
                    && let Some(o) = d.as_object_mut()
                {
                    let start = rev.split('-').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(1);
                    let hash = rev.split_once('-').map_or(rev.as_str(), |(_, h)| h);
                    o.entry("_revisions").or_insert_with(|| json!({"start": start, "ids": [hash]}));
                }
                Json(d).into_response()
            }
            _ => (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response(),
        };
    }
    match st.1.lock().unwrap().docs.get(&id) {
        // As Sync Gateway: a deleted document answers 404 (only the changes feed shows it).
        Some(d) if d["_deleted"].as_bool() != Some(true) => Json(d.clone()).into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response(),
    }
}

/// As Sync Gateway: a new document must come without `_rev`, an update with the current one;
/// anything else is `409`.
async fn put_doc(State(st): St, Path((db, id)): Path<(String, String)>, Json(body): Json<Value>) -> Response {
    if let Some(r) = enter(&st, &db, format!("PUT /{db}/{id}")) {
        return r;
    }
    let mut s = st.1.lock().unwrap();
    let current = s.docs.get(&id).and_then(|d| d["_rev"].as_str().map(str::to_owned));
    if body["_rev"].as_str().map(str::to_owned) != current {
        return (StatusCode::CONFLICT, Json(json!({"error": "conflict"}))).into_response();
    }
    let n = current.and_then(|r| r.split('-').next()?.parse::<u64>().ok()).unwrap_or(0) + 1;
    let rev = format!("{n}-fake");
    let mut doc = body;
    if let Some(o) = doc.as_object_mut() {
        o.insert("_id".into(), json!(id));
        o.insert("_rev".into(), json!(rev));
    }
    s.docs.insert(id.clone(), doc);
    s.seq += 1;
    let seq = s.seq;
    s.seqs.insert(id.clone(), seq);
    (StatusCode::CREATED, Json(json!({"id": id, "ok": true, "rev": rev}))).into_response()
}

/// `POST /{db}/_bulk_docs` with `new_edits: false`: stores each document as given (`_id`, `_rev`,
/// `_revisions`, `_attachments` kept); one without `_id` or `_rev` is reported as an error entry.
async fn bulk_docs(State(st): St, Path(db): Path<String>, Json(body): Json<Value>) -> Response {
    if let Some(r) = enter(&st, &db, format!("POST /{db}/_bulk_docs")) {
        return r;
    }
    let delay = st.1.lock().unwrap().import_delay_ms;
    if delay > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    let mut s = st.1.lock().unwrap();
    if s.fail_after_imports.is_some_and(|n| s.imports >= n) {
        s.fail_times = s.fail_times.saturating_sub(1);
        if s.fail_times == 0 {
            s.fail_after_imports = None;
        }
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "fake failure"}))).into_response();
    }
    if body["new_edits"] != json!(false) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad_request"}))).into_response();
    }
    s.imports += 1;
    let mut out = Vec::new();
    for doc in body["docs"].as_array().cloned().unwrap_or_default() {
        let (Some(id), Some(rev)) = (doc["_id"].as_str().map(str::to_owned), doc["_rev"].as_str().map(str::to_owned))
        else {
            out.push(json!({"id": doc["_id"], "error": "bad_request", "reason": "missing _id or _rev", "status": 400}));
            continue;
        };
        s.docs.insert(id.clone(), doc);
        s.seq += 1;
        let seq = s.seq;
        s.seqs.insert(id.clone(), seq);
        out.push(json!({"id": id, "rev": rev}));
    }
    Json(out).into_response()
}

/// `POST /{db}/_purge` with `{"<id>": ["*"]}`: removes the documents; answers those that existed.
async fn purge(State(st): St, Path(db): Path<String>, Json(body): Json<Value>) -> Response {
    if let Some(r) = enter(&st, &db, format!("POST /{db}/_purge")) {
        return r;
    }
    let mut s = st.1.lock().unwrap();
    let mut purged = serde_json::Map::new();
    for id in body.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        if s.docs.remove(&id).is_some() {
            s.seqs.remove(&id);
            purged.insert(id, json!(["*"]));
        }
    }
    Json(json!({"purged": purged})).into_response()
}

/// `GET /{db}/_changes?filter=sync_gateway/bychannel&channels=<c>&include_docs=true&since=&limit=`:
/// the documents whose `dbId` or `user` is the channel, written after `since`, in sequence order.
/// Sequences are numbers; `last_seq` is the last one answered, else `since` (0 when empty).
async fn changes(
    State(st): St,
    Path(db): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let mut query: Vec<_> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
    query.sort();
    if let Some(r) = enter(&st, &db, format!("GET /{db}/_changes?{}", query.join("&"))) {
        return r;
    }
    if !q.contains_key("filter") {
        return all_changes(&st, &q);
    }
    if q.get("filter").map(String::as_str) != Some("sync_gateway/bychannel") {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad_request"}))).into_response();
    }
    let channel = q.get("channels").cloned().unwrap_or_default();
    let since = q.get("since").cloned().unwrap_or_default();
    let Ok(from) = (if since.is_empty() { Ok(0) } else { since.parse::<u64>() }) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad_request"}))).into_response();
    };
    let limit = q.get("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(usize::MAX);
    let docs = q.get("include_docs").map(String::as_str) == Some("true");
    let s = st.1.lock().unwrap();
    let mut rows: Vec<(u64, &String)> = s.seqs.iter().map(|(id, n)| (*n, id)).filter(|(n, _)| *n > from).collect();
    rows.sort();
    let mut results = Vec::new();
    let mut last = from;
    for (n, id) in rows {
        let doc = &s.docs[id];
        if doc["dbId"] != json!(channel) && doc["user"] != json!(channel) {
            continue;
        }
        if results.len() >= limit {
            break;
        }
        let mut r = json!({"seq": n, "id": id, "changes": [{"rev": doc["_rev"]}]});
        if docs {
            r["doc"] = doc.clone();
        }
        results.push(r);
        last = n;
    }
    Json(json!({"results": results, "last_seq": last})).into_response()
}

/// The unfiltered feed (`style=all_docs&active_only=false`): every document, deleted ones flagged,
/// after `since`, at most `limit`; `last_seq` as in the filtered feed. Without `style` and
/// `active_only` it is a bad request, so a caller that forgets them is noticed.
fn all_changes(st: &(String, Arc<Mutex<FakeState>>), q: &std::collections::HashMap<String, String>) -> Response {
    if q.get("style").map(String::as_str) != Some("all_docs")
        || q.get("active_only").map(String::as_str) != Some("false")
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad_request"}))).into_response();
    }
    let since = q.get("since").cloned().unwrap_or_default();
    let Ok(from) = (if since.is_empty() { Ok(0) } else { since.parse::<u64>() }) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad_request"}))).into_response();
    };
    let limit = q.get("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(usize::MAX);
    let s = st.1.lock().unwrap();
    let mut rows: Vec<(u64, &String)> = s.seqs.iter().map(|(id, n)| (*n, id)).filter(|(n, _)| *n > from).collect();
    rows.sort();
    let mut results = Vec::new();
    let mut last = from;
    for (n, id) in rows.into_iter().take(limit) {
        let doc = &s.docs[id];
        let mut r = json!({"seq": n, "id": id, "changes": [{"rev": doc["_rev"]}]});
        if doc["_deleted"].as_bool() == Some(true) {
            r["deleted"] = json!(true);
        }
        results.push(r);
        last = n;
    }
    Json(json!({"results": results, "last_seq": last})).into_response()
}
