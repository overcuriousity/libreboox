//! Sharing by QR code from NeoReader (a screenshot, or a PDF exported from Markdown).
//!
//! The reader uploads the file to the blob store as `<uid>/share/<name>`, asks for a link with
//! `POST url` (form `key`, `bucket`, `expires`), and draws a QR code of the `url` it gets. Whoever
//! scans it opens `/s/<token>` without signing in, for [`LIFE`]: what the reader asks for and shows.
//!
//! With a bitvault set by the owner the file becomes a paste there instead ([`crate::bitvault`]). Then
//! a failure is an error, never a link of libreboox's own: that would open somewhere the owner did
//! not choose.
//!
//! libreboox's own link serves a copy, `<uid>/share/link/<hash of the token>/<name>`, so a later share under the
//! same name never changes an earlier link. The copy's own upload time is the start of its life and
//! the store holds only the token's hash, so there is no table to keep. [`sweep`] deletes everything
//! under `<uid>/share/` once it is older than that.

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use oc_kit::OcError;
use percent_encoding::utf8_percent_encode;
use serde_json::json;
use tokio_util::io::ReaderStream;

use super::templates::{ATTR, method_not_allowed};
use super::{envelope, oss, powers, push};
use crate::app::AppState;
use crate::bitvault;
use crate::error::Error;
use crate::store::{token, token_hash};

/// How long a link works, in seconds.
const LIFE: i64 = 24 * 3600;
const SWEEP_EVERY: Duration = Duration::from_secs(3600);
const BODY_MAX: usize = 64 * 1024;
/// A picture or text is harmless to show; nothing else may be, as it would run on this origin.
const CSP: &str = "default-src 'none'; sandbox";

fn folder(st: &AppState) -> String {
    format!("{}/share/", st.store.uid())
}

fn link_folder(st: &AppState, token: &str) -> String {
    format!("{}link/{}/", folder(st), token_hash(token))
}

