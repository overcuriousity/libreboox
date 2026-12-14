//! The library mirror (phase 3c): copies the EPUB and PDF files of the owner's WebDAV directories
//! into the tablet's cloud library. It sends PROPFIND and GET, nothing else: WebDAV is read only.
//! A minute tick runs pending removals ([`super::removal`]) and reads the books the tablet uploaded
//! ([`super::tablet_books`]), also while a pass runs.
//!
//! A pass first resumes books whose publishing stopped half-way, then reads each directory: a new
//! or changed file is downloaded into `blobs/tmp/` while its SHA-256 is computed; new bytes become a
//! book (stored at its native OSS key, journalled as `stored`), known bytes only update the file's
//! row. New books are then published through Sync Gateway: the READER_LIBRARY metadata record,
//! its commit and a MESSAGE, each step journalled so a later pass resumes where one stopped. A
//! document that exists without our marker for this book is never overwritten: the book is
//! `blocked` (`identity_in_use`). Every document's times are the book's `published_at`, fixed at
//! the first attempt, so a retry writes the same bodies.
//!
//! A file whose content changed, or that is gone from a complete listing of its folder, no longer
//! holds its old bytes: that book is checked by the minute tick and removed when no source holds it
//! any more (owner decision 2026-12-14: a changed file replaces its book).
//!
//! Locks: one pass at a time; every step that changes books (one file of a pass, a publish, a
//! removal, the tablet sync) takes the mirror's work lock for that step only, so removals, the
//! tablet's books and uploads never wait for a whole pass.
//!
//! Logs carry file names and error kinds, never URLs or passwords.

use std::collections::{HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify};

use super::book::{
    MARKER, commit_doc, ext_of, fingerprint, looks_valid, message_doc, metadata_doc, native_key, new_book_id,
};
use super::removal::{self, RemovalReport};
use crate::app::AppState;
use crate::boox::oss;
use crate::error::Error;
use crate::settings::{Integrations, LibraryDir, dir_of};
use crate::store::library::{BookRow, FileRow, SOURCE_UPLOAD, SOURCE_WEBDAV};
use crate::webdav::{RemoteFile, Webdav, WebdavError, secret_id};

/// A larger file is skipped (`too_large`).
pub const MAX_BOOK: u64 = 512 * 1024 * 1024;
/// Folders deeper than this below a directory are not read (with "Include subfolders").
pub const MAX_DEPTH: usize = 10;
/// At most this many book files per directory and pass.
pub const MAX_FILES: usize = 10_000;
/// At most this many folders are listed per directory and pass (with "Include subfolders").
pub const MAX_FOLDERS: usize = 10_000;
/// The minute tick that runs pending removals.
pub const TICK_SECS: u64 = 60;
/// Every this many ticks, objects left by an interrupted add are looked for.
const SWEEP_TICKS: u32 = 60;
/// A directory's status after a limit was hit, before 2026-12-14; still read as a note.
pub const LIMIT_NOTE: &str = "Stopped at the limit.";

/// Which limit stopped a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Files,
    Folders,
    Depth,
}

impl Limit {
    /// The folder card's note.
    pub fn note(self) -> String {
        match self {
            Self::Files => format!("Stopped at {} files.", thousands(MAX_FILES)),
            Self::Folders => format!("Stopped at {} folders.", thousands(MAX_FOLDERS)),
            Self::Depth => format!("Stopped at {MAX_DEPTH} levels of subfolders."),
        }
    }
}

/// `10 000`: thousands separated by a space.
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// Whether a directory status is only a note (a limit, or unreadable subfolders or files), not a
/// failing listing. The texts are the ones [`mirror_dir`] writes.
pub fn is_note(status: &str) -> bool {
    let mut sentences = status.split_inclusive('.').map(str::trim).filter(|s| !s.is_empty()).peekable();
    sentences.peek().is_some()
        && sentences.all(|s| {
            s.starts_with("Stopped at ")
                || s.strip_suffix("could not be read.").is_some_and(|h| {
                    h.trim_end().split_once(' ').is_some_and(|(n, what)| {
                        !n.is_empty()
                            && n.chars().all(|c| c.is_ascii_digit())
                            && matches!(what, "subfolder(s)" | "file(s)")
                    })
                })
        })
}

/// The mirror's handle in [`AppState`]: "check now", the one-pass-at-a-time lock and the work lock.
#[derive(Clone, Default)]
pub struct Mirror(Arc<Inner>);

#[derive(Default)]
struct Inner {
    wake: Notify,
    /// The interval changed: [`run`] recomputes its deadline, without a pass.
    reschedule: Notify,
    /// One pass at a time.
    pass: Mutex<()>,
    /// Held by each step that changes books, for that step only.
    work: Mutex<()>,
    /// A library pass holds `pass`.
    in_pass: AtomicBool,
    /// Why the last minute tick could not finish a removal.
    removal_wait: std::sync::Mutex<Option<String>>,
    /// "Check now" was asked for and its pass has not started.
    requested: AtomicBool,
    /// The last minute tick could not read the tablet's changes from Sync Gateway.
    gateway_down: AtomicBool,
    /// "Remove folder, keep books" inside its Undo window, by folder id: what it changed, the
    /// folder's place in the list and the end of the window (Unix seconds).
    kept: std::sync::Mutex<std::collections::HashMap<String, (super::removal::KeptFolder, usize, i64)>>,
}

