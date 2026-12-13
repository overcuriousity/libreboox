//! Write-back: the tablet's handwriting written into the PDFs of write-back folders, in place.
//!
//! Every [`WRITEBACK_TICK_SECS`] the mirror's run loop calls [`tick`] under the mirror's lock. For
//! each PDF book with a copy in a folder whose mode is `write_back` (`settings::dir_of`), the ink
//! signature ([`load_ink`]) is compared with the book's journal: a new signature is only noted (the
//! quiet time starts again); one that stayed for [`QUIET_SECS`] and was not written yet is drawn
//! once onto libreboox's stored original of the book (never onto the WebDAV file), and the result
//! is uploaded to each copy with `PUT` and `If-Match: <the ETag libreboox last saw or wrote>`.
//! After a write a PROPFIND gives the file's new ETag, size and time; its `library_file` row takes
//! them and keeps the original's SHA-256, so the mirror sees the file as unchanged.
//!
//! A 412 marks the copy `conflict` and nothing is written to it again; the mirror then adds the
//! changed file as a new book. A copy without an ETag is never written. A book whose drawing failed
//! is tried again only when its ink changes. Nothing but PROPFIND and PUT (and the mirror's GET) is
//! ever sent to WebDAV.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::app::AppState;
use crate::boox::oss;
use crate::error::Error;
use crate::settings::{Integrations, LibraryMode, dir_of};
use crate::store::library::{FileRow, WriteRow};
use crate::webdav::{PutOutcome, Webdav};

use super::annotate::{self, annotate};
use super::book::native_key;
use super::ink::{load_ink, sync_note_maps};

/// A book is written once its ink signature has not changed for this long.
pub const QUIET_SECS: i64 = 180;
/// How often the mirror's run loop calls [`tick`].
pub const WRITEBACK_TICK_SECS: u64 = 60;
/// A copy whose server lists no ETag (owner-facing).
pub const NO_ETAG: &str = "This server gives no ETag; libreboox cannot write safely.";
/// A copy someone else changed (owner-facing).
pub const CHANGED: &str = "Changed on the WebDAV server, not written back.";
/// libreboox's stored copy of the book is missing or not the original.
pub const UNREADABLE: &str = "The stored book could not be read.";

/// `library_write.state` values.
pub const WRITTEN: &str = "written";
pub const CONFLICT: &str = "conflict";
pub const ERROR: &str = "error";

/// What one tick did: copies written, copies that became `conflict`, and failures (a copy that
/// could not be written, a book whose ink or original could not be read, the changes feed).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    pub written: usize,
    pub conflicts: usize,
    pub errors: usize,
}

/// One write-back round under the mirror's lock (waits while a pass runs).
pub async fn tick(st: &AppState) -> TickReport {
    let _one = st.library.lock().await;
    tick_locked(st).await
}

/// [`tick`] for a caller that holds the mirror's lock.
pub(crate) async fn tick_locked(st: &AppState) -> TickReport {
    let mut r = TickReport::default();
    let settings = st.settings.current();
    let lib = &settings.library;
    if !lib.dirs.iter().any(|d| d.mode == LibraryMode::WriteBack) {
        return r;
    }
    if let Err(e) = sync_note_maps(st).await {
        tracing::warn!("Write-back: the tablet's page maps could not be read: {e}");
        r.errors += 1;
    }
    let copies = match st.store.pdf_copies().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Write-back: the library journal could not be read: {e}");
            r.errors += 1;
            return r;
        }
    };
    // Rows come book by book; only copies in a write-back folder count.
    let mut books: Vec<(String, Vec<FileRow>)> = Vec::new();
    for (book, f) in copies {
        if !dir_of(lib, &f.account, &f.path).is_some_and(|d| d.mode == LibraryMode::WriteBack) {
            continue;
        }
        match books.last_mut() {
            Some((b, files)) if *b == book => files.push(f),
            _ => books.push((book, vec![f])),
        }
    }
    let mut clients = Clients::default();
    for (book, files) in books {
        if let Err(e) = write_book(st, &settings, &book, files, &mut clients, &mut r).await {
            tracing::warn!("Write-back: a book could not be handled: {e}");
            r.errors += 1;
        }
    }
    r
}

