//! Write-back: the tablet's handwriting written into the PDFs of write-back folders, in place.
//!
//! Every [`WRITEBACK_TICK_SECS`] the mirror's run loop calls [`tick`] under the mirror's lock. For
//! each PDF book with a copy in a folder whose mode is `write_back` (`settings::dir_of`), the ink
//! signature ([`ink_signature`]: the object listing and page map only) is compared with the book's
//! journal: a new signature is only noted (the quiet time starts again); one that stayed for
//! [`QUIET_SECS`] and was not written yet is decoded ([`decode_ink`]) and drawn
//! once onto libreboox's stored original of the book (never onto the WebDAV file), and the result
//! is uploaded to each copy with `PUT` and `If-Match: <the ETag libreboox last saw or wrote>`.
//! After a write the file's new ETag (from the PUT's answer, else a PROPFIND) and size go into its
//! `library_file` row, which keeps the original's SHA-256, so the mirror sees the file as unchanged.
//! Each PUT is journalled first with the SHA-256 of the uploaded bytes (`pending_sha256`), and the
//! last write that landed keeps its hash (`written_sha256`): when a listing shows a change, the
//! mirror downloads the file and recognises libreboox's own bytes (a write whose result was not
//! stored, or a server whose PUT answer and listing disagree), so neither a conflict nor a new book
//! follows. Anything else is someone else's change.
//! A copy that appears later in a write-back folder is written at the next tick.
//!
//! A 412 marks the copy `conflict` and the book is never written to that path again; the mirror then
//! adds the changed file as a new book, which is written there like any other (with its own ETag). A
//! copy without a strong ETag is never written. A book whose drawing failed, or whose write the server
//! refused (403), is tried again only when its ink changes; any other failed upload is tried again
//! after 1, 5 and 15 minutes, then every hour, and at once when the ink changes. Nothing but
//! PROPFIND and PUT (and the mirror's GET) is ever sent to WebDAV.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::app::AppState;
use crate::boox::oss;
use crate::error::Error;
use crate::settings::{Integrations, LibraryMode, dir_of};
use crate::store::library::{FileRow, InkNote, WriteRow};
use crate::webdav::{PutOutcome, Webdav, WebdavError};

use super::annotate::{self, annotate};
use super::book::native_key;
use super::ink::{decode_ink, ink_signature, sync_note_maps};

/// A book is written once its ink signature has not changed for this long.
pub const QUIET_SECS: i64 = 180;
/// How often the mirror's run loop calls [`tick`].
pub const WRITEBACK_TICK_SECS: u64 = 60;
/// A copy whose server lists no ETag, or only a weak one (owner-facing).
pub const NO_ETAG: &str = "This server gives no usable ETag; libreboox cannot write safely.";
/// The server refused the write (403); not tried again until the ink changes (owner-facing).
pub const FORBIDDEN: &str = "The WebDAV server refused (no write permission).";
/// A copy someone else changed (owner-facing).
pub const CHANGED: &str = "Changed on the WebDAV server, not written back.";
/// libreboox's stored copy of the book is missing or not the original.
pub const UNREADABLE: &str = "The stored book could not be read.";
/// A PUT was answered, but the file's new state could not be read; the next mirror pass confirms
/// it by its bytes. Nothing is uploaded to the copy until then, unless its ETag is still the old one
/// a whole library interval later: then the write did not land ([`UNFINISHED`]).
pub const STAT_PENDING: &str = "Written; the next library check confirms it.";
/// A PUT that was journalled never reached the server.
pub const UNFINISHED: &str = "The last write did not finish.";
/// Minutes before the next upload of the same ink after the 1st, 2nd, 3rd and every later failure.
const RETRY_MINUTES: [i64; 4] = [1, 5, 15, 60];

/// `library_write.state` values. `writing`: a PUT is under way (or libreboox stopped during one).
pub const WRITING: &str = "writing";
pub const WRITTEN: &str = "written";
pub const CONFLICT: &str = "conflict";
pub const ERROR: &str = "error";

