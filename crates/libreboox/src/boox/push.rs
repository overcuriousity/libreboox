//! Files sent to the tablet from the web app, which BooxDrop lists and downloads (on BOOX's cloud:
//! "push").
//!
//! A file is the object `<uid>/push/<id>/<name>` in the OSS store and the message document `<id>` in
//! Sync Gateway (scope `<uid>-MESSAGE`, `msgType` 2). ksync pulls the document and tells BooxDrop,
//! which downloads the object by a URL it signs with its own OSS credentials. The objects are the
//! list: there is no table. BooxDrop's own list comes from the synced documents; only its search and
//! its delete call libreboox ([`handle`]).
//!
//! A file the owner removes waits as `<uid>/push-removed/<Unix seconds>-<id>/<name>` for Undo; [`sweep`]
//! deletes it. One deleted on the tablet goes at once.
//!
//! BooxDrop fetches a new file by itself while the product's `updatedAt` is under a day old. It signs
//! the address only when that is over an hour ago and takes the address in the message as it is
//! otherwise, so the product (never the document) is dated [`BACKDATE`] back: no address that works
//! without signing in has to be put into the message.

use axum::Json;
use axum::body::{Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{Stream, StreamExt};
use percent_encoding::utf8_percent_encode;
use rand::RngExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::templates::ATTR;
use super::{cluster, envelope, oss};
use crate::app::AppState;
use crate::error::Error;

/// Largest file accepted.
pub const MAX_FILE: u64 = 512 * 1024 * 1024;
/// Longest file name, in bytes.
const MAX_NAME: usize = 255;
/// Two hours: the hour BooxDrop wants, and room for a tablet clock that is behind.
const BACKDATE: i64 = 2 * 3600;
/// How long a removed file waits for Undo (seconds); the page offers it for a few.
const KEPT_REMOVED: i64 = 600;
const BODY_MAX: usize = 256 * 1024;
const PAGE_DEFAULT: usize = 50;

/// One file sent to the tablet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub id: String,
    pub name: String,
    pub size: i64,
    pub md5: String,
    /// Unix seconds.
    pub at: i64,
}

/// Why a file was not sent; the text is shown to the owner after the file's name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    #[error("Larger than 512 MiB.")]
    TooLarge,
    #[error("The file name cannot be used.")]
    BadName,
    #[error("The upload broke off.")]
    BrokeOff,
    #[error("A restore is running. Send the file again when it is done.")]
    Restoring,
    #[error("Sync Gateway did not take the message. Send the file again.")]
    Gateway,
    #[error("libreboox could not store the file.")]
    Io,
}

fn removed_folder(st: &AppState) -> String {
    format!("{}/push-removed/", st.store.uid())
}

fn new_id() -> String {
    let mut raw = [0u8; 16];
    rand::rng().fill(&mut raw);
    hex::encode(raw)
}

fn folder(st: &AppState) -> String {
    format!("{}/push/", st.store.uid())
}

/// The last path segment of an uploaded file name: non-empty, at most [`MAX_NAME`] bytes, without
/// control characters, not starting with `.`.
fn file_name(uploaded: &str) -> Result<String, SendError> {
    let name = uploaded.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if name.is_empty() || name.len() > MAX_NAME || name.starts_with('.') || name.chars().any(char::is_control) {
        return Err(SendError::BadName);
    }
    Ok(name.to_owned())
}

/// A file in `blobs/tmp/`, removed on drop. [`oss::store_own_file`] moves it away first.
struct Tmp(std::path::PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Stores a file and publishes its message. The body is read to its end or to the cap.
pub async fn send<E>(
    st: &AppState,
    uploaded: &str,
    body: impl Stream<Item = Result<Bytes, E>>,
) -> Result<(), SendError> {
    let name = file_name(uploaded)?;
    if st.backup.is_restoring() {
        return Err(SendError::Restoring);
    }
    let io = |e: std::io::Error| {
        tracing::warn!("Send to tablet: could not store a file: {e}");
        SendError::Io
    };
    let tmp = Tmp(oss::tmp_path(st));
    let mut out = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(&tmp.0).await.map_err(io)?);
    let mut len = 0u64;
    let mut body = std::pin::pin!(body);
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|_| SendError::BrokeOff)?;
        len += chunk.len() as u64;
        // Over the cap the part is still read, so the next file of the request can be.
        if len <= MAX_FILE {
            out.write_all(&chunk).await.map_err(io)?;
        }
    }
    if len > MAX_FILE {
        return Err(SendError::TooLarge);
    }
    out.flush().await.map_err(io)?;
    drop(out);

    let id = new_id();
    let key = format!("{}{id}/{name}", folder(st));
    let failed = |e: Error| {
        tracing::warn!("Send to tablet: could not store a file: {e}");
        SendError::Io
    };
    oss::store_own_file(st, &key, &tmp.0, "application/octet-stream").await.map_err(failed)?;
    let sent = find(st, &id).await.map_err(failed)?.ok_or(SendError::Io)?;
    if let Err(e) = publish(st, &sent).await {
        tracing::warn!("Send to tablet: could not publish a message: {e}");
        // Without its message no tablet learns of the file.
        oss::delete_own_key(st, &key).await.map_err(failed)?;
        return Err(SendError::Gateway);
    }
    Ok(())
}