/// Marks a pass as running, for as long as it lives.
struct PassFlag<'a>(&'a AtomicBool);

impl<'a> PassFlag<'a> {
    fn set(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for PassFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Mirror {
    /// Ends the current wait of [`run`]: a pass starts now, or right after the running one.
    pub fn check_now(&self) {
        self.0.requested.store(true, Ordering::SeqCst);
        self.0.wake.notify_one();
    }

    /// The interval changed: the wait of [`run`] ends at the new deadline. Starts no pass.
    pub fn reschedule(&self) {
        self.0.reschedule.notify_one();
    }

    /// Whether a pass runs or a step holds the work lock.
    pub fn running(&self) -> bool {
        self.0.pass.try_lock().is_err() || self.0.work.try_lock().is_err()
    }

    /// Whether a library pass is running. Unlike [`Mirror::running`], a removal tick
    /// does not count.
    pub fn pass_running(&self) -> bool {
        self.0.in_pass.load(Ordering::SeqCst)
    }

    /// Whether the status shows "Checking": a pass runs, or "Check now" asked for one that has not
    /// started yet.
    pub fn checking(&self) -> bool {
        self.0.requested.load(Ordering::SeqCst) || self.pass_running()
    }

    /// A pass started: the "Check now" it answers is no longer pending.
    fn pass_started(&self) {
        self.0.requested.store(false, Ordering::SeqCst);
    }

    /// Records whether the minute tick could read the tablet's changes from Sync Gateway; true when
    /// it just failed after working (or at the first failure), so an outage is logged once.
    pub(crate) fn gateway_failed(&self, failed: bool) -> bool {
        let was = self.0.gateway_down.swap(failed, Ordering::SeqCst);
        failed && !was
    }

    /// Why the last minute tick left a removal unfinished, if it did.
    pub fn removal_wait(&self) -> Option<String> {
        self.0.removal_wait.lock().ok().and_then(|w| w.clone())
    }

    /// Set by the minute tick after it ran the pending removals.
    pub fn set_removal_wait(&self, why: Option<String>) {
        if let Ok(mut w) = self.0.removal_wait.lock() {
            *w = why;
        }
    }

    /// Keeps a "Remove folder, keep books" for its Undo until `until`; ended windows are dropped.
    pub fn stash_kept(&self, k: super::removal::KeptFolder, index: usize, now: i64, until: i64) {
        let mut kept = self.0.kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        kept.retain(|_, (_, _, u)| *u >= now);
        kept.insert(k.dir.id.clone(), (k, index, until));
    }

    /// The folder `id`'s "Remove folder, keep books" and its place, once, while its window lasts.
    pub fn take_kept(&self, id: &str, now: i64) -> Option<(super::removal::KeptFolder, usize)> {
        let mut kept = self.0.kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (k, index, until) = kept.remove(id)?;
        (until >= now).then_some((k, index))
    }

    /// The work lock: held by one step that changes books (a file of a pass, a publish, a
    /// removal, the tablet sync).
    pub(crate) async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.work.lock().await
    }
}

/// What one pass did. `skipped`: files seen for the first time (or changed) that gave no new book
/// (same bytes as a book, too large, invalid, fingerprint taken, changed while downloading).
/// `errors`: directories, subfolders and files that could not be read, books that stayed or
/// became unpublished (Sync Gateway unavailable, `blocked`), journal failures.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassReport {
    pub new_books: usize,
    pub skipped: usize,
    pub errors: usize,
}

/// Runs a pass, then waits `poll_minutes` (read again each round) or until [`Mirror::check_now`].
/// The minute tick runs every [`TICK_SECS`] beside it, also during a pass.
pub async fn run(st: AppState) {
    startup(&st).await;
    let passes = async {
        loop {
            let r = pass(&st).await;
            if r != PassReport::default() {
                tracing::info!(
                    "Library check: {} new book(s), {} file(s) skipped, {} problem(s)",
                    r.new_books,
                    r.skipped,
                    r.errors
                );
            }
            let ended = tokio::time::Instant::now();
            let interval = || Duration::from_secs(u64::from(st.settings.current().library.poll_minutes) * 60);
            wait(&st.library, ended, interval).await;
        }
    };
    let ticks = async {
        let mut ticks = tokio::time::interval(Duration::from_secs(TICK_SECS));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut n: u32 = 0;
        loop {
            ticks.tick().await;
            on_tick(&st).await;
            n = n.wrapping_add(1);
            if n.is_multiple_of(SWEEP_TICKS) {
                sweep_pending(&st).await;
            }
        }
    };
    tokio::join!(passes, ticks);
}

/// Once at start: books from before several sources are adopted ([`removal::adopt_unlisted`]),
/// and objects of interrupted adds are deleted.
async fn startup(st: &AppState) {
    if let Err(e) = removal::adopt_unlisted(st).await {
        tracing::warn!("Library: the books of removed folders could not be marked as kept: {e}");
    }
    sweep_pending(st).await;
}