/// `POST url`: a link to the file the reader has just uploaded.
pub async fn create(st: &AppState, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    if let Err(status) = super::account::authenticate(st, &parts.headers).await {
        return envelope::fail(status);
    }
    let Ok(bytes) = to_bytes(body, BODY_MAX).await else {
        return envelope::fail(StatusCode::BAD_REQUEST);
    };
    let field = |name: &str| url::form_urlencoded::parse(&bytes).find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    let key = field("key").unwrap_or_default();
    // One file right in the share folder: never a note, a book or another link's copy.
    let name = key.strip_prefix(&folder(st)).filter(|n| !n.is_empty() && !n.contains('/'));
    let (Some(name), true) = (name, field("bucket").as_deref() == Some(&*st.store.bucket())) else {
        return envelope::fail(StatusCode::BAD_REQUEST);
    };
    if let Some(base) = &st.settings.current().share.bitvault {
        return paste(st, base, &key, name).await;
    }
    let token = token();
    match copy(st, &key, &format!("{}{name}", link_folder(st, &token))).await {
        Ok(true) => powers::result(json!({"url": format!("{}/s/{token}", st.cfg.base())})),
        Ok(false) => envelope::fail(StatusCode::NOT_FOUND),
        Err(e) => {
            tracing::warn!("Could not make a share link: {e}");
            envelope::fail(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// The answer for the object `key` made a paste on the owner's bitvault.
async fn paste(st: &AppState, base: &url::Url, key: &str, name: &str) -> Response {
    let sent = match oss::open_own(st, key).await {
        Ok(Some((file, size, _))) => bitvault::upload(st, base, name, kind(name).0, file, size).await,
        Ok(None) => return envelope::fail(StatusCode::NOT_FOUND),
        Err(e) => Err(e),
    };
    match sent {
        Ok(Ok(url)) => powers::result(json!({"url": url})),
        Ok(Err(e)) => {
            tracing::warn!("Could not share a file on bitvault: {e}");
            envelope::fail(StatusCode::BAD_GATEWAY)
        }
        Err(e) => {
            tracing::warn!("Could not share a file on bitvault: {e}");
            envelope::fail(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Stores the object `from` again as `to`; false when there is none.
async fn copy(st: &AppState, from: &str, to: &str) -> Result<bool, Error> {
    let Some((mut file, _, content_type)) = oss::open_own(st, from).await? else {
        return Ok(false);
    };
    let tmp = oss::tmp_path(st);
    let mut out = tokio::fs::File::create(&tmp).await.map_err(OcError::internal)?;
    let copied = match tokio::io::copy(&mut file, &mut out).await {
        Ok(_) => tokio::io::AsyncWriteExt::flush(&mut out).await,
        Err(e) => Err(e),
    };
    drop(out);
    if let Err(e) = copied {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(OcError::internal(e).into());
    }
    oss::store_own_file(st, to, &tmp, &content_type).await?;
    Ok(true)
}

/// The type a shared file is served with, by its extension, and whether a browser may show it. The
/// uploaded type is not used: it is whatever the sender says.
fn kind(name: &str) -> (&'static str, bool) {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    match ext.as_str() {
        "png" => ("image/png", true),
        "jpg" | "jpeg" => ("image/jpeg", true),
        "webp" => ("image/webp", true),
        "txt" => ("text/plain; charset=utf-8", true),
        "pdf" => ("application/pdf", false),
        _ => ("application/octet-stream", false),
    }
}

/// `GET /s/<token>`: the shared file, to anyone. An unknown and an expired link look the same.
pub async fn open(st: &AppState, method: &Method, token: &str) -> Response {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return method_not_allowed();
    }
    match find(st, token).await {
        Ok(Some((name, file, size))) => file_response(method, &name, file, size),
        Ok(None) => (StatusCode::NOT_FOUND, "This link does not exist or has expired.").into_response(),
        Err(e) => {
            tracing::warn!("Could not open a share link: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn find(st: &AppState, token: &str) -> Result<Option<(String, tokio::fs::File, u64)>, Error> {
    let prefix = link_folder(st, token);
    let Some(o) = oss::list_prefix(st, &prefix, 1).await?.into_iter().next() else {
        return Ok(None);
    };
    if expired(st, o.modified) {
        return Ok(None);
    }
    let name = o.key[prefix.len()..].to_owned();
    Ok(oss::open_own(st, &o.key).await?.map(|(file, size, _)| (name, file, size)))
}

fn expired(st: &AppState, since: i64) -> bool {
    since + LIFE <= (st.store.clock)()
}

fn file_response(method: &Method, name: &str, file: tokio::fs::File, size: u64) -> Response {
    let (content_type, shown) = kind(name);
    let body = if *method == Method::HEAD { Body::empty() } else { Body::from_stream(ReaderStream::new(file)) };
    let mut res = Response::new(body);
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    let how = if shown { "inline" } else { "attachment" };
    if let Ok(v) = HeaderValue::from_str(&format!("{how}; filename*=UTF-8''{}", utf8_percent_encode(name, ATTR))) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    res
}

/// Deletes shared files (uploads and links' copies) older than [`LIFE`].
pub async fn sweep(st: &AppState) -> Result<(), Error> {
    // A restore is replacing the store.
    if st.backup.is_restoring() {
        return Ok(());
    }
    for o in oss::list_prefix(st, &folder(st), usize::MAX).await? {
        if expired(st, o.modified) {
            oss::delete_own_key(st, &o.key).await?;
        }
    }
    Ok(())
}

/// [`sweep`] now and every hour, and the removed files of [`push`].
pub fn start_sweeping(st: &AppState) {
    let st = st.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        loop {
            tick.tick().await;
            if let Err(e) = sweep(&st).await {
                tracing::warn!("Could not delete old shared files: {e}");
            }
            if let Err(e) = push::sweep(&st).await {
                tracing::warn!("Could not delete removed files: {e}");
            }
        }
    });
}
