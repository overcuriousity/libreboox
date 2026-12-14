//! Book summary (R§6): `bookparse/*` and the upload `POST /compatible-mode/v1/files`.
//!
//! The tablet learns the upload address and key from the `aliyunAI` document
//! (`ai::cloud_config`), uploads the book with `Authorization: <files key>` (raw, no bearer; the
//! only check on that route), then starts a summary (`bookparse/async`) and polls its record.
//! Before uploading it asks `bookparse/query?md5=`, so a book is uploaded once per 7 days.
//!
//! - Upload: multipart `purpose` + `file`, streamed to `<data_dir>/ai-files/<hex>` (through
//!   `tmp-<hex>`) while its MD5 is computed, capped at `limit("files")` chunk by chunk; one
//!   `ai_file` row; the OpenAI-files answer (not enveloped).
//! - Job: the text ([`crate::ai::extract`]); up to [`CHUNK_CHARS`] characters → one call; longer
//!   → one call per chunk, then one call over the chunk summaries; more than [`CHUNKS_MAX`]
//!   chunks fails. The last call asks for one JSON object in the tablet's language; the answer is
//!   read leniently (code fences stripped; unreadable → the whole answer is the summary).
//! - Record `status`: 0 waiting or running, 1 done, 2 failed (`errorCode` from the job's
//!   [`FailKind`]: 100004, 100008 or -1; the sentence in `errorMessage` and `message`).
//!
//! Not set up (no summary model): `bookparse/async` answers `not_set_up()`, every other route
//! here answers as before (`today`). Nothing logs a key, a file name, the text or an answer.

use axum::extract::multipart::{Field, MultipartRejection};
use axum::extract::{DefaultBodyLimit, Multipart, Request};
use axum::handler::Handler;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use md5::{Digest, Md5};
use oc_kit::OcError;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::{CapError, CapFlag, FILES, MSG_NOT_SET_UP, OTHER, fail, limit, ok, read_json};
use crate::ai::capture::{self, Dir, Entry};
use crate::ai::client::{ChatRequest, Content, Message, Role, Usage};
use crate::ai::jobs::{self, FailKind, JobError, JobKind, JobStatus, files_dir, new_id};
use crate::ai::{cloud_config, extract, prompt};
use crate::app::AppState;
use crate::error::Error;
use crate::settings::Feature;
use crate::store::Store;

/// One upstream call takes at most this many characters of the book.
pub const CHUNK_CHARS: usize = 48_000;
/// A book of more chunks than this is not summarised (each chunk is one upstream call).
pub const CHUNKS_MAX: usize = 40;
/// What the quota beans report: no limit.
const QUOTA: i64 = 999_999;
const TOO_LONG: &str = "This book is too long to summarise.";
const NOT_STORED: &str = "This book is no longer on libreboox. Upload it again.";
const NO_RECORD: &str = "There is no such summary.";
/// The job read a file that is gone or broken.
const UNREADABLE: &str = "This file could not be read.";

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let Some((pattern, _)) = super::route(req.method(), key) else {
        return super::today(st, req.method(), req.uri().path()).await;
    };
    if crate::ai::upstream(st, Feature::Summary).await.ok().flatten().is_none() {
        if pattern == "/bookparse/async" {
            return super::not_set_up();
        }
        return super::today(st, req.method(), req.uri().path()).await;
    }
    match pattern {
        FILES => upload(st, req).await,
        "/bookparse/usageInfo" => ok(usage_info(st)),
        "/bookparse/activate" => ok(json!("ok")),
        "/bookparse/query" => query(st, &query_params(&req)).await.unwrap_or_else(|e| internal(pattern, &e)),
        "/bookparse/log" => log(st, &query_params(&req)).await.unwrap_or_else(|e| internal(pattern, &e)),
        "/bookparse/record/{id}" => record(st, key).await.unwrap_or_else(|e| internal(pattern, &e)),
        "/bookparse/async" => start(st, req).await,
        _ => super::today(st, req.method(), req.uri().path()).await,
    }
}