/// The work of one [`TICK_SECS`] tick: pending removals ([`removal::run_removals`]), then the books
/// the tablet uploaded ([`super::tablet_books::sync`]). Each step takes the work lock itself.
async fn on_tick(st: &AppState) {
    let removals = removal::run_removals(st).await;
    st.library.set_removal_wait(match &removals {
        Ok(r) => r.waiting.map(str::to_owned),
        Err(_) => Some(removal::WAIT_LOCAL.to_owned()),
    });
    match removals {
        Ok(r) if r != RemovalReport::default() => tracing::info!(
            "Library removal: {} book(s) removed, {} kept, {} kept: not published by libreboox, {} problem(s)",
            r.books_removed,
            r.books_kept,
            r.books_foreign,
            r.errors
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!("Library: the pending removals could not be read: {e}"),
    }
    match super::tablet_books::sync(st).await {
        Ok(()) => {
            st.library.gateway_failed(false);
        }
        Err(e) => {
            if st.library.gateway_failed(true) {
                tracing::warn!("Library: the books the tablet uploaded could not be read: {e}");
            }
        }
    }
}

/// Deletes objects stored for a new book whose row never came (an add interrupted by a crash);
/// only the exact keys libreboox noted, never anything else under `reader/`.
pub async fn sweep_pending(st: &AppState) {
    let before = now_ms(st) - 3_600_000;
    let stale = match st.store.stale_pending_blobs(before).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("Library: interrupted adds could not be looked for: {e}");
            return;
        }
    };
    for (key, _) in stale {
        let _w = st.library.lock().await;
        let gone = match oss::delete_own_key(st, &key).await {
            Ok(_) => st.store.drop_pending_blob(&key).await,
            Err(e) => Err(e),
        };
        match gone {
            Ok(()) => tracing::info!("Library: deleted the file of an interrupted add"),
            Err(e) => tracing::warn!("Library: the file of an interrupted add could not be deleted: {e}"),
        }
    }
}

/// Waits until `interval()` after `ended`, or [`Mirror::check_now`]. [`Mirror::reschedule`] reads
/// `interval()` again and keeps waiting (or returns, when the new deadline has passed).
async fn wait(m: &Mirror, ended: tokio::time::Instant, interval: impl Fn() -> Duration) {
    loop {
        let deadline = ended + interval();
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => return,
            () = m.0.wake.notified() => return,
            () = m.0.reschedule.notified() => {}
        }
    }
}

/// One pass over every directory. Waits while another pass runs.
pub async fn pass(st: &AppState) -> PassReport {
    let _one = st.library.0.pass.lock().await;
    let _flag = PassFlag::set(&st.library.0.in_pass);
    st.library.pass_started();
    let mut r = PassReport::default();
    let mut publisher = Publisher::new(st);
    match st.store.unpublished_books().await {
        Ok(books) => publisher.publish_all(&books, &mut r).await,
        Err(e) => {
            tracing::warn!("Library: the book journal could not be read: {e}");
            r.errors += 1;
        }
    }
    let settings = st.settings.current();
    let mut new = Vec::new();
    for dir in &settings.library.dirs {
        mirror_dir(st, &settings, dir, &mut r, &mut new, &mut publisher).await;
    }
    // Each new book was published right after it was stored; this only catches one that was not.
    // After a Gateway failure those books are counted already.
    if !new.is_empty() && !publisher.stopped {
        match st.store.unpublished_books().await {
            Ok(mut books) => {
                books.retain(|b| new.contains(&b.book_id));
                publisher.publish_all(&books, &mut r).await;
            }
            Err(e) => {
                tracing::warn!("Library: the book journal could not be read: {e}");
                r.errors += 1;
            }
        }
    }
    r
}

fn now_ms(st: &AppState) -> i64 {
    st.store.now().saturating_mul(1000)
}

// ---- Reading the directories ----

