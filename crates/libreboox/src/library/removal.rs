//! Removing a library folder together with its books, and single books (Delete, and checks
//! after a file changed or went away upstream).
//!
//! A book has sources: the files of listed folders that hold its bytes (`library_file` rows), and
//! `uploaded` (an upload of its bytes, or "Remove folder, keep books"). Owner decision 2026-12-14,
//! "folder wins":
//!
//! - A folder removed with its books takes every book in it that no folder still listed holds,
//!   whether or not it was uploaded too; a book a listed folder holds stays, and only the removed
//!   folder's rows go.
//! - "Remove folder, keep books" ([`keep_folder`]) forgets the folder's rows; a book no listed folder
//!   holds then is kept as if uploaded, so it stays until it is removed on its own. Its Undo
//!   ([`undo_keep_folder`]) puts the folder, its rows and those books' sources back.
//! - Delete (the owner's in Browse books, or the tablet's: owner decision 2026-12-14) takes the book
//!   whatever holds it; when a listed folder holds its bytes, the content hash is recorded
//!   (`library_hidden`, listed under Deleted) so no check publishes them again.
//! - A file that changed or is gone upstream asks for a check (`orphan`): the book goes when no
//!   source holds it any more. Checks wait while a pass runs (a moved file may turn up in another
//!   folder).
//!
//! Taking a book out of the tablet's Library: its metadata record, if libreboox's (its marker, or
//! an id libreboox published: `library_own_book`), gets `status` 1 and a new `updatedAt`, written
//! only over the revision read (a tablet's write in between is read again), followed by a fresh
//! commit and MESSAGE (ids and times from `libreboox-library-remove:<book>:<requested_at>`, so a
//! retry writes the same documents); then every object under `<uid>/reader/<book>/` (the book,
//! handwriting, thumbnails) goes. A record that is not libreboox's (a `blocked` book) is never
//! touched, and neither are the objects under its id: only libreboox's own copy of the book (its
//! exact key) goes. Either way the book's journal rows go, so the same file added again later
//! becomes a new book.
//!
//! The minute tick runs [`run_removals`], and so does an owner's Delete once its Undo window ends
//! ([`super::mirror::Mirror::removals_due`]); each removal takes the mirror's work lock for itself.
//! A failure (Sync Gateway unavailable) keeps the request for the next tick; every step can run
//! again. Nothing is sent to WebDAV.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::book::{native_key, removal_commit_doc, removal_message_doc};
use super::mirror::owns;
use crate::app::AppState;
use crate::boox::oss;
use crate::error::Error;
use crate::settings::{LibraryDir, LibrarySettings, dir_of};
use crate::store::library::{BookRemoval, BookRow, FileRow, RemovalRow, SOURCE_WEBDAV};

/// What one [`run_removals`] did: books removed, books kept because a source still holds them,
/// books removed here only because their Library record is not libreboox's, and failures (each
/// keeps its removal for the next tick).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RemovalReport {
    pub books_removed: usize,
    pub books_kept: usize,
    /// Books whose Library record is not libreboox's: the record is left alone, libreboox's copy
    /// and journal went (also counted in `books_removed`).
    pub books_foreign: usize,
    pub errors: usize,
    /// Why the removals wait for the next tick (owner-facing), when one failed.
    pub waiting: Option<&'static str>,
}

/// The wait reason when Sync Gateway did not answer.
pub const WAIT_GATEWAY: &str = "The sync service (Sync Gateway) is not answering; removals wait until it is back.";
/// The wait reason for any other failing step (storage, files); the log has the detail.
pub const WAIT_LOCAL: &str = "A step on this server failed (see the log); removals are tried again every minute.";

fn wait_reason(e: &Error) -> &'static str {
    match e {
        Error::Gateway(_) => WAIT_GATEWAY,
        _ => WAIT_LOCAL,
    }
}

/// Runs every pending removal: folders, then single books whose Undo window ended. `Err` only when
/// the pending removals cannot be read. After a failure the remaining removals wait for the next
/// tick.
pub async fn run_removals(st: &AppState) -> Result<RemovalReport, Error> {
    let mut r = RemovalReport::default();
    if st.backup.is_restoring() {
        return Ok(r);
    }
    run_folder_removals(st, &mut r).await?;
    if r.waiting.is_some() {
        return Ok(r);
    }
    let now = st.store.now().saturating_mul(1000);
    for req in st.store.claim_book_removals(now, !st.library.pass_running()).await? {
        let done = {
            let _w = st.library.lock().await;
            remove_single(st, &req).await
        };
        let done = match done {
            Ok(Single::Removed(gone)) => {
                r.count(gone);
                Ok(())
            }
            Ok(Single::Kept) => {
                r.books_kept += 1;
                st.store.drop_book_removal(&req.book_id).await.map(|_| ())
            }
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            tracing::warn!("Library: removing a book stopped until the next minute: {e}");
            r.errors += 1;
            r.waiting = Some(wait_reason(&e));
            break;
        }
    }
    Ok(r)
}