async fn publish(st: &AppState, s: &Sent) -> Result<(), Error> {
    st.gateway.put_doc(&s.id, &message(st, s)).await
}

fn sent(st: &AppState, o: oss::ObjectInfo) -> Option<Sent> {
    let (id, name) = o.key.strip_prefix(&folder(st))?.split_once('/')?;
    Some(Sent { id: id.to_owned(), name: name.to_owned(), size: o.size, md5: o.md5, at: o.modified })
}

/// The files sent, newest first.
pub async fn list(st: &AppState) -> Result<Vec<Sent>, Error> {
    let all = oss::list_prefix(st, &folder(st), usize::MAX).await?;
    let mut all: Vec<Sent> = all.into_iter().filter_map(|o| sent(st, o)).collect();
    all.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.name.cmp(&b.name)));
    Ok(all)
}

async fn find(st: &AppState, id: &str) -> Result<Option<Sent>, Error> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let found = oss::list_prefix(st, &format!("{}{id}/", folder(st)), 1).await?;
    Ok(found.into_iter().next().and_then(|o| sent(st, o)))
}

fn key_of(st: &AppState, s: &Sent) -> String {
    format!("{}{}/{}", folder(st), s.id, s.name)
}

/// Takes a sent file back: its message first, so no tablet lists a file that is gone. The file stays
/// for [`restore`]. `None` when there is none with this id.
pub async fn remove(st: &AppState, id: &str) -> Result<Option<Sent>, Error> {
    let Some(sent) = find(st, id).await? else {
        return Ok(None);
    };
    st.gateway.delete_doc(id).await?;
    let to = format!("{}{}-{id}/{}", removed_folder(st), (st.store.clock)(), sent.name);
    oss::rename_own_key(st, &key_of(st, &sent), &to).await?;
    Ok(Some(sent))
}

/// Undoes [`remove`]: the file is sent again under a new id, as the tablets drop the old one. False
/// when it is no longer kept.
pub async fn restore(st: &AppState, id: &str) -> Result<bool, Error> {
    for o in oss::list_prefix(st, &removed_folder(st), usize::MAX).await? {
        let Some((_, name)) =
            removed(st, &o.key).filter(|(at_id, _)| at_id.split_once('-').is_some_and(|(_, i)| i == id))
        else {
            continue;
        };
        let sent = Sent { id: new_id(), name: name.to_owned(), size: o.size, md5: o.md5.clone(), at: o.modified };
        let key = key_of(st, &sent);
        oss::rename_own_key(st, &o.key, &key).await?;
        if let Err(e) = publish(st, &sent).await {
            oss::rename_own_key(st, &key, &o.key).await?;
            return Err(e);
        }
        return Ok(true);
    }
    Ok(false)
}

/// `<Unix seconds>-<id>` and the name in a removed file's key.
fn removed<'a>(st: &AppState, key: &'a str) -> Option<(&'a str, &'a str)> {
    key.strip_prefix(&removed_folder(st))?.split_once('/')
}

/// Deletes the removed files whose time for Undo is over.
pub async fn sweep(st: &AppState) -> Result<(), Error> {
    // A restore is replacing the store.
    if st.backup.is_restoring() {
        return Ok(());
    }
    let due = (st.store.clock)() - KEPT_REMOVED;
    for o in oss::list_prefix(st, &removed_folder(st), usize::MAX).await? {
        let at = removed(st, &o.key).and_then(|(at_id, _)| at_id.split_once('-')?.0.parse::<i64>().ok());
        if at.is_none_or(|at| at <= due) {
            oss::delete_own_key(st, &o.key).await?;
        }
    }
    Ok(())
}