/// Why a directory or file could not be read; the text names no URL or password.
#[derive(Debug, thiserror::Error)]
enum Fail {
    #[error("{0}")]
    Dav(#[from] WebdavError),
    #[error("{0}")]
    Store(#[from] Error),
    #[error("The file could not be written to the blob store: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

/// What became of one listed file.
enum Outcome {
    New(Box<BookRow>),
    Skipped,
    Unchanged,
}

pub(super) async fn client(st: &AppState, settings: &Integrations, account: &str) -> Result<Webdav, String> {
    let acc = settings
        .nextcloud
        .iter()
        .find(|a| a.id == account)
        .ok_or_else(|| "The WebDAV account no longer exists.".to_owned())?;
    let pw = match st.store.secret(&secret_id(account)).await {
        Ok(Some(pw)) => pw,
        Ok(None) => return Err(crate::web::NO_PASSWORD.to_owned()),
        Err(_) => return Err("The password could not be read.".to_owned()),
    };
    Webdav::new(acc, &pw).map_err(|e| e.to_string())
}

async fn mirror_dir(
    st: &AppState,
    settings: &Integrations,
    dir: &LibraryDir,
    r: &mut PassReport,
    new: &mut Vec<String>,
    publisher: &mut Publisher<'_>,
) {
    let status = async |error: Option<&str>| {
        if let Err(e) = st.store.set_dir_status(&dir.id, now_ms(st), error).await {
            tracing::warn!("Library: a folder's status could not be saved: {e}");
        }
    };
    let walked = match client(st, settings, &dir.account).await {
        Ok(dav) => walk(&dav, dir).await.map(|w| (dav, w)).map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    let (dav, walked) = match walked {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!("Library: a folder could not be read: {e}");
            r.errors += 1;
            status(Some(&e)).await;
            return;
        }
    };
    r.errors += walked.failed;
    let (mut failed_files, mut failed_books) = (0, 0);
    for f in &walked.files {
        // The owner may remove the folder, or untick "Include subfolders", while a pass runs.
        let now = st.settings.current();
        let Some(cur) = now.library.dirs.iter().find(|d| d.id == dir.id) else {
            tracing::info!("Library: a folder was removed; its check stopped");
            return;
        };
        if !cur.subfolders && f.path.rsplit_once('/').map_or("", |(parent, _)| parent) != dir.path {
            continue;
        }
        match mirror_file(st, &dav, &dir.account, f).await {
            Ok(Outcome::New(book)) => {
                r.new_books += 1;
                new.push(book.book_id.clone());
                publisher.publish_all(std::slice::from_ref(&*book), r).await;
            }
            Ok(Outcome::Skipped) => r.skipped += 1,
            Ok(Outcome::Unchanged) => {}
            Err(Fail::Dav(e)) => {
                tracing::warn!("Library: {:?} could not be read: {e}", f.name);
                r.errors += 1;
                failed_files += 1;
            }
            Err(e) => {
                tracing::warn!("Library: {:?} could not be stored: {e}", f.name);
                r.errors += 1;
                failed_books += 1;
            }
        }
    }
    // Only a complete listing says a file is gone; a partial one never forgets anything.
    if walked.failed == 0
        && walked.limit.is_none()
        && let Err(e) = forget_unseen(st, dir, &walked).await
    {
        tracing::warn!("Library: files gone from a folder could not be forgotten: {e}");
        r.errors += 1;
    }
    let mut notes = Vec::new();
    if walked.failed > 0 {
        notes.push(format!("{} subfolder(s) could not be read.", walked.failed));
    }
    if failed_files > 0 {
        notes.push(format!("{failed_files} file(s) could not be read."));
    }
    if failed_books > 0 {
        notes.push(format!("{failed_books} book(s) could not be stored."));
    }
    if let Some(limit) = walked.limit {
        notes.push(limit.note());
    }
    status((!notes.is_empty()).then(|| notes.join(" ")).as_deref()).await;
}

/// After a complete listing of `dir`: the rows of its files that the listing no longer has (deleted,
/// moved or renamed upstream) go, and each book they held is checked by the minute tick (removed
/// when no other source holds it). Rows of a deeper listed folder are that folder's.
async fn forget_unseen(st: &AppState, dir: &LibraryDir, walked: &Walk) -> Result<(), Error> {
    let settings = st.settings.current();
    // The folder changed (removed, subfolders switched) during the pass: this listing is not its.
    if !settings.library.dirs.iter().any(|d| d == dir) {
        return Ok(());
    }
    let seen: HashSet<&str> = walked.files.iter().map(|f| f.path.as_str()).collect();
    let _w = st.library.lock().await;
    for row in st.store.library_files_of(&dir.account).await? {
        if seen.contains(row.path.as_str())
            || dir_of(&settings.library, &row.account, &row.path).is_none_or(|d| d.id != dir.id)
        {
            continue;
        }
        st.store.forget_library_file(&row.account, &row.path).await?;
        if let Some(sha) = &row.sha256 {
            lost_holder(st, sha).await?;
        }
    }
    Ok(())
}

/// A file no longer holds the bytes `sha`: their book is checked by the minute tick.
async fn lost_holder(st: &AppState, sha: &str) -> Result<(), Error> {
    if let Some(b) = st.store.book_by_sha(sha).await? {
        st.store.request_orphan_check(&b.book_id, now_ms(st)).await?;
    }
    Ok(())
}

/// The book files of a directory (and, with `subfolders`, of the folders below it).
#[derive(Default)]
struct Walk {
    files: Vec<RemoteFile>,
    /// Subfolders that could not be listed.
    failed: usize,
    /// The limit that was hit, if one was.
    limit: Option<Limit>,
    /// Folders queued so far (at most [`MAX_FOLDERS`]); each is listed once.
    folders: HashSet<String>,
}

impl Walk {
    fn add(&mut self, files: Vec<RemoteFile>) {
        for f in files {
            if hidden(&f.name) || ext_of(&f.name).is_none() {
                continue;
            }
            if self.files.len() >= MAX_FILES {
                self.limit = Some(Limit::Files);
                return;
            }
            self.files.push(f);
        }
    }
}

fn hidden(name: &str) -> bool {
    name.starts_with('.')
}

/// Queues the visible folders of `subs`, `depth` levels below the directory.
fn enqueue(w: &mut Walk, queue: &mut VecDeque<(String, usize)>, subs: Vec<String>, depth: usize) {
    for s in subs {
        if hidden(s.rsplit('/').next().unwrap_or(&s)) {
            continue;
        }
        if w.folders.contains(&s) {
            continue;
        }
        if depth > MAX_DEPTH {
            w.limit = Some(Limit::Depth);
            return;
        }
        if w.folders.len() >= MAX_FOLDERS {
            w.limit = Some(Limit::Folders);
            return;
        }
        w.folders.insert(s.clone());
        queue.push_back((s, depth));
    }
}

/// Breadth-first; a subfolder that cannot be listed is skipped, its siblings still are read.
async fn walk(dav: &Webdav, dir: &LibraryDir) -> Result<Walk, WebdavError> {
    let mut w = Walk::default();
    if !dir.subfolders {
        w.add(dav.list(&dir.path).await?);
        return Ok(w);
    }
    let mut queue = VecDeque::new();
    w.folders.insert(dir.path.clone());
    let (files, subs) = dav.list_entries(&dir.path).await?;
    w.add(files);
    enqueue(&mut w, &mut queue, subs, 1);
    while let Some((path, depth)) = queue.pop_front() {
        if w.files.len() >= MAX_FILES {
            w.limit = Some(Limit::Files);
            break;
        }
        match dav.list_entries(&path).await {
            Ok((files, subs)) => {
                w.add(files);
                enqueue(&mut w, &mut queue, subs, depth + 1);
            }
            Err(e) => {
                tracing::warn!("Library: a subfolder could not be read: {e}");
                w.failed += 1;
            }
        }
    }
    Ok(w)
}

/// A file in `blobs/tmp/`, removed when dropped unless taken.
struct Tmp(Option<PathBuf>);

impl Tmp {
    fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or(Path::new(""))
    }

    fn take(mut self) -> PathBuf {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        if let Some(p) = self.0.take()
            && let Err(e) = std::fs::remove_file(&p)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!("Library: a temporary download could not be removed: {e}");
        }
    }
}

fn content_type(ext: &str) -> &'static str {
    if ext == "pdf" { "application/pdf" } else { "application/epub+zip" }
}