impl RemovalReport {
    fn count(&mut self, gone: Gone) {
        self.books_removed += 1;
        if gone == Gone::HereOnly {
            self.books_foreign += 1;
        }
    }
}

/// What became of a single book's removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Single {
    /// Gone (or gone already).
    Removed(Gone),
    /// A source still holds it.
    Kept,
}

/// How a book went ([`remove_book`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gone {
    /// Out of the tablet's Library (or never in it), and off this server.
    Everywhere,
    /// Its Library record is not libreboox's and was left alone; libreboox's copy went.
    HereOnly,
}

/// The files of listed folders that hold the bytes of `book`.
pub(crate) async fn listed_holders(st: &AppState, book_id: &str) -> Result<Vec<FileRow>, Error> {
    let settings = st.settings.current();
    Ok(st
        .store
        .copies_of(book_id)
        .await?
        .into_iter()
        .filter(|f| f.note.is_none() && dir_of(&settings.library, &f.account, &f.path).is_some())
        .collect())
}

/// One Delete (the owner's or the tablet's) or check, under the work lock.
async fn remove_single(st: &AppState, req: &BookRemoval) -> Result<Single, Error> {
    let Some(book) = st.store.book_by_id(&req.book_id).await? else {
        st.store.drop_book_removal(&req.book_id).await?;
        return Ok(Single::Removed(Gone::Everywhere));
    };
    let lang = crate::boox::cluster::cluster(&st.cfg, st.store.uid(), &st.store.bucket())["lang"].clone();
    if req.orphan {
        let uploaded = st.store.book_flags(&book.book_id).await?.is_some_and(|f| f.uploaded);
        if uploaded || !listed_holders(st, &book.book_id).await?.is_empty() {
            return Ok(Single::Kept);
        }
        return Ok(Single::Removed(remove_book(st, &book, &lang, req.requested_at).await?));
    }
    // A Delete (the owner's, or the tablet's): the book goes whatever holds it. A listed folder that
    // holds its bytes would publish them again, so the hash is remembered (listed under Deleted).
    if !listed_holders(st, &book.book_id).await?.is_empty() {
        st.store.hide(&book.sha256, &book.name, st.store.now().saturating_mul(1000)).await?;
    }
    Ok(Single::Removed(remove_book(st, &book, &lang, req.requested_at).await?))
}

async fn run_folder_removals(st: &AppState, r: &mut RemovalReport) -> Result<(), Error> {
    for row in st.store.removals().await? {
        let done = {
            let _w = st.library.lock().await;
            match remove_folder(st, &row, r).await {
                Ok(()) => st.store.delete_removal(&row.id).await,
                Err(e) => Err(e),
            }
        };
        if let Err(e) = done {
            tracing::warn!("Library: removing a folder's books stopped until the next minute: {e}");
            r.errors += 1;
            r.waiting = Some(wait_reason(&e));
            break;
        }
    }
    Ok(())
}

/// The rows of files inside the folder `dir` (any depth it read), whether or not a deeper folder
/// is listed too.
async fn rows_inside(st: &AppState, dir: &LibraryDir) -> Result<Vec<FileRow>, Error> {
    let gone = LibrarySettings { dirs: vec![dir.clone()], ..LibrarySettings::default() };
    Ok(st
        .store
        .library_files_of(&dir.account)
        .await?
        .into_iter()
        .filter(|f| dir_of(&gone, &f.account, &f.path).is_some())
        .collect())
}