/// One WebDAV client per account and tick; a failure (no account, no password) is its text.
#[derive(Default)]
struct Clients(HashMap<String, Result<Webdav, String>>);

impl Clients {
    async fn get(&mut self, st: &AppState, settings: &Integrations, account: &str) -> Result<Webdav, String> {
        if !self.0.contains_key(account) {
            let c = super::mirror::client(st, settings, account).await;
            self.0.insert(account.to_owned(), c);
        }
        self.0.get(account).cloned().unwrap_or_else(|| Err("The WebDAV account no longer exists.".into()))
    }
}

/// A file in `blobs/tmp/`, removed when dropped.
struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!("Write-back: a temporary file could not be removed: {e}");
        }
    }
}

/// A copy to write: its file row, the ETag to send, and its write journal row.
struct Copy {
    file: FileRow,
    etag: String,
    prev: Option<WriteRow>,
}

impl Copy {
    fn at(&self, sig: &str) -> bool {
        self.prev.as_ref().is_some_and(|w| w.state == WRITTEN && w.written_sig.as_deref() == Some(sig))
    }

    /// Drawing (or reading the original) failed for exactly this signature.
    fn failed(&self, sig: &str) -> bool {
        self.prev.as_ref().is_some_and(|w| {
            w.state == ERROR
                && w.written_sig.as_deref() == Some(sig)
                && matches!(w.error.as_deref(), Some(annotate::FAILED | UNREADABLE))
        })
    }
}

/// Writes the copy's journal row. `sig`: the signature written (or, for a drawing that failed, the
/// one that failed) and when it was written; each part not given is kept from the previous row.
async fn record(
    st: &AppState,
    file: &FileRow,
    book: &str,
    prev: Option<&WriteRow>,
    state: &str,
    error: Option<&str>,
    sig: Option<(&str, Option<i64>)>,
) -> Result<(), Error> {
    let (sig, at) = sig.map_or((None, None), |(s, at)| (Some(s), at));
    st.store
        .upsert_library_write(&WriteRow {
            account: file.account.clone(),
            path: file.path.clone(),
            book_id: book.to_owned(),
            state: state.to_owned(),
            error: error.map(str::to_owned),
            written_sig: sig.map(str::to_owned).or_else(|| prev.and_then(|w| w.written_sig.clone())),
            written_at: at.or_else(|| prev.and_then(|w| w.written_at)),
        })
        .await
}