/// Reads one listed file. The download runs without the work lock; storing, the file's row and
/// the old bytes' check run under it.
async fn mirror_file(st: &AppState, dav: &Webdav, account: &str, f: &RemoteFile) -> Result<Outcome, Fail> {
    let Some(ext) = ext_of(&f.name) else {
        return Ok(Outcome::Unchanged);
    };
    let size = i64::try_from(f.size).map_err(|_| Fail::Other("The file is too large.".into()))?;
    let modified = f.modified.and_then(|t| i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok());
    let old = st.store.library_file(account, &f.path).await?;
    if let Some(old) = &old {
        let same = match &f.etag {
            Some(e) => old.etag.as_deref() == Some(e.as_str()),
            None => old.modified == modified,
        };
        if old.size == size && same {
            return Ok(Outcome::Unchanged);
        }
    }
    // The bytes this file held until now (a changed file no longer holds them).
    let old_sha = old.as_ref().and_then(|o| o.sha256.clone());
    let row = |sha256: Option<String>, note: Option<&str>| FileRow {
        account: account.to_owned(),
        path: f.path.clone(),
        size,
        etag: f.etag.clone(),
        modified,
        sha256,
        note: note.map(str::to_owned),
        seen_at: now_ms(st),
    };
    // Writes the file's row; a changed file's old bytes are checked by the minute tick.
    let record = async |new: FileRow| -> Result<(), Error> {
        st.store.upsert_library_file(&new).await?;
        if let Some(o) = &old_sha
            && new.sha256.as_deref() != Some(o.as_str())
        {
            lost_holder(st, o).await?;
        }
        Ok(())
    };
    if f.size > MAX_BOOK {
        let _w = st.library.lock().await;
        record(row(None, Some("too_large"))).await?;
        return Ok(Outcome::Skipped);
    }
    // A file seen for the first time with the size and ETag of a known file is that file, moved or
    // renamed: not downloaded again.
    if old.is_none()
        && let Some(etag) = &f.etag
        && let Some(known) = st.store.file_by_size_etag(account, size, etag).await?
        && let Some(sha) = known.sha256
        && st.store.book_by_sha(&sha).await?.is_some()
    {
        let _w = st.library.lock().await;
        if st.store.book_by_sha(&sha).await?.is_some() {
            record(row(Some(sha), None)).await?;
            return Ok(Outcome::Skipped);
        }
    }

    let tmp = Tmp(Some(oss::tmp_path(st)));
    let (sha, len) = match download(dav, &f.path, f.size, tmp.path()).await? {
        Got::Done(sha, len) => (sha, len),
        // Changed while downloading (or still being uploaded): no row, so the next pass retries.
        Got::Changed => return Ok(Outcome::Skipped),
        Got::TooLarge => {
            let _w = st.library.lock().await;
            record(row(None, Some("too_large"))).await?;
            return Ok(Outcome::Skipped);
        }
    };
    let _w = st.library.lock().await;
    if st.store.is_hidden(&sha).await? {
        // Hidden by the owner: those bytes are never published again, from any folder.
        record(row(Some(sha), Some("hidden"))).await?;
        return Ok(Outcome::Skipped);
    }
    let source = BookSource::Webdav { account: account.to_owned(), path: f.path.clone() };
    match store_new_book(st, tmp.take(), &f.name, ext, &sha, len, source).await? {
        NewBook::Added(book) => {
            record(row(Some(sha), None)).await?;
            tracing::info!("Library: added {:?}", f.name);
            Ok(Outcome::New(book))
        }
        NewBook::Duplicate { existing: Existing::Book { .. }, .. } => {
            record(row(Some(sha), None)).await?;
            Ok(Outcome::Skipped)
        }
        // The tablet uploaded these bytes itself: they are in the library already.
        NewBook::Duplicate { existing: Existing::Tablet, .. } => {
            record(row(None, Some("on_tablet"))).await?;
            Ok(Outcome::Skipped)
        }
        NewBook::Invalid => {
            record(row(None, Some("invalid"))).await?;
            Ok(Outcome::Skipped)
        }
        NewBook::FingerprintTaken { .. } => {
            record(row(None, Some("fingerprint_taken"))).await?;
            Ok(Outcome::Skipped)
        }
    }
}