fn internal(route: &str, e: &Error) -> Response {
    super::internal(route, super::error_kind(e))
}

/// A failure inside libreboox during the upload: `500`, OpenAI-style (the upload's protocol).
fn upload_internal(e: &Error) -> Response {
    super::log_internal(FILES, super::error_kind(e));
    let body = json!({"error": {"message": super::MSG_INTERNAL}});
    (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(body)).into_response()
}

fn query_params(req: &Request) -> Vec<(String, String)> {
    url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes()).into_owned().collect()
}

fn param<'a>(q: &'a [(String, String)], name: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn usage_info(st: &AppState) -> Value {
    let now = st.store.now().saturating_mul(1000);
    json!({
        "totalQuota": QUOTA,
        "remainingQuota": QUOTA,
        "resetInterval": 0,
        "activeTime": now,
        "expirationTime": now.saturating_add(10 * 365 * 86_400 * 1000),
        "refreshTime": now,
        "accountLimitExceeded": false,
    })
}

/// A stored upload (`ai_file`).
#[derive(Debug, Clone)]
pub struct StoredFile {
    pub id: String,
    pub name: String,
    pub size: i64,
    pub md5: String,
    /// The file under `ai-files/`.
    pub file: String,
    pub created_at: i64,
}

impl Store {
    pub async fn ai_file_add(&self, f: &StoredFile) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO ai_file (id, name, size, md5, file, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            f.id,
            f.name,
            f.size,
            f.md5,
            f.file,
            f.created_at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn ai_file(&self, id: &str) -> Result<Option<StoredFile>, Error> {
        let r = sqlx::query_as!(
            StoredFile,
            r#"SELECT id AS "id!", name AS "name!", size AS "size!", md5 AS "md5!", file AS "file!",
                      created_at AS "created_at!"
               FROM ai_file WHERE id = ?"#,
            id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(r)
    }

    /// Bytes all uploads take.
    pub async fn ai_files_bytes(&self) -> Result<u64, Error> {
        let n = sqlx::query_scalar!(r#"SELECT COALESCE(SUM(size), 0) AS "n!: i64" FROM ai_file"#)
            .fetch_one(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// The newest upload with this MD5 (lowercase hex).
    pub async fn ai_file_by_md5(&self, md5: &str) -> Result<Option<StoredFile>, Error> {
        let r = sqlx::query_as!(
            StoredFile,
            r#"SELECT id AS "id!", name AS "name!", size AS "size!", md5 AS "md5!", file AS "file!",
                      created_at AS "created_at!"
               FROM ai_file WHERE md5 = ? ORDER BY created_at DESC, rowid DESC LIMIT 1"#,
            md5
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(r)
    }

    /// The input of the newest book-summary job of the file `id`, if any.
    async fn ai_bookparse_input(&self, file_id: &str) -> Result<Option<Value>, Error> {
        let r = sqlx::query_scalar!(
            r#"SELECT input AS "input!" FROM ai_job
               WHERE kind = 'bookparse' AND json_extract(input, '$.fileId') = ?
               ORDER BY created_at DESC, rowid DESC LIMIT 1"#,
            file_id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(r.and_then(|s| serde_json::from_str(&s).ok()))
    }
}

/// The file name's extension, lower case (`""` if none).
fn extension(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

async fn query(st: &AppState, q: &[(String, String)]) -> Result<Response, Error> {
    let md5 = param(q, "md5").unwrap_or("").trim().to_ascii_lowercase();
    if md5.is_empty() {
        return Ok(ok(Value::Null));
    }
    let Some(f) = st.store.ai_file_by_md5(&md5).await? else {
        return Ok(ok(Value::Null));
    };
    let input = st.store.ai_bookparse_input(&f.id).await?.unwrap_or(Value::Null);
    let format = match input["format"].as_str() {
        Some(s) if !s.is_empty() => s.to_owned(),
        _ => extension(&f.name),
    };
    Ok(ok(json!({
        "fileId": f.id,
        "name": f.name,
        "format": format,
        "size": f.size,
        "docType": input.get("docType").cloned().unwrap_or(Value::Null),
        "status": 1,
    })))
}

/// `YYYY-MM-DD HH:MM:SS`, UTC.
fn utc(secs: i64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(secs) {
        Ok(t) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.year(),
            u8::from(t.month()),
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        ),
        Err(_) => String::new(),
    }
}

async fn log(st: &AppState, q: &[(String, String)]) -> Result<Response, Error> {
    let page = param(q, "page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let size = param(q, "pageSize").and_then(|v| v.parse().ok()).unwrap_or(20);
    let (count, jobs) = st.store.ai_jobs(JobKind::BookParse, page, size).await?;
    let rows: Vec<Value> = jobs
        .iter()
        .map(|j| {
            json!({
                "createdAt": utc(j.created_at),
                "docName": j.input["name"].as_str().unwrap_or(""),
                "docType": j.input.get("docType").cloned().unwrap_or(Value::Null),
                "remainingQuota": QUOTA,
            })
        })
        .collect();
    Ok(ok(json!({"count": count, "rows": rows, "usageInfo": usage_info(st)})))
}

/// `ReadingParseResultBean`. A failed job's sentence is its `errorMessage` and `message`, its
/// `errorCode` follows from its kind ([`super::job_error_code`]).
fn bean(id: &str, status: i64, content: &str, error: Option<(FailKind, &str)>, usage: &Value) -> Value {
    let usage = json!({
        "prompt_tokens": usage["prompt_tokens"].as_u64().unwrap_or(0),
        "completion_tokens": usage["completion_tokens"].as_u64().unwrap_or(0),
        "total_tokens": usage["total_tokens"].as_u64().unwrap_or(0),
    });
    json!({
        "recordId": id,
        "status": status,
        "content": content,
        "message": error.map_or("", |(_, m)| m),
        "errorCode": error.map_or(0, |(k, _)| super::job_error_code(k)),
        "errorMessage": error.map_or("", |(_, m)| m),
        "usage": usage,
    })
}

async fn record(st: &AppState, key: &str) -> Result<Response, Error> {
    let id = super::segment(key, 2).unwrap_or_default();
    let job = match st.store.ai_job(&id).await? {
        Some(j) if j.kind == JobKind::BookParse => j,
        _ => return Ok(fail(OTHER, NO_RECORD)),
    };
    let v = match job.status {
        JobStatus::Waiting | JobStatus::Running => bean(&job.id, 0, "", None, &Value::Null),
        JobStatus::Done => {
            let r = job.result.unwrap_or(Value::Null);
            bean(&job.id, 1, r["content"].as_str().unwrap_or(""), None, &r["usage"])
        }
        JobStatus::Failed => {
            let kind = job.error_kind.unwrap_or(FailKind::Other);
            bean(&job.id, 2, "", Some((kind, job.error.as_deref().unwrap_or(UNREADABLE))), &Value::Null)
        }
    };
    Ok(ok(v))
}

/// A JSON field as text: a string as is, a number written out, anything else empty.
fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

async fn start(st: &AppState, req: Request) -> Response {
    let (_, body) = match read_json::<Value>(st, "/bookparse/async", req, limit("bookparse")).await {
        Ok(v) => v,
        Err(res) => return res,
    };
    let file_id = text_of(&body["fileId"]);
    let file = match st.store.ai_file(&file_id).await {
        Ok(Some(f)) => f,
        Ok(None) => return fail(OTHER, NOT_STORED),
        Err(e) => return internal("/bookparse/async", &e),
    };
    let name = match text_of(&body["name"]) {
        n if n.is_empty() => file.name.clone(),
        n => n,
    };
    let format = match text_of(&body["format"]) {
        f if f.is_empty() => extension(&file.name),
        f => f,
    };
    let lang = text_of(&body["lang"]);
    let input = json!({
        "fileId": file.id,
        "name": name,
        "format": format,
        "size": body.get("size").cloned().unwrap_or(json!(file.size)),
        "lang": lang,
        "docType": body.get("docType").cloned().unwrap_or(Value::Null),
    });
    let id = match st.store.ai_job_create(JobKind::BookParse, &input).await {
        Ok(id) => id,
        Err(e) => return internal("/bookparse/async", &e),
    };
    let path = files_dir(st.store.data_dir()).join(&file.file);
    let work_st = st.clone();
    jobs::spawn(st, id.clone(), async move { summarise_file(&work_st, path, format, lang, name).await });
    ok(bean(&id, 0, "", None, &Value::Null))
}

// ---------------------------------------------------------------------------------------------
// Upload

fn invalid_key() -> Response {
    (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": {"message": "Invalid API key."}}))).into_response()
}

/// The upload, for capture: its headers (the writer removes the key's value) and size only.
async fn record_upload(st: &AppState, h: &HeaderMap) {
    let headers = h.iter().filter_map(|(n, v)| Some((n.as_str().to_owned(), v.to_str().ok()?.to_owned()))).collect();
    let content_type = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    let bytes = h.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.trim().parse().ok()).unwrap_or(0);
    let e = Entry {
        route: FILES,
        dir: Dir::FromTablet,
        status: None,
        headers,
        body: capture::Body::Omitted { bytes, content_type },
    };
    capture::record(st, e).await;
}

async fn upload(st: &AppState, req: Request) -> Response {
    record_upload(st, req.headers()).await;
    let presented = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    let presented = presented.strip_prefix("Bearer ").unwrap_or(presented);
    match cloud_config::key_matches(st, presented).await {
        Ok(true) => {}
        Ok(false) => return invalid_key(),
        Err(e) => return upload_internal(&e),
    }
    let room = match st.store.ai_files_bytes().await {
        Ok(used) => st.ai.books().files_max.saturating_sub(used),
        Err(e) => return upload_internal(&e),
    };
    if room == 0 {
        return no_room();
    }
    let (parts, body) = req.into_parts();
    let (body, flag) = super::capped(body, limit("files"));
    let req = Request::from_parts(parts, body);
    let st = st.clone();
    // The multipart reader's own 2 MiB default is off: `capped` holds the body to `limit("files")`.
    let receive = move |mp: Result<Multipart, MultipartRejection>| async move { receive(&st, mp, flag, room).await };
    receive.layer(DefaultBodyLimit::disable()).call(req, ()).await
}

/// A file being written: removed on drop unless kept.
struct Partial {
    path: std::path::PathBuf,
    keep: bool,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

struct Received {
    hex: String,
    tmp: Partial,
    name: String,
    size: u64,
    md5: String,
}

fn read_failed(flag: &CapFlag) -> Response {
    if flag.exceeded() { CapError::TooLarge(0).response() } else { CapError::Broken.response() }
}

/// The uploads' room ([`crate::ai::FILES_MAX`]) or the disk is full: `507`, OpenAI-style.
fn no_room() -> Response {
    let body = json!({"error": {"message": "libreboox has no room for more books."}});
    (StatusCode::INSUFFICIENT_STORAGE, axum::Json(body)).into_response()
}

/// Why a file part was not stored.
enum SaveError {
    /// The body broke off or passed its cap.
    Body,
    /// Over the uploads' room, or the disk is full.
    Full,
    /// Another disk error (its kind is logged).
    Disk(std::io::ErrorKind),
}

impl From<std::io::Error> for SaveError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => Self::Full,
            k => Self::Disk(k),
        }
    }
}

/// The last path segment of the tablet's file name, at most 255 characters, without control
/// characters.
fn clean_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    base.chars().filter(|c| !c.is_control()).take(255).collect()
}

/// Streams the part to a temporary file, at most `room` bytes.
async fn save(st: &AppState, mut field: Field<'_>, room: u64) -> Result<Received, SaveError> {
    let dir = files_dir(st.store.data_dir());
    tokio::fs::create_dir_all(&dir).await?;
    let hex = new_id();
    let tmp = Partial { path: dir.join(format!("tmp-{hex}")), keep: false };
    let mut out = {
        let mut o = tokio::fs::OpenOptions::new();
        o.write(true).create_new(true).mode(0o600);
        o.open(&tmp.path).await?
    };
    let name = clean_name(field.file_name().unwrap_or(""));
    let (mut md5, mut size) = (Md5::new(), 0u64);
    while let Some(chunk) = field.chunk().await.map_err(|_| SaveError::Body)? {
        md5.update(&chunk);
        size += chunk.len() as u64;
        if size > room {
            return Err(SaveError::Full);
        }
        out.write_all(&chunk).await?;
    }
    out.sync_all().await?;
    Ok(Received { hex, tmp, name, size, md5: hex::encode(md5.finalize()) })
}

async fn receive(st: &AppState, mp: Result<Multipart, MultipartRejection>, flag: CapFlag, room: u64) -> Response {
    let Ok(mut mp) = mp else {
        return CapError::Broken.response();
    };
    let mut got: Option<Received> = None;
    loop {
        match mp.next_field().await {
            Ok(Some(field)) if field.name() == Some("file") && got.is_none() => match save(st, field, room).await {
                Ok(r) => got = Some(r),
                Err(SaveError::Body) => return read_failed(&flag),
                Err(SaveError::Full) => return no_room(),
                Err(SaveError::Disk(kind)) => {
                    tracing::warn!(?kind, "book upload: cannot write the file");
                    return fail(OTHER, "libreboox could not store the file.");
                }
            },
            // `purpose` (always `file-extract`) and anything else: read past.
            Ok(Some(mut field)) => loop {
                match field.chunk().await {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return read_failed(&flag),
                }
            },
            Ok(None) => break,
            Err(_) => return read_failed(&flag),
        }
    }
    let Some(mut r) = got else {
        return CapError::Broken.response();
    };
    let dir = files_dir(st.store.data_dir());
    if let Err(e) = tokio::fs::rename(&r.tmp.path, dir.join(&r.hex)).await {
        tracing::warn!(kind = ?e.kind(), "book upload: cannot store the file");
        if matches!(SaveError::from(e), SaveError::Full) {
            return no_room();
        }
        return fail(OTHER, "libreboox could not store the file.");
    }
    r.tmp.keep = true;
    let id = format!("file-{}", r.hex);
    let f = StoredFile {
        id: id.clone(),
        name: r.name.clone(),
        size: i64::try_from(r.size).unwrap_or(i64::MAX),
        md5: r.md5,
        file: r.hex.clone(),
        created_at: st.store.now(),
    };
    if let Err(e) = st.store.ai_file_add(&f).await {
        let _ = tokio::fs::remove_file(dir.join(&r.hex)).await;
        return upload_internal(&e);
    }
    axum::Json(json!({
        "id": id,
        "object": "file",
        "bytes": r.size,
        "filename": r.name,
        "purpose": "file-extract",
        "status": "processed",
        "created_at": f.created_at,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------------------------
// Job

/// A part summary is at most this many tokens, so the reduce prompt stays bounded (40 parts).
pub const PART_TOKENS: u32 = 1024;
pub(crate) const PART_PROMPT: &str = "You summarise one part of a book. Write a concise summary of this part: its events, ideas and arguments in order, naming any chapter titles it contains.";
pub(crate) const BOOK_PROMPT: &str = "You summarise books. Answer with one JSON object and nothing else, in this form: {\"summary\": \"…\", \"key_points\": [\"…\"], \"chapters\": [{\"title\": \"…\", \"chapter_summary\": \"…\"}], \"follow_up_questions\": [\"…\", \"…\", \"…\"]}. summary: a few paragraphs about the whole book. key_points: its main points. chapters: each chapter in order, with a short summary. follow_up_questions: exactly three questions a reader might ask next.";

/// The job: text, summary, and the stored result `{content, usage}`.
async fn summarise_file(
    st: &AppState,
    path: std::path::PathBuf,
    format: String,
    lang: String,
    name: String,
) -> Result<Value, JobError> {
    let runner = st.ai.books().extract;
    let text = extract::text_isolated(&runner, &path, &format).await.map_err(|e| JobError::other(e.to_string()))?;
    let (content, usage) = summarise(st, &text, &lang, &name).await?;
    Ok(json!({
        "content": content,
        "usage": {
            "prompt_tokens": usage.prompt_tokens,
            "completion_tokens": usage.completion_tokens,
            "total_tokens": usage.total_tokens,
        },
    }))
}

/// `text` in chunks of at most [`CHUNK_CHARS`] characters.
fn chunks(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.char_indices().nth(CHUNK_CHARS).map_or(rest.len(), |(i, _)| i);
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    out
}

/// The `content` string the tablet reads, and the summed usage.
async fn summarise(st: &AppState, text: &str, lang: &str, name: &str) -> Result<(String, Usage), JobError> {
    let parts = chunks(text);
    if parts.len() > CHUNKS_MAX {
        return Err(JobError::other(TOO_LONG));
    }
    let mut usage = Usage::default();
    let book = if parts.len() == 1 {
        format!("Book: {name}\n\n{text}")
    } else {
        let mut summaries = Vec::with_capacity(parts.len());
        for (i, part) in parts.iter().enumerate() {
            let user = format!("Book: {name}\nPart {} of {}:\n\n{part}", i + 1, parts.len());
            summaries.push(call(st, PART_PROMPT.to_owned(), user, Some(PART_TOKENS), &mut usage).await?);
        }
        let joined = summaries.iter().enumerate().map(|(i, s)| format!("Part {}:\n{s}", i + 1)).collect::<Vec<_>>();
        format!("Book: {name}\nSummaries of its parts, in order:\n\n{}", joined.join("\n\n"))
    };
    let system = match prompt::lang_hint(lang) {
        h if h.is_empty() => BOOK_PROMPT.to_owned(),
        h => format!("{BOOK_PROMPT} {h}"),
    };
    let answer = call(st, system, book, None, &mut usage).await?;
    Ok((content(&answer), usage))
}

/// One upstream call (with an upstream permit), at most `max_tokens` long; adds its usage to
/// `usage`.
async fn call(
    st: &AppState,
    system: String,
    user: String,
    max_tokens: Option<u32>,
    usage: &mut Usage,
) -> Result<String, JobError> {
    let settings = crate::ai::upstream(st, Feature::Summary).await.map_err(|e| {
        super::log_internal("/bookparse/async", super::error_kind(&e));
        JobError::other(super::MSG_INTERNAL)
    });
    let Some((up, model)) = settings? else {
        return Err(JobError::new(FailKind::NotSetUp, MSG_NOT_SET_UP));
    };
    let req = ChatRequest {
        model,
        messages: vec![
            Message { role: Role::System, content: Content::Text(system) },
            Message { role: Role::User, content: Content::Text(user) },
        ],
        max_tokens,
    };
    let _permit =
        st.ai.upstream.acquire().await.map_err(|_| JobError::new(FailKind::Upstream, super::MSG_NO_ANSWER))?;
    let reply = st.ai.client.chat(&up, &req).await.map_err(|e| super::upstream_job_error(&e))?;
    usage.prompt_tokens += reply.usage.prompt_tokens;
    usage.completion_tokens += reply.usage.completion_tokens;
    usage.total_tokens += reply.usage.total_tokens;
    Ok(reply.text)
}

/// The JSON object in `answer`: code fences and text around it ignored.
fn json_in(answer: &str) -> Option<serde_json::Map<String, Value>> {
    let t = answer.trim();
    let t = t.strip_prefix("```").map_or(t, |rest| rest.split_once('\n').map_or("", |(_, body)| body));
    let t = t.trim_end().strip_suffix("```").unwrap_or(t);
    let (start, end) = (t.find('{')?, t.rfind('}')?);
    match serde_json::from_str(t.get(start..=end)?) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).filter(|s| !s.trim().is_empty()).collect())
        .unwrap_or_default()
}

/// The record's `content`: `{"analysis": "<{summary,key_points,chapters}>", "follow_up_questions": [≤3]}`,
/// both levels JSON strings as the tablet reads them.
fn content(answer: &str) -> String {
    let parsed = json_in(answer).filter(|m| m.get("summary").and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
    let (analysis, follow) = match parsed {
        Some(m) => {
            let chapters: Vec<Value> = m
                .get("chapters")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|c| {
                            let title = c.get("title").and_then(Value::as_str).unwrap_or("");
                            let summary = c
                                .get("chapter_summary")
                                .or_else(|| c.get("summary"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            (!title.is_empty() || !summary.is_empty())
                                .then(|| json!({"title": title, "chapter_summary": summary}))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let analysis = json!({
                "summary": m.get("summary").and_then(Value::as_str).unwrap_or(""),
                "key_points": strings(m.get("key_points")),
                "chapters": chapters,
            });
            let mut follow = strings(m.get("follow_up_questions"));
            follow.truncate(3);
            (analysis, follow)
        }
        None => (json!({"summary": answer.trim(), "key_points": [], "chapters": []}), Vec::new()),
    };
    json!({"analysis": analysis.to_string(), "follow_up_questions": follow}).to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_jobs_code_follows_its_kind_not_its_message() {
        let code = |kind, msg| bean("r", 2, "", Some((kind, msg)), &Value::Null)["errorCode"].clone();
        assert_eq!(code(FailKind::NotSetUp, "any words"), 100_004);
        assert_eq!(code(FailKind::Upstream, super::super::MSG_RATE_LIMITED), 100_008);
        assert_eq!(code(FailKind::Other, MSG_NOT_SET_UP), -1);
        let b = bean("r", 2, "", Some((FailKind::Other, TOO_LONG)), &Value::Null);
        assert_eq!((b["message"].as_str(), b["errorMessage"].as_str()), (Some(TOO_LONG), Some(TOO_LONG)));
    }

    fn analysis(content_: &str) -> (Value, Value) {
        let c: Value = serde_json::from_str(content_).unwrap();
        (serde_json::from_str(c["analysis"].as_str().unwrap()).unwrap(), c["follow_up_questions"].clone())
    }

    #[test]
    fn answers_are_read_leniently() {
        let fenced = "```json\n{\"summary\":\"S\",\"key_points\":[\"k\",3],\"chapters\":[{\"title\":\"T\",\"chapter_summary\":\"C\"}],\"follow_up_questions\":[\"a\",\"b\",\"c\",\"d\"]}\n```";
        let (a, f) = analysis(&content(fenced));
        assert_eq!(
            a,
            json!({"summary": "S", "key_points": ["k"], "chapters": [{"title": "T", "chapter_summary": "C"}]})
        );
        assert_eq!(f, json!(["a", "b", "c"]));
        let (a, f) = analysis(&content("Here you go: {\"summary\":\"S2\"} hope it helps"));
        assert_eq!(a["summary"], "S2");
        assert_eq!(f, json!([]));
        let (a, f) = analysis(&content("  Just prose, no JSON.  "));
        assert_eq!(a, json!({"summary": "Just prose, no JSON.", "key_points": [], "chapters": []}));
        assert_eq!(f, json!([]));
    }

    #[test]
    fn chunks_split_on_characters() {
        let t = "\u{e9}".repeat(CHUNK_CHARS * 2 + 1);
        let c = chunks(&t);
        assert_eq!(c.iter().map(|s| s.chars().count()).collect::<Vec<_>>(), [CHUNK_CHARS, CHUNK_CHARS, 1]);
        assert_eq!(chunks("").len(), 0);
    }

    #[test]
    fn names_and_times() {
        assert_eq!(clean_name("C:\\books\\a/b/My Book.epub"), "My Book.epub");
        assert_eq!(clean_name("x\u{0}y\n.txt"), "xy.txt");
        assert_eq!(extension("A.B.EPUB"), "epub");
        assert_eq!(extension("none"), "");
        assert_eq!(utc(1_800_000_000), "2027-01-15 08:00:00");
    }
}