async fn remove_folder(st: &AppState, row: &RemovalRow, r: &mut RemovalReport) -> Result<(), Error> {
    let settings = st.settings.current();
    let listed = |account: &str, path: &str| dir_of(&settings.library, account, path).is_some();
    let dir = LibraryDir {
        id: row.id.clone(),
        account: row.account.clone(),
        path: row.path.clone(),
        subfolders: row.subfolders,
    };
    let files = rows_inside(st, &dir).await?;
    // The folder's own rows that no folder still listed reads: a skipped file, or a copy of a kept book.
    let forget_rows = async |sha: Option<&str>| -> Result<(), Error> {
        for f in files.iter().filter(|f| f.sha256.as_deref() == sha && !listed(&f.account, &f.path)) {
            st.store.forget_library_file(&f.account, &f.path).await?;
        }
        Ok(())
    };
    for f in files.iter().filter(|f| f.sha256.is_some() && f.note.is_some()) {
        if !listed(&f.account, &f.path) {
            st.store.forget_library_file(&f.account, &f.path).await?;
        }
    }
    forget_rows(None).await?;
    let shas: BTreeSet<&str> = files.iter().filter(|f| f.note.is_none()).filter_map(|f| f.sha256.as_deref()).collect();
    let lang = crate::boox::cluster::cluster(&st.cfg, st.store.uid(), &st.store.bucket())["lang"].clone();
    for sha in shas {
        let Some(book) = st.store.book_by_sha(sha).await? else {
            forget_rows(Some(sha)).await?;
            continue;
        };
        if !listed_holders(st, &book.book_id).await?.is_empty() {
            forget_rows(Some(sha)).await?;
            r.books_kept += 1;
            continue;
        }
        let gone = remove_book(st, &book, &lang, row.requested_at).await?;
        r.count(gone);
    }
    Ok(())
}

/// What "Remove folder, keep books" changed, so that its Undo can put it back.
#[derive(Debug, Clone)]
pub struct KeptFolder {
    pub dir: LibraryDir,
    /// The folder's rows that went.
    rows: Vec<FileRow>,
    /// The books it kept as if uploaded.
    adopted: Vec<String>,
}

impl KeptFolder {
    /// How many books no listed folder holds any more, kept as if uploaded.
    pub fn kept(&self) -> usize {
        self.adopted.len()
    }
}

/// "Remove folder, keep books": the folder `dir` (already out of the settings) leaves no rows
/// behind that a later removal could sweep. A book of it that no listed folder holds is kept as if
/// uploaded: it stays until it is removed on its own. Rows a listed folder still reads stay.
pub async fn keep_folder(st: &AppState, dir: &LibraryDir) -> Result<KeptFolder, Error> {
    let settings = st.settings.current();
    let listed = |account: &str, path: &str| dir_of(&settings.library, account, path).is_some();
    let _w = st.library.lock().await;
    let mut out = KeptFolder { dir: dir.clone(), rows: vec![], adopted: vec![] };
    for f in rows_inside(st, dir).await? {
        if listed(&f.account, &f.path) {
            continue;
        }
        st.store.forget_library_file(&f.account, &f.path).await?;
        if f.note.is_none()
            && let Some(sha) = &f.sha256
            && let Some(book) = st.store.book_by_sha(sha).await?
            && listed_holders(st, &book.book_id).await?.is_empty()
            && !st.store.book_flags(&book.book_id).await?.is_some_and(|fl| fl.uploaded)
        {
            st.store.set_uploaded(&book.book_id, true).await?;
            out.adopted.push(book.book_id);
        }
        out.rows.push(f);
    }
    Ok(out)
}

/// Undo of [`keep_folder`]: the folder is listed again at `index`, its rows are back and the books
/// it kept are no longer counted as uploaded. Settings that refuse the folder (its account was
/// removed meanwhile) answer their error and change nothing.
pub async fn undo_keep_folder(st: &AppState, k: &KeptFolder, index: usize) -> Result<(), Error> {
    let _w = st.library.lock().await;
    let back = k.dir.clone();
    st.settings
        .update(&st.store, move |i| {
            let dirs = &mut i.library.dirs;
            if !dirs.iter().any(|d| d.id == back.id || (d.account == back.account && d.path == back.path)) {
                let at = index.min(dirs.len());
                dirs.insert(at, back);
            }
        })
        .await?;
    for f in &k.rows {
        if st.store.library_file(&f.account, &f.path).await?.is_none() {
            st.store.upsert_library_file(f).await?;
        }
    }
    for book in &k.adopted {
        st.store.set_uploaded(book, false).await?;
    }
    Ok(())
}