/// The product BooxDrop reads: what the file is called and where it is.
fn product(st: &AppState, s: &Sent) -> Value {
    let key = key_of(st, s);
    let path: Vec<String> = key.split('/').map(|p| utf8_percent_encode(p, ATTR).to_string()).collect();
    let format = s.name.rsplit_once('.').map_or_else(|| "file".to_owned(), |(_, e)| e.to_ascii_lowercase());
    let at = oss::iso_millis(s.at - BACKDATE);
    json!({
        "_id": s.id,
        "guid": s.id,
        "name": s.name,
        "title": s.name,
        "createdAt": at,
        "updatedAt": at,
        "storage": {"oss": {format: {
            "displayName": s.name,
            "key": key,
            "md5": s.md5,
            "size": s.size,
            "provider": "oss",
            // Never fetched as it is (it needs a signature), but BooxDrop skips a file without one.
            "url": format!("{}/{}", st.cfg.base(), path.join("/")),
        }}},
    })
}

fn message(st: &AppState, s: &Sent) -> Value {
    let uid = st.store.uid();
    let at_ms = s.at.saturating_mul(1000);
    json!({
        "uniqueId": s.id,
        "user": uid,
        "dbId": format!("{uid}-MESSAGE"),
        "msgType": 2,
        "contentType": "digital_content",
        "content": product(st, s).to_string(),
        "name": s.name,
        "size": s.size,
        "msgStatus": 0,
        "clusterLang": cluster::cluster(&st.cfg, uid, &st.store.bucket())["lang"].clone(),
        "createdAt": at_ms,
        "updatedAt": at_ms,
    })
}

/// Whether [`handle`] answers this method and (API-relative) path.
pub fn owns(method: &Method, path: &str) -> bool {
    matches!((method, path), (&Method::GET, "/push/message") | (&Method::POST, "/push/message/batchDelete"))
}

/// BooxDrop's search and its delete.
pub async fn handle(st: &AppState, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    if let Err(status) = super::account::authenticate(st, &parts.headers).await {
        return envelope::fail(status);
    }
    let done = if parts.method == Method::GET {
        search(st, parts.uri.query().unwrap_or("")).await
    } else {
        let Ok(bytes) = to_bytes(body, BODY_MAX).await else {
            return envelope::fail(StatusCode::BAD_REQUEST);
        };
        delete(st, &bytes).await
    };
    done.unwrap_or_else(|e| {
        tracing::warn!("Could not answer the tablet's list of sent files: {e}");
        envelope::fail(StatusCode::SERVICE_UNAVAILABLE)
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Filter {
    title: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn search(st: &AppState, query: &str) -> Result<Response, Error> {
    let filter = url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "where").map(|(_, v)| v);
    let Ok(f) = filter.map_or_else(|| Ok(Filter::default()), |v| serde_json::from_str::<Filter>(&v)) else {
        return Ok(envelope::fail(StatusCode::BAD_REQUEST));
    };
    let title = f.title.unwrap_or_default().to_lowercase();
    let hits: Vec<Sent> = list(st).await?.into_iter().filter(|s| s.name.to_lowercase().contains(&title)).collect();
    let page: Vec<Value> = hits
        .iter()
        .skip(f.offset.unwrap_or(0))
        .take(f.limit.unwrap_or(PAGE_DEFAULT))
        .map(|s| json!({"_id": s.id, "guid": s.id, "createdAt": oss::iso_millis(s.at), "data": {"args": product(st, s)}}))
        .collect();
    // No envelope: the app reads `count` and `list` at the top.
    Ok(Json(json!({"count": hits.len(), "list": page})).into_response())
}

#[derive(Deserialize)]
struct Ids {
    ids: Vec<String>,
}

async fn delete(st: &AppState, body: &[u8]) -> Result<Response, Error> {
    let Ok(Ids { ids }) = serde_json::from_slice::<Ids>(body) else {
        return Ok(envelope::fail(StatusCode::BAD_REQUEST));
    };
    for id in ids {
        if let Some(sent) = find(st, &id).await? {
            st.gateway.delete_doc(&id).await?;
            oss::delete_own_key(st, &key_of(st, &sent)).await?;
        }
    }
    Ok(super::powers::result(json!({})))
}