async fn write_book(
    st: &AppState,
    settings: &Integrations,
    book: &str,
    files: Vec<FileRow>,
    clients: &mut Clients,
    r: &mut TickReport,
) -> Result<(), Error> {
    let now = st.store.now().saturating_mul(1000);
    let mut targets = Vec::new();
    for file in files {
        let prev = st.store.library_write(&file.account, &file.path).await?;
        if prev.as_ref().is_some_and(|w| w.state == CONFLICT) {
            continue;
        }
        let Some(etag) = file.etag.clone() else {
            if !prev.as_ref().is_some_and(|w| w.state == ERROR && w.error.as_deref() == Some(NO_ETAG)) {
                record(st, &file, book, prev.as_ref(), ERROR, Some(NO_ETAG), None).await?;
            }
            continue;
        };
        targets.push(Copy { file, etag, prev });
    }
    if targets.is_empty() {
        return Ok(());
    }

    let ink_state = st.store.ink_state(book).await?.unwrap_or_default();
    // The signature is taken before drawing: a stroke that arrives later changes it again.
    let (ink, sig) = load_ink(st, book).await?;
    if ink_state.seen_sig.as_deref() != Some(sig.as_str()) {
        st.store.set_ink_seen(book, &sig, now).await?;
        return Ok(());
    }
    if ink_state.sig.as_deref() == Some(sig.as_str())
        || now.saturating_sub(ink_state.seen_at.unwrap_or(now)) < QUIET_SECS * 1000
    {
        return Ok(());
    }
    if ink.strokes.is_empty() && ink_state.sig.is_none() {
        // Never had strokes, still has none: nothing to write.
        st.store.set_ink_written(book, &sig).await?;
        return Ok(());
    }
    let pending: Vec<Copy> = targets.into_iter().filter(|c| !c.at(&sig)).collect();
    if pending.is_empty() {
        st.store.set_ink_written(book, &sig).await?;
        return Ok(());
    }
    if pending.iter().all(|c| c.failed(&sig)) {
        return Ok(());
    }

    let out = match render(st, book, &pending[0].file, &ink.strokes).await {
        Ok(out) => out,
        Err(text) => {
            tracing::warn!("Write-back: {:?} could not be drawn: {text}", name(&pending[0].file.path));
            for c in &pending {
                record(st, &c.file, book, c.prev.as_ref(), ERROR, Some(text), Some((&sig, None))).await?;
            }
            r.errors += 1;
            return Ok(());
        }
    };

    let mut done = true;
    for c in &pending {
        let written = match clients.get(st, settings, &c.file.account).await {
            Ok(dav) => put(st, &dav, c, &out.0, now).await,
            Err(e) => Err(e),
        };
        match written {
            Ok(Some(())) => {
                record(st, &c.file, book, c.prev.as_ref(), WRITTEN, None, Some((&sig, Some(now)))).await?;
                tracing::info!("Write-back: wrote the handwriting into {:?}", name(&c.file.path));
                r.written += 1;
            }
            Ok(None) => {
                record(st, &c.file, book, c.prev.as_ref(), CONFLICT, Some(CHANGED), None).await?;
                tracing::warn!("Write-back: {:?} changed on the WebDAV server; not written", name(&c.file.path));
                r.conflicts += 1;
            }
            Err(e) => {
                record(st, &c.file, book, c.prev.as_ref(), ERROR, Some(&e), None).await?;
                tracing::warn!("Write-back: {:?} could not be written: {e}", name(&c.file.path));
                r.errors += 1;
                done = false;
            }
        }
    }
    if done {
        st.store.set_ink_written(book, &sig).await?;
    }
    Ok(())
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The file to upload: the stored original with the strokes drawn on it, or the original itself
/// when there are none. The error is the copy's short text.
async fn render(
    st: &AppState,
    book: &str,
    file: &FileRow,
    strokes: &[super::ink::Stroke],
) -> Result<Tmp, &'static str> {
    let key = native_key(st.store.uid(), book, "pdf");
    let original = match oss::copy_to_tmp(st, &key).await {
        Ok(Some((path, sha))) => {
            let tmp = Tmp(path);
            if file.sha256.as_deref() != Some(sha.as_str()) {
                return Err(UNREADABLE);
            }
            tmp
        }
        Ok(None) | Err(_) => return Err(UNREADABLE),
    };
    if strokes.is_empty() {
        return Ok(original);
    }
    match annotate(st, &original.0, strokes).await {
        Ok((out, report)) => {
            if report.unplaced > 0 {
                tracing::info!("Write-back: {} stroke(s) matched no page of {:?}", report.unplaced, name(&file.path));
            }
            Ok(Tmp(out))
        }
        Err(_) => Err(annotate::FAILED),
    }
}

/// Uploads `src` to the copy. `Some(())`: written and its new state stored; `None`: 412.
async fn put(st: &AppState, dav: &Webdav, c: &Copy, src: &Path, now: i64) -> Result<Option<()>, String> {
    match dav.put_if_match(&c.file.path, src, &c.etag).await.map_err(|e| e.to_string())? {
        PutOutcome::PreconditionFailed => return Ok(None),
        PutOutcome::Written => {}
    }
    let after =
        dav.stat(&c.file.path).await.map_err(|e| format!("Written, but its new state could not be read. {e}"))?;
    let size = i64::try_from(after.size).map_err(|_| "The file is too large.".to_owned())?;
    let modified = after.modified.and_then(|t| i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok());
    let row = FileRow { size, etag: after.etag, modified, seen_at: now, ..c.file.clone() };
    st.store.upsert_library_file(&row).await.map_err(|e| e.to_string())?;
    Ok(Some(()))
}