/// Where a new book comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookSource {
    /// A file in a WebDAV folder.
    Webdav { account: String, path: String },
    /// Uploaded in the web app.
    Upload,
}

/// The book that has a file's bytes already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Existing {
    /// A book of libreboox's journal.
    Book {
        book_id: String,
        /// A Remove, Hide or check waits for it.
        removing: bool,
        /// The tablet took it out of its cloud library.
        tablet_deleted: bool,
    },
    /// A book a tablet uploaded itself.
    Tablet,
}

/// What became of a file offered as a new book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewBook {
    /// Stored in the blob store and journalled (`stored`); not published yet.
    Added(Box<BookRow>),
    /// The same bytes are a book already.
    Duplicate { existing_name: String, existing: Existing },
    /// Not a valid EPUB or PDF.
    Invalid,
    /// Another book has the same fingerprint (the tablet's identity for a book).
    FingerprintTaken { existing_name: String },
}

/// One add at a time: the checks for the same bytes and fingerprint and the insert stay together.
static ADD: Mutex<()> = Mutex::const_new(());

/// The book (journalled or the tablet's) that has the bytes `sha` already.
async fn existing(st: &AppState, sha: &str) -> Result<Option<NewBook>, Error> {
    if let Some(b) = st.store.book_by_sha(sha).await? {
        let removing = st.store.book_removal_state(&b.book_id).await?.is_some();
        let tablet_deleted = st.store.book_flags(&b.book_id).await?.is_some_and(|f| f.tablet_deleted_at.is_some());
        return Ok(Some(NewBook::Duplicate {
            existing_name: b.name,
            existing: Existing::Book { book_id: b.book_id, removing, tablet_deleted },
        }));
    }
    if let Some(t) = st.store.tablet_book_by_sha(sha).await? {
        return Ok(Some(NewBook::Duplicate { existing_name: t.name, existing: Existing::Tablet }));
    }
    Ok(None)
}

/// Checks the downloaded or uploaded file `tmp` (in `blobs/tmp/`, SHA-256 `sha`, `len` bytes) and,
/// when it is a new valid book, stores it at its native OSS key and journals it as `stored`. `tmp`
/// is gone afterwards in every case. Bytes the tablet uploaded itself count as a book too.
pub(crate) async fn store_new_book(
    st: &AppState,
    tmp: PathBuf,
    name: &str,
    ext: &'static str,
    sha: &str,
    len: u64,
    source: BookSource,
) -> Result<NewBook, Error> {
    let tmp = Tmp(Some(tmp));
    let io = |e: std::io::Error| Error::from(oc_kit::OcError::internal(format!("a book file: {e}")));
    let book_size = i64::try_from(len).map_err(|_| oc_kit::OcError::internal("the file is too large"))?;
    let _add = ADD.lock().await;
    if let Some(dup) = existing(st, sha).await? {
        return Ok(dup);
    }
    let path = tmp.path().to_owned();
    let checked =
        tokio::task::spawn_blocking(
            move || {
                if looks_valid(&path, ext) { fingerprint(&path, len).map(Some) } else { Ok(None) }
            },
        )
        .await
        .map_err(|_| oc_kit::OcError::internal("the file check stopped"))?
        .map_err(io)?;
    let Some(fp) = checked else {
        return Ok(NewBook::Invalid);
    };
    if let Some(b) = st.store.book_by_fingerprint(&fp).await? {
        return Ok(NewBook::FingerprintTaken { existing_name: b.name });
    }
    if let Some(t) = st.store.tablet_book_by_hash_tag(&fp).await? {
        return Ok(NewBook::FingerprintTaken { existing_name: t.name });
    }
    let book_id = new_book_id();
    let key = native_key(st.store.uid(), &book_id, ext);
    let now = now_ms(st);
    // Noted first: a crash before the book's row leaves an object the sweep can name.
    st.store.add_pending_blob(&key, &book_id, now).await?;
    oss::store_own_file(st, &key, &tmp.take(), content_type(ext)).await?;
    let (account, path, from) = match source {
        BookSource::Webdav { account, path } => (account, path, SOURCE_WEBDAV),
        BookSource::Upload => (String::new(), String::new(), SOURCE_UPLOAD),
    };
    let book = BookRow {
        book_id: book_id.clone(),
        sha256: sha.to_owned(),
        fingerprint: fp,
        size: book_size,
        ext: ext.to_owned(),
        name: name.to_owned(),
        account,
        path,
        state: "stored".into(),
        error: None,
        published_at: None,
        created_at: now,
        updated_at: now,
    };
    let inserted = st.store.try_insert_book(&book, from).await;
    if !matches!(inserted, Ok(true)) {
        // Not journalled: the stored object would be no book's.
        if oss::delete_own_key(st, &key).await.is_ok() {
            let _ = st.store.drop_pending_blob(&key).await;
        }
    }
    match inserted {
        Ok(true) => Ok(NewBook::Added(Box::new(book))),
        // The same bytes were added at the same moment by another way in.
        Ok(false) => Ok(existing(st, sha).await?.unwrap_or(NewBook::Invalid)),
        Err(e) => Err(e),
    }
}

