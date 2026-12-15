//! Books uploaded in the web app (Integrations → Library, + Upload books): EPUB or PDF, at most
//! [`MAX_BOOK`] each, published exactly as the mirror publishes a book from a WebDAV folder (OSS
//! object at the book's native key, metadata record, commit and MESSAGE, `librebooxBook` marker),
//! journalled with source `upload`.
//!
//! The upload streams into `blobs/tmp/` while its SHA-256 is computed and its size capped; an
//! upload that is refused or breaks off leaves nothing. A book is stored without the mirror's work
//! lock (adds are serialised, and the journal's unique SHA-256 keeps a pass and an upload from both
//! adding the same bytes) and published under it at once: the lock is held per step, never for a
//! whole pass. Bytes that are a book already give that book an upload source.

use axum::body::Bytes;
use futures_util::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::book::ext_of;
use super::mirror::{BookSource, Existing, MAX_BOOK, NewBook, publish_one, store_new_book};
use crate::app::AppState;
use crate::boox::oss;
/// Longest book file name, in bytes.
pub const MAX_NAME: usize = 255;

/// Why an upload was refused; the text is shown to the owner after the file's name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UploadError {
    #[error("Not an EPUB or PDF file.")]
    NotEpubOrPdf,
    #[error("Larger than 512 MiB.")]
    TooLarge,
    #[error("The file name cannot be used.")]
    BadName,
    #[error("{0}")]
    Io(String),
}

/// The book name for an uploaded file name: its last path segment, which must be non-empty, at
/// most [`MAX_NAME`] bytes, without control characters, not starting with `.`, and end in `.epub`
/// or `.pdf`.
pub fn book_name(uploaded: &str) -> Result<(String, &'static str), UploadError> {
    let name = uploaded.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if name.is_empty() || name.len() > MAX_NAME || name.starts_with('.') || name.chars().any(char::is_control) {
        return Err(UploadError::BadName);
    }
    let ext = ext_of(name).ok_or(UploadError::NotEpubOrPdf)?;
    Ok((name.to_owned(), ext))
}

/// A file in `blobs/tmp/`, removed on drop unless taken.
struct Tmp(Option<std::path::PathBuf>);

impl Drop for Tmp {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Stores and publishes an uploaded book. The body is read to its end or to the cap.
pub async fn upload<E: std::fmt::Display>(
    st: &AppState,
    name: &str,
    body: impl Stream<Item = Result<Bytes, E>>,
) -> Result<NewBook, UploadError> {
    let (name, ext) = book_name(name)?;
    let io = |e: std::io::Error| {
        tracing::warn!("Library: could not store an uploaded book: {e}");
        UploadError::Io("libreboox could not store the file.".into())
    };
    let mut tmp = Tmp(Some(oss::tmp_path(st)));
    let path = tmp.0.clone().unwrap_or_default();
    let mut out = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(&path).await.map_err(io)?);
    let mut sha = Sha256::new();
    let (mut len, mut too_large) = (0u64, false);
    let mut body = std::pin::pin!(body);
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| UploadError::Io(format!("The upload broke off: {e}")))?;
        if too_large {
            // Read to the end of the part only so the next file of the request can be read.
            continue;
        }
        len += chunk.len() as u64;
        if len > MAX_BOOK {
            too_large = true;
            continue;
        }
        sha.update(&chunk);
        out.write_all(&chunk).await.map_err(io)?;
    }
    if too_large {
        return Err(UploadError::TooLarge);
    }
    out.flush().await.map_err(io)?;
    out.into_inner().sync_all().await.map_err(io)?;
    let sha = hex::encode(sha.finalize());
    let taken = tmp.0.take().unwrap_or_default();
    let stored = store_new_book(st, taken, &name, ext, &sha, len, BookSource::Upload).await.map_err(|e| {
        tracing::warn!("Library: could not store an uploaded book: {e}");
        UploadError::Io("libreboox could not store the file.".into())
    })?;
    if let NewBook::Added(book) = &stored {
        tracing::info!("Library: uploaded {:?}", book.name);
        // The owner chose these bytes: an earlier Delete of them no longer keeps them away.
        if let Err(e) = st.store.unhide(&book.sha256).await {
            tracing::warn!("Library: an uploaded book stays listed under Deleted too: {e}");
        }
        {
            let _w = st.library.lock().await;
            if let Err(e) = publish_one(st, book).await {
                // Stays `stored`: the next pass publishes it.
                tracing::warn!("Library: an uploaded book waits for the next check: {e}");
                st.library.check_now();
            }
        }
        if let Ok(Some(b)) = st.store.book_by_id(&book.book_id).await {
            return Ok(NewBook::Added(Box::new(b)));
        }
    }
    // The owner uploaded these bytes: the book has an upload source from now on.
    if let NewBook::Duplicate { existing: Existing::Book { book_id, removing: false, .. }, .. } = &stored
        && let Err(e) = st.store.set_uploaded(book_id, true).await
    {
        tracing::warn!("Library: an uploaded book could not be recorded as uploaded: {e}");
    }
    Ok(stored)
}