/// What one tick did: copies written, copies that became `conflict`, and failures (a copy that
/// could not be written, a book whose ink or original could not be read, the changes feed: once per
/// outage).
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
    // Logged once per outage: Sync Gateway being down would otherwise warn every minute.
    match sync_note_maps(st).await {
        Ok(()) => {
            st.library.gateway_failed(false);
        }
        Err(e) if st.library.gateway_failed(true) => {
            tracing::warn!("Write-back: the tablet's page maps could not be read: {e}");
            r.errors += 1;
        }
        Err(e) => tracing::debug!("Write-back: the tablet's page maps still cannot be read: {e}"),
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

    /// Drawing (or reading the original) failed, or the server refused the write, for exactly this
    /// signature: not tried again until the ink changes.
    fn failed(&self, sig: &str) -> bool {
        self.prev.as_ref().is_some_and(|w| {
            w.state == ERROR
                && w.written_sig.as_deref() == Some(sig)
                && matches!(w.error.as_deref(), Some(annotate::FAILED | UNREADABLE | FORBIDDEN))
        })
    }

    fn ever_written(&self) -> bool {
        self.prev.as_ref().is_some_and(|w| w.written_at.is_some())
    }
}

/// The copy's next journal row: `state` and `error`, the signature, time and last written hash kept
/// from `prev`, no pending upload. Callers override the rest.
fn next(file: &FileRow, book: &str, prev: Option<&WriteRow>, state: &str, error: Option<&str>) -> WriteRow {
    WriteRow {
        account: file.account.clone(),
        path: file.path.clone(),
        book_id: book.to_owned(),
        state: state.to_owned(),
        error: error.map(str::to_owned),
        written_sig: prev.and_then(|w| w.written_sig.clone()),
        written_at: prev.and_then(|w| w.written_at),
        pending_sha256: None,
        written_sha256: prev.and_then(|w| w.written_sha256.clone()),
        attempts: 0,
        retry_at: None,
    }
}

/// An upload of `sig` failed (again): the copy's error row, waiting before the next try. `prev` is
/// the row before this attempt; its count goes on only for the same signature.
fn retry_row(prev: Option<&WriteRow>, failed: WriteRow, sig: &str, now: i64) -> WriteRow {
    let before = prev.filter(|w| w.state == ERROR && w.written_sig.as_deref() == Some(sig)).map_or(0, |w| w.attempts);
    let attempts = before.saturating_add(1);
    let step = usize::try_from(attempts - 1).unwrap_or(usize::MAX).min(RETRY_MINUTES.len() - 1);
    WriteRow {
        written_sig: Some(sig.to_owned()),
        attempts,
        retry_at: Some(now.saturating_add(RETRY_MINUTES[step] * 60_000)),
        ..failed
    }
}

/// The copy's upload of `sig` failed and its next try is not due yet.
fn backing_off(w: &WriteRow, sig: &str, now: i64) -> bool {
    w.state == ERROR && w.written_sig.as_deref() == Some(sig) && w.retry_at.is_some_and(|t| now < t)
}

/// An ETag `If-Match` can use: a weak one (`W/"…"`) never matches, so it counts as none.
fn strong(etag: &str) -> bool {
    !(etag.starts_with("W/") || etag.starts_with("w/"))
}

/// The copy's row after a write: the new ETag, size and time; the original's SHA-256 is kept.
async fn store_written(
    st: &AppState,
    file: &FileRow,
    etag: Option<String>,
    size: u64,
    modified: Option<i64>,
    now: i64,
) -> Result<FileRow, Error> {
    let size = i64::try_from(size).map_err(oc_kit::OcError::internal)?;
    let row = FileRow { size, etag, modified, seen_at: now, ..file.clone() };
    st.store.upsert_library_file(&row).await?;
    Ok(row)
}

fn millis(t: Option<time::OffsetDateTime>) -> Option<i64> {
    t.and_then(|t| i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok())
}

