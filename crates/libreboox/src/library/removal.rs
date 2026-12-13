//! Removing a library folder together with its books.
//!
//! The remove route takes the folder out of the settings and queues a `library_removal` row; the
//! mirror's minute tick runs [`run_removals`] under the mirror's lock (before write-back), so no
//! pass or write-back PUT runs at the same time. For each pending row:
//!
//! - The books in scope are those with a `library_file` row inside the removed folder (the
//!   membership rule of `settings::dir_of`).
//! - A book is kept when any of its files lies in a folder still listed; then only the removed
//!   folder's rows go.
//! - Any other book leaves the tablet's Library: its metadata record, if it carries our marker, gets
//!   `status` 1 (removed) and a new `updatedAt`, followed by a fresh commit and MESSAGE (the
//!   publication shapes, ids and times from `libreboox-library-remove:<book>:<requested_at>`, so
//!   a retry writes the same documents). A record without our marker is never touched, and neither
//!   are the objects under its id nor libreboox's copy of the book: it is reported as kept, not
//!   published by libreboox, and only the removed folder's rows go. Then every object under
//!   `<uid>/reader/<book>/` (the book, handwriting, thumbnails) and the book's journal rows are
//!   deleted, so the same file added again later becomes a new book.
//! - A failure (Sync Gateway unavailable) keeps the row for the next tick; every step can run again.
//!
//! Nothing is sent to WebDAV.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::book::{MARKER, removal_commit_doc, removal_message_doc};
use crate::app::AppState;
use crate::boox::oss;
use crate::error::Error;
use crate::settings::{LibraryDir, LibraryMode, LibrarySettings, dir_of};
use crate::store::library::{BookRow, RemovalRow};

/// What one [`run_removals`] did: books removed, books kept because a folder still listed holds
/// them, books kept because their Library record is not libreboox's, and failures (each keeps its removal for the next tick).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RemovalReport {
    pub books_removed: usize,
    pub books_kept: usize,
    /// Books whose Library record is not libreboox's: not taken out of the tablet's Library, and
    /// libreboox's copy is kept.
    pub books_foreign: usize,
    pub errors: usize,
    /// Why the removals wait for the next tick (owner-facing), when one failed.
    pub waiting: Option<&'static str>,
}

/// The wait reason when Sync Gateway did not answer.
pub const WAIT_GATEWAY: &str = "Sync Gateway is not answering";
/// The wait reason for any other failing step (storage, files); the log has the detail.
pub const WAIT_LOCAL: &str = "a step on this server failed, see the log";

fn wait_reason(e: &Error) -> &'static str {
    match e {
        Error::Gateway(_) => WAIT_GATEWAY,
        _ => WAIT_LOCAL,
    }
}

/// Runs every pending removal; the caller holds the mirror's lock. `Err` only when the pending
/// removals cannot be read. After a failure the remaining removals wait for the next tick.
pub async fn run_removals(st: &AppState) -> Result<RemovalReport, Error> {
    let mut r = RemovalReport::default();
    for row in st.store.removals().await? {
        let done = match remove_folder(st, &row, &mut r).await {
            Ok(()) => st.store.delete_removal(&row.id).await,
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            tracing::warn!("Library: removing a folder's books stopped until the next minute: {e}");
            r.errors += 1;
            r.waiting = Some(wait_reason(&e));
            break;
        }
    }
    Ok(r)
}

async fn remove_folder(st: &AppState, row: &RemovalRow, r: &mut RemovalReport) -> Result<(), Error> {
    let settings = st.settings.current();
    let listed = |account: &str, path: &str| dir_of(&settings.library, account, path).is_some();
    let gone = LibrarySettings {
        dirs: vec![LibraryDir {
            id: row.id.clone(),
            account: row.account.clone(),
            path: row.path.clone(),
            subfolders: row.subfolders,
            mode: LibraryMode::ReadOnly,
        }],
        ..LibrarySettings::default()
    };
    let files: Vec<_> = st
        .store
        .library_files_of(&row.account)
        .await?
        .into_iter()
        .filter(|f| dir_of(&gone, &f.account, &f.path).is_some())
        .collect();
    // The folder's own rows that no folder still listed reads: a skipped file, or a copy of a kept book.
    let forget_rows = async |sha: Option<&str>| -> Result<(), Error> {
        for f in files.iter().filter(|f| f.sha256.as_deref() == sha && !listed(&f.account, &f.path)) {
            st.store.forget_library_file(&f.account, &f.path).await?;
        }
        Ok(())
    };
    forget_rows(None).await?;
    let shas: BTreeSet<&str> = files.iter().filter_map(|f| f.sha256.as_deref()).collect();
    let lang = crate::boox::cluster::cluster(&st.cfg, st.store.uid(), &st.store.bucket())["lang"].clone();
    for sha in shas {
        let Some(book) = st.store.book_by_sha(sha).await? else {
            forget_rows(Some(sha)).await?;
            continue;
        };
        let copies = st.store.writable_copies(&book.book_id).await?;
        if copies.iter().any(|c| listed(&c.account, &c.path)) {
            forget_rows(Some(sha)).await?;
            r.books_kept += 1;
            continue;
        }
        if remove_book(st, &book, &lang, row.requested_at).await? {
            r.books_removed += 1;
        } else {
            // Not libreboox's record: the book stays published as it is, and so does our copy;
            // only the removed folder's rows go.
            forget_rows(Some(sha)).await?;
            r.books_foreign += 1;
        }
    }
    Ok(())
}

/// Takes the book out of the tablet's Library (only a record of ours), deletes its objects and
/// forgets it; false, with nothing changed, when its record is not libreboox's. The commit and
/// MESSAGE ids and times come from `requested_at`, so a retry writes the same documents. Each step
/// can run again.
async fn remove_book(st: &AppState, b: &BookRow, lang: &Value, requested_at: i64) -> Result<bool, Error> {
    let (uid, book) = (st.store.uid(), b.book_id.as_str());
    let now = st.store.now().saturating_mul(1000);
    let id = format!("{uid}#{book}");
    match st.gateway.get_doc(&id).await? {
        Some(mut doc) if doc.get(MARKER).and_then(Value::as_str) == Some(book) => {
            doc["status"] = json!(1);
            doc["updatedAt"] = json!(now);
            st.gateway.put_doc(&id, &doc).await?;
            let (cid, commit) = removal_commit_doc(uid, book, requested_at);
            st.gateway.put_doc(&cid, &commit).await?;
            let (mid, msg) = removal_message_doc(uid, book, lang, requested_at);
            st.gateway.put_doc(&mid, &msg).await?;
            oss::delete_own_prefix(st, &format!("{uid}/reader/{book}/")).await?;
        }
        Some(_) => {
            tracing::info!("Library: {:?} was kept: its Library record was not published by libreboox", b.name);
            return Ok(false);
        }
        None => {
            oss::delete_own_prefix(st, &format!("{uid}/reader/{book}/")).await?;
        }
    }
    st.store.forget_book(book).await?;
    tracing::info!("Library: removed {:?}", b.name);
    Ok(true)
}