/// Publishes one stored book (metadata, commit, MESSAGE) through Sync Gateway; the caller holds
/// the work lock. A book whose record id is in use becomes `blocked`.
pub(crate) async fn publish_one(st: &AppState, b: &BookRow) -> Result<(), Error> {
    match Publisher::new(st).publish(b).await? {
        Published::Done => Ok(()),
        Published::Blocked => {
            tracing::warn!("Library: {:?} was not published: its record id is in use", b.name);
            Ok(())
        }
    }
}

/// Publishes a book the tablet deleted as a new book: a new id (the tablet's deleted record stays
/// as it is), libreboox's copy moved to the new id's key, the old id's objects deleted. `Ok(None)`
/// when the book is not one the tablet deleted.
pub async fn republish(st: &AppState, book_id: &str) -> Result<Option<BookRow>, Error> {
    let _w = st.library.lock().await;
    let Some(b) = st.store.book_by_id(book_id).await? else {
        return Ok(None);
    };
    if st.store.book_flags(book_id).await?.is_none_or(|f| f.tablet_deleted_at.is_none())
        || st.store.book_removal_state(book_id).await?.is_some()
    {
        return Ok(None);
    }
    let uid = st.store.uid().to_owned();
    let old_key = native_key(&uid, book_id, &b.ext);
    let Some((tmp, _)) = oss::copy_to_tmp(st, &old_key).await? else {
        return Err(oc_kit::OcError::internal("the book's file is missing").into());
    };
    let new_id = new_book_id();
    let key = native_key(&uid, &new_id, &b.ext);
    st.store.add_pending_blob(&key, &new_id, now_ms(st)).await?;
    oss::store_own_file(st, &key, &tmp, content_type(&b.ext)).await?;
    st.store.renew_book_id(book_id, &new_id).await?;
    st.store.drop_pending_blob(&key).await?;
    oss::delete_own_prefix(st, &format!("{uid}/reader/{book_id}/")).await?;
    let Some(fresh) = st.store.book_by_id(&new_id).await? else {
        return Ok(None);
    };
    if let Err(e) = publish_one(st, &fresh).await {
        // Stays `stored`: the next pass publishes it.
        tracing::warn!("Library: a book published again waits for the next check: {e}");
        st.library.check_now();
    }
    tracing::info!("Library: published {:?} again", fresh.name);
    st.store.book_by_id(&new_id).await
}

/// What [`download`] got.
enum Got {
    /// SHA-256 (hex) and length.
    Done(String, u64),
    /// The length is not the listed one: the file changed since the listing.
    Changed,
    /// The length was not listed and the body grew past [`MAX_BOOK`].
    TooLarge,
}

/// Streams the file into `dest` while hashing it. `listed` 0 means the listing gave no length:
/// then any length up to [`MAX_BOOK`] is taken. Never reads more than `listed + 1` (or
/// `MAX_BOOK + 1`) bytes.
async fn download(dav: &Webdav, path: &str, listed: u64, dest: &Path) -> Result<Got, Fail> {
    let unknown = listed == 0;
    let cap = if unknown { MAX_BOOK } else { listed.min(MAX_BOOK) };
    let mut resp = dav.get(path).await?;
    let mut out = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(dest).await?);
    let mut sha = Sha256::new();
    let mut n: u64 = 0;
    while let Some(chunk) = resp.chunk().await.map_err(WebdavError::from)? {
        n += chunk.len() as u64;
        if n > cap {
            return Ok(if unknown { Got::TooLarge } else { Got::Changed });
        }
        sha.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    out.into_inner().sync_all().await?;
    Ok(if unknown || n == listed { Got::Done(hex::encode(sha.finalize()), n) } else { Got::Changed })
}

// ---- Publishing ----

/// Publishes books through Sync Gateway; after one Gateway (or journal) failure it publishes
/// nothing more this pass.
struct Publisher<'a> {
    st: &'a AppState,
    uid: String,
    lang: Value,
    stopped: bool,
}

enum Published {
    Done,
    Blocked,
}

/// Whether the document `doc` at an id of `book`'s is libreboox's: it carries the marker, or
/// libreboox wrote the book's record (the tablet may drop fields it does not know).
pub(crate) async fn owns(st: &AppState, doc: &Value, book: &str) -> Result<bool, Error> {
    if doc.get(MARKER).and_then(Value::as_str) == Some(book) {
        return Ok(true);
    }
    st.store.is_own_book(book).await
}

impl<'a> Publisher<'a> {
    fn new(st: &'a AppState) -> Self {
        let uid = st.store.uid().to_owned();
        let lang = crate::boox::cluster::cluster(&st.cfg, &uid, &st.store.bucket())["lang"].clone();
        Self { st, uid, lang, stopped: false }
    }