/// A copy with a PUT whose result was not stored (`pending_sha256`). A PROPFIND is never trusted
/// to say the file is ours (someone may have changed it since): only the mirror's download, whose
/// bytes must match the pending hash, adopts a write. Here one PROPFIND only tells a PUT that never
/// landed (ETag unchanged): that copy is written as usual. Every other one waits for the mirror.
/// A PUT that was answered (`STAT_PENDING`) is asked about only once a whole library interval
/// (`poll_ms`) has passed since: by then the mirror would have adopted a changed file, so an ETag
/// that is still the old one means it did not land, and the copy cannot wait forever.
async fn resolve(
    st: &AppState,
    dav: &Webdav,
    file: FileRow,
    w: WriteRow,
    now: i64,
    poll_ms: i64,
) -> Result<Option<(FileRow, WriteRow)>, Error> {
    if w.state == ERROR
        && w.error.as_deref() == Some(STAT_PENDING)
        && now.saturating_sub(w.written_at.unwrap_or(now)) < poll_ms
    {
        return Ok(None);
    }
    let Ok(after) = dav.stat(&file.path).await else {
        return Ok(None);
    };
    if after.etag.is_some() && after.etag == file.etag {
        let w = WriteRow { state: ERROR.into(), error: Some(UNFINISHED.into()), pending_sha256: None, ..w };
        st.store.upsert_library_write(&w).await?;
        return Ok(Some((file, w)));
    }
    Ok(None)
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
    // A conflict belongs to the book that was refused: another book at that path (the edited file,
    // which the mirror added as a new book) is a copy like any other, with a fresh row.
    let mut copies = Vec::new();
    for file in files {
        let mut prev = st.store.library_write(&file.account, &file.path).await?;
        if let Some(w) = &prev
            && w.state == CONFLICT
        {
            if w.book_id == book {
                continue;
            }
            prev = None;
        }
        copies.push((file, prev));
    }
    if copies.is_empty() {
        return Ok(());
    }

    let ink_state = st.store.ink_state(book).await?.unwrap_or_default();
    // The signature is taken before drawing: a stroke that arrives later changes it again. Nothing
    // is decoded until the ink has been quiet and some copy still needs it.
    let (listing, sig) = ink_signature(st, book).await?;

    // A PUT whose result was not stored is settled first, whether or not the ink is quiet: this
    // only reads (one PROPFIND), and a PUT that never landed is found even while the tablet draws.
    let poll_ms = i64::from(settings.library.poll_minutes).saturating_mul(60_000);
    let mut waiting = false;
    let mut settled = Vec::new();
    for (file, prev) in copies {
        if prev.as_ref().is_some_and(|w| backing_off(w, &sig, now)) {
            waiting = true;
            continue;
        }
        let Some(w) = prev.clone().filter(|w| w.pending_sha256.is_some()) else {
            settled.push((file, prev));
            continue;
        };
        let Ok(dav) = clients.get(st, settings, &file.account).await else {
            r.errors += 1;
            continue;
        };
        if let Some((f, w)) = resolve(st, &dav, file, w, now, poll_ms).await? {
            settled.push((f, Some(w)));
        }
    }

    if ink_state.seen_sig.as_deref() != Some(sig.as_str()) {
        st.store.set_ink_seen(book, &sig, now).await?;
        return Ok(());
    }
    if now.saturating_sub(ink_state.seen_at.unwrap_or(now)) < QUIET_SECS * 1000 {
        return Ok(());
    }

    let mut targets = Vec::new();
    for (file, prev) in settled {
        let Some(etag) = file.etag.clone().filter(|e| strong(e)) else {
            if !prev.as_ref().is_some_and(|w| w.state == ERROR && w.error.as_deref() == Some(NO_ETAG)) {
                st.store.upsert_library_write(&next(&file, book, prev.as_ref(), ERROR, Some(NO_ETAG))).await?;
            }
            continue;
        };
        targets.push(Copy { file, etag, prev });
    }

    // Copies not at this signature. Without strokes, a copy never written still holds the
    // original: a book that never had strokes is never written.
    let behind: Vec<Copy> = targets.into_iter().filter(|c| !c.at(&sig)).collect();
    if behind.iter().all(|c| c.failed(&sig)) {
        if behind.is_empty() && !waiting && ink_state.sig.as_deref() != Some(sig.as_str()) {
            st.store.set_ink_written(book, &sig).await?;
        }
        return Ok(());
    }
    let ink = if listing.has_shapes() { decode_ink(st, &listing).await? } else { Default::default() };
    let unwritten: Vec<Copy> = behind.into_iter().filter(|c| !ink.strokes.is_empty() || c.ever_written()).collect();
    let todo: Vec<&Copy> = unwritten.iter().filter(|c| !c.failed(&sig)).collect();
    if todo.is_empty() {
        if unwritten.is_empty() && !waiting && ink_state.sig.as_deref() != Some(sig.as_str()) {
            st.store.set_ink_written(book, &sig).await?;
        }
        return Ok(());
    }

    let (out, sha, unplaced) = match render(st, book, &todo[0].file, &ink.strokes).await {
        Ok(out) => out,
        Err(text) => {
            tracing::warn!("Write-back: {:?} could not be drawn: {text}", name(&todo[0].file.path));
            for c in &todo {
                let w = WriteRow {
                    written_sig: Some(sig.clone()),
                    ..next(&c.file, book, c.prev.as_ref(), ERROR, Some(text))
                };
                st.store.upsert_library_write(&w).await?;
            }
            r.errors += 1;
            return Ok(());
        }
    };
    let note = InkNote { side_notes: count(ink.side_notes), other: count(ink.other), unplaced: count(unplaced) };
    if let Err(e) = st.store.set_ink_note(book, &note).await {
        tracing::warn!("Write-back: what was left out of a book could not be saved: {e}");
    }
    let len = tokio::fs::metadata(&out.0).await.map_err(oc_kit::OcError::internal)?.len();

    let mut done = todo.len() == unwritten.len() && !waiting;
    for c in &todo {
        // The owner may switch the folder to read only while a tick runs.
        let current = st.settings.current();
        if !dir_of(&current.library, &c.file.account, &c.file.path).is_some_and(|d| d.mode == LibraryMode::WriteBack) {
            done = false;
            continue;
        }
        let dav = match clients.get(st, settings, &c.file.account).await {
            Ok(dav) => dav,
            Err(e) => {
                let w = retry_row(c.prev.as_ref(), next(&c.file, book, c.prev.as_ref(), ERROR, Some(&e)), &sig, now);
                st.store.upsert_library_write(&w).await?;
                r.errors += 1;
                done = false;
                continue;
            }
        };
        // Journalled first: if libreboox stops before the result is stored, the next mirror pass
        // recognises its own bytes by this hash.
        let writing = WriteRow {
            written_sig: Some(sig.clone()),
            pending_sha256: Some(sha.clone()),
            ..next(&c.file, book, c.prev.as_ref(), WRITING, None)
        };
        st.store.upsert_library_write(&writing).await?;
        match dav.put_if_match(&c.file.path, &out.0, &c.etag).await {
            Ok(PutOutcome::Written(etag)) => {
                // Without an ETag in the answer, a PROPFIND is taken only when it lists the
                // uploaded length; otherwise the mirror's download settles the write by its bytes.
                let after = match etag {
                    Some(etag) => Ok((Some(etag), len, c.file.modified)),
                    None => match dav.stat(&c.file.path).await {
                        Ok(f) if f.size == len => Ok((f.etag, f.size, millis(f.modified))),
                        Ok(f) => Err(format!("it lists {} bytes, {len} were uploaded", f.size)),
                        Err(e) => Err(e.to_string()),
                    },
                };
                match after {
                    Ok((etag, size, modified)) => {
                        store_written(st, &c.file, etag, size, modified, now).await?;
                        let w = WriteRow {
                            written_at: Some(now),
                            written_sha256: Some(sha.clone()),
                            ..next(&c.file, book, Some(&writing), WRITTEN, None)
                        };
                        st.store.upsert_library_write(&w).await?;
                        tracing::info!("Write-back: wrote the handwriting into {:?}", name(&c.file.path));
                        r.written += 1;
                    }
                    Err(e) => {
                        let w = WriteRow {
                            written_at: Some(now),
                            pending_sha256: Some(sha.clone()),
                            ..next(&c.file, book, Some(&writing), ERROR, Some(STAT_PENDING))
                        };
                        st.store.upsert_library_write(&w).await?;
                        tracing::warn!(
                            "Write-back: {:?} was written, but its new state could not be read: {e}",
                            name(&c.file.path)
                        );
                        r.errors += 1;
                        done = false;
                    }
                }
            }
            Ok(PutOutcome::PreconditionFailed) => {
                st.store.upsert_library_write(&next(&c.file, book, c.prev.as_ref(), CONFLICT, Some(CHANGED))).await?;
                tracing::warn!("Write-back: {:?} changed on the WebDAV server; not written", name(&c.file.path));
                r.conflicts += 1;
            }
            Err(WebdavError::Forbidden) => {
                // Refused, nothing landed: not tried again until the ink changes.
                st.store.upsert_library_write(&next(&c.file, book, Some(&writing), ERROR, Some(FORBIDDEN))).await?;
                tracing::warn!("Write-back: the WebDAV server refused to write {:?}", name(&c.file.path));
                r.errors += 1;
                done = false;
            }
            Err(e) => {
                // The PUT may still have landed (a timeout): the pending hash stays. The next try
                // waits (1, 5, 15 minutes, then every hour) unless the ink changes.
                let text = e.to_string();
                let failed = WriteRow {
                    pending_sha256: Some(sha.clone()),
                    ..next(&c.file, book, Some(&writing), ERROR, Some(&text))
                };
                st.store.upsert_library_write(&retry_row(c.prev.as_ref(), failed, &sig, now)).await?;
                tracing::warn!("Write-back: {:?} could not be written: {text}", name(&c.file.path));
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

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The file to upload and its SHA-256: the stored original with the strokes drawn on it, or the
/// original itself when there are none. The error is the copy's short text.
async fn render(
    st: &AppState,
    book: &str,
    file: &FileRow,
    strokes: &[super::ink::Stroke],
) -> Result<(Tmp, String, usize), &'static str> {
    let key = native_key(st.store.uid(), book, "pdf");
    let original = match oss::copy_to_tmp(st, &key).await {
        Ok(Some((path, sha))) => {
            let tmp = Tmp(path);
            if file.sha256.as_deref() != Some(sha.as_str()) {
                return Err(UNREADABLE);
            }
            (tmp, sha)
        }
        Ok(None) | Err(_) => return Err(UNREADABLE),
    };
    if strokes.is_empty() {
        return Ok((original.0, original.1, 0));
    }
    match annotate(st, &original.0.0, strokes).await {
        Ok((out, report)) => {
            let out = Tmp(out);
            if report.unplaced > 0 {
                tracing::info!("Write-back: {} stroke(s) matched no page of {:?}", report.unplaced, name(&file.path));
            }
            let sha = sha256_file(&out.0).await.map_err(|_| annotate::FAILED)?;
            Ok((out, sha, report.unplaced))
        }
        Err(_) => Err(annotate::FAILED),
    }
}

async fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::Digest;
    let mut f = tokio::fs::File::open(path).await?;
    let mut sha = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = tokio::io::AsyncReadExt::read(&mut f, &mut buf).await?;
        if n == 0 {
            return Ok(hex::encode(sha.finalize()));
        }
        sha.update(&buf[..n]);
    }
}