/// Once per installation: books from WebDAV that no listed folder holds (their folder was removed
/// with its books kept, before books had several sources) are kept as if uploaded, and the rows of
/// files no listed folder reads go. Rows of folders whose removal still waits are left alone.
pub async fn adopt_unlisted(st: &AppState) -> Result<(), Error> {
    const STEP: &str = "library_sources_adopted";
    if st.store.library_step_done(STEP).await? {
        return Ok(());
    }
    let _w = st.library.lock().await;
    let settings = st.settings.current();
    let pending = LibrarySettings {
        dirs: st
            .store
            .removals()
            .await?
            .into_iter()
            .map(|r| LibraryDir { id: r.id, account: r.account, path: r.path, subfolders: r.subfolders })
            .collect(),
        ..LibrarySettings::default()
    };
    let waiting = |f: &FileRow| dir_of(&pending, &f.account, &f.path).is_some();
    let rows = st.store.all_library_files().await?;
    let waiting_shas: BTreeSet<&str> = rows.iter().filter(|f| waiting(f)).filter_map(|f| f.sha256.as_deref()).collect();
    for b in st.store.recent_books(i64::MAX).await? {
        if waiting_shas.contains(b.sha256.as_str()) || st.store.book_removal_pending(&b.book_id).await? {
            continue;
        }
        let Some(flags) = st.store.book_flags(&b.book_id).await? else {
            continue;
        };
        if flags.source == SOURCE_WEBDAV && !flags.uploaded && listed_holders(st, &b.book_id).await?.is_empty() {
            st.store.set_uploaded(&b.book_id, true).await?;
        }
    }
    for f in rows.iter().filter(|f| !waiting(f) && dir_of(&settings.library, &f.account, &f.path).is_none()) {
        st.store.forget_library_file(&f.account, &f.path).await?;
    }
    st.store.set_library_step_done(STEP).await
}

/// The field libreboox adds to a Library record when it sets `status` 1 itself (the request's
/// time): a retry tells its own write from the tablet's deletion by it.
pub(crate) const REMOVED_FIELD: &str = "librebooxRemoved";

/// Takes the book out of the tablet's Library (only a record of libreboox's), deletes its objects
/// and forgets it. When its record is not libreboox's ([`Gone::HereOnly`]), the record and the
/// objects under its id are left alone: only libreboox's own copy of the book goes, and the
/// journal. The record is written over the revision read; a write in between (the tablet) is read
/// again. The commit and MESSAGE ids and times come from `requested_at`, so a retry writes the
/// same documents. Each step can run again. The caller holds the work lock.
pub(crate) async fn remove_book(st: &AppState, b: &BookRow, lang: &Value, requested_at: i64) -> Result<Gone, Error> {
    const TRIES: usize = 5;
    let (uid, book) = (st.store.uid(), b.book_id.as_str());
    let id = format!("{uid}#{book}");
    let (mut written, mut marked) = (false, false);
    for _ in 0..TRIES {
        match st.gateway.get_doc(&id).await? {
            // Already out of the tablet's Library. Set by libreboox (a retry after the commit or
            // MESSAGE failed): those are written again. Deleted on the tablet: nothing to write.
            Some(doc) if doc["status"].as_i64().is_some_and(|s| s != 0) && owns(st, &doc, book).await? => {
                (written, marked) = (true, doc.get(REMOVED_FIELD).is_some());
                break;
            }
            Some(mut doc) if owns(st, &doc, book).await? => {
                doc["status"] = json!(1);
                doc["updatedAt"] = json!(st.store.now().saturating_mul(1000));
                doc[REMOVED_FIELD] = json!(requested_at);
                if st.gateway.put_doc_if(&id, &doc).await? {
                    (written, marked) = (true, true);
                    break;
                }
            }
            Some(_) => {
                oss::delete_own_key(st, &native_key(uid, book, &b.ext)).await?;
                st.store.forget_book(book).await?;
                tracing::info!(
                    "Library: removed {:?} here only: its Library record was not published by libreboox",
                    b.name
                );
                return Ok(Gone::HereOnly);
            }
            None => {
                written = true;
                break;
            }
        }
    }
    if !written {
        return Err(Error::Gateway("The book's Library record kept changing; trying again.".into()));
    }
    if marked {
        let (cid, commit) = removal_commit_doc(uid, book, requested_at);
        st.gateway.put_doc(&cid, &commit).await?;
        let (mid, msg) = removal_message_doc(uid, book, lang, requested_at);
        st.gateway.put_doc(&mid, &msg).await?;
    }
    oss::delete_own_prefix(st, &format!("{uid}/reader/{book}/")).await?;
    st.store.forget_book(book).await?;
    tracing::info!("Library: removed {:?}", b.name);
    Ok(Gone::Everywhere)
}