    /// Publishes each book under the work lock, as the journal has it then (a removal may have
    /// taken it meanwhile).
    async fn publish_all(&mut self, books: &[BookRow], r: &mut PassReport) {
        if self.stopped {
            r.errors += books.len();
            return;
        }
        for (i, b) in books.iter().enumerate() {
            let _w = self.st.library.lock().await;
            let current = match self.st.store.book_by_id(&b.book_id).await {
                Ok(Some(c)) if matches!(c.state.as_str(), "stored" | "record" | "commit") => c,
                Ok(_) => continue,
                Err(e) => {
                    tracing::warn!("Library: publishing stopped until the next check: {e}");
                    self.stopped = true;
                    r.errors += books.len() - i;
                    return;
                }
            };
            match self.publish(&current).await {
                Ok(Published::Done) => {}
                Ok(Published::Blocked) => {
                    tracing::warn!("Library: {:?} was not published: its record id is in use", b.name);
                    r.errors += 1;
                }
                Err(e) => {
                    tracing::warn!("Library: publishing stopped until the next check: {e}");
                    self.stopped = true;
                    r.errors += books.len() - i;
                    return;
                }
            }
        }
    }

    /// Puts `doc` as `id` unless it exists; `false` when it exists and is not libreboox's.
    async fn put_new(&self, id: &str, doc: &Value, book: &str) -> Result<bool, Error> {
        match self.st.gateway.get_doc(id).await? {
            None => {
                self.st.gateway.put_doc(id, doc).await?;
                Ok(true)
            }
            Some(old) => owns(self.st, &old, book).await,
        }
    }

    /// Moves the book on from its state: stored → record → commit → published.
    async fn publish(&self, b: &BookRow) -> Result<Published, Error> {
        let (st, uid, book) = (self.st, self.uid.as_str(), b.book_id.as_str());
        let at = match b.published_at {
            Some(at) => at,
            None => {
                let at = now_ms(st);
                st.store.set_book_state(book, &b.state, None, Some(at)).await?;
                at
            }
        };
        let blocked = async || -> Result<Published, Error> {
            st.store.set_book_state(book, "blocked", Some("identity_in_use"), None).await?;
            Ok(Published::Blocked)
        };
        let mut state = b.state.as_str();
        if state == "stored" {
            let size = u64::try_from(b.size).unwrap_or(0);
            let doc = metadata_doc(uid, book, &b.name, &b.ext, size, &b.fingerprint, at);
            let id = format!("{uid}#{book}");
            match st.gateway.get_doc(&id).await? {
                None => {
                    // Noted before the write: the record is libreboox's even if the tablet later
                    // drops the marker.
                    st.store.add_own_book(book, now_ms(st)).await?;
                    st.gateway.put_doc(&id, &doc).await?;
                }
                Some(old) if owns(st, &old, book).await? => st.store.add_own_book(book, now_ms(st)).await?,
                Some(_) => return blocked().await,
            }
            st.store.set_book_state(book, "record", None, None).await?;
            state = "record";
        }
        if state == "record" {
            let (id, doc) = commit_doc(uid, book, at);
            if !self.put_new(&id, &doc, book).await? {
                return blocked().await;
            }
            st.store.set_book_state(book, "commit", None, None).await?;
            state = "commit";
        }
        if state == "commit" {
            let (id, doc) = message_doc(uid, book, &self.lang, at);
            if !self.put_new(&id, &doc, book).await? {
                return blocked().await;
            }
            st.store.set_book_state(book, "published", None, None).await?;
        }
        Ok(Published::Done)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;

    #[test]
    fn folders_capped_and_listed_once() {
        let mut w = Walk::default();
        let mut queue = VecDeque::new();
        let subs: Vec<String> = (0..MAX_FOLDERS + 5).map(|i| format!("a/f{i}")).collect();
        enqueue(&mut w, &mut queue, subs[..3].to_vec(), 1);
        // A folder listed again (a server answering twice) is not queued again.
        enqueue(&mut w, &mut queue, subs[..3].to_vec(), 1);
        assert_eq!(queue.len(), 3);
        assert!(w.limit.is_none());
        enqueue(&mut w, &mut queue, subs, 1);
        assert_eq!(queue.len(), MAX_FOLDERS);
        assert_eq!(w.limit, Some(Limit::Folders));
    }

    #[tokio::test]
    async fn tick_is_not_a_pass() {
        let m = Mirror::default();
        let tick = m.lock().await;
        assert!(m.running() && !m.pass_running());
        drop(tick);
        {
            let _flag = PassFlag::set(&m.0.in_pass);
            assert!(m.pass_running());
        }
        assert!(!m.pass_running());
    }

    /// "Check now" shows as checking from the click until its pass has run, also while the request
    /// waits for a minute tick to finish.
    #[tokio::test]
    async fn check_now_checking_until_pass_runs() {
        let m = Mirror::default();
        assert!(!m.checking());
        let tick = m.lock().await;
        m.check_now();
        assert!(m.checking(), "asked for, not started yet");
        drop(tick);
        {
            let _flag = PassFlag::set(&m.0.in_pass);
            m.pass_started();
            assert!(m.checking());
        }
        assert!(!m.checking());
    }

    #[tokio::test]
    async fn reschedule_moves_deadline_without_pass() {
        let m = Mirror::default();
        let ms = Arc::new(AtomicU64::new(60_000));
        let ended = tokio::time::Instant::now();
        let task = tokio::spawn({
            let (m, ms) = (m.clone(), ms.clone());
            async move { wait(&m, ended, || Duration::from_millis(ms.load(Ordering::SeqCst))).await }
        });
        // A reschedule with the same long interval keeps waiting.
        m.reschedule();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished());
        // A shorter interval whose deadline has passed ends the wait at once.
        ms.store(50, Ordering::SeqCst);
        m.reschedule();
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert!(!m.running());
    }
}
