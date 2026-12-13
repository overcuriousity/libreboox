//! The library mirror (phase 3c): copies the EPUB and PDF files of the owner's WebDAV directories
//! into the tablet's cloud library. One way only: libreboox sends PROPFIND and GET, nothing else.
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
//! Logs carry file names and error kinds, never URLs or passwords.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify};

use super::book::{
    MARKER, commit_doc, ext_of, fingerprint, looks_valid, message_doc, metadata_doc, native_key, new_book_id,
};
use crate::app::AppState;
use crate::boox::oss;
use crate::error::Error;
use crate::settings::{Integrations, LibraryDir};
use crate::store::library::{BookRow, FileRow};
use crate::webdav::{RemoteFile, Webdav, WebdavError, secret_id};

/// A larger file is skipped (`too_large`).
pub const MAX_BOOK: u64 = 512 * 1024 * 1024;
/// Folders deeper than this below a directory are not read (with "Include subfolders").
pub const MAX_DEPTH: usize = 10;
/// At most this many book files per directory and pass.
pub const MAX_FILES: usize = 10_000;
/// A directory's status after a limit was hit; not an error.
pub const LIMIT_NOTE: &str = "Stopped at the limit.";

/// Whether a directory status is only a note (a limit, or unreadable subfolders or files), not a
/// failing listing. The texts are the ones [`mirror_dir`] writes.
pub fn is_note(status: &str) -> bool {
    let rest = status.replace(LIMIT_NOTE, "");
    let mut sentences = rest.split('.').map(str::trim).filter(|s| !s.is_empty()).peekable();
    let some = sentences.peek().is_some() || status.contains(LIMIT_NOTE);
    some && sentences.all(|s| {
        s.strip_suffix("could not be read").is_some_and(|h| {
            h.trim_end().split_once(' ').is_some_and(|(n, what)| {
                n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() && matches!(what, "subfolder(s)" | "file(s)")
            })
        })
    })
}

/// The mirror's handle in [`AppState`]: "check now" and the one-pass-at-a-time lock.
#[derive(Clone, Default)]
pub struct Mirror(Arc<Inner>);

#[derive(Default)]
struct Inner {
    wake: Notify,
    pass: Mutex<()>,
}

impl Mirror {
    /// Ends the current wait of [`run`]: a pass starts now, or right after the running one.
    pub fn check_now(&self) {
        self.0.wake.notify_one();
    }

    /// Whether a pass is running.
    pub fn running(&self) -> bool {
        self.0.pass.try_lock().is_err()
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
pub async fn run(st: AppState) {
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
        let minutes = u64::from(st.settings.current().library.poll_minutes);
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(minutes * 60)) => {}
            () = st.library.0.wake.notified() => {}
        }
    }
}

/// One pass over every directory. Waits while another pass runs.
pub async fn pass(st: &AppState) -> PassReport {
    let _one = st.library.0.pass.lock().await;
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
        mirror_dir(st, &settings, dir, &mut r, &mut new).await;
    }
    if !new.is_empty() {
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
    New(String),
    Skipped,
    Unchanged,
}

async fn client(st: &AppState, settings: &Integrations, account: &str) -> Result<Webdav, String> {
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
    let mut failed_files = 0;
    for f in &walked.files {
        match mirror_file(st, &dav, &dir.account, f).await {
            Ok(Outcome::New(id)) => {
                r.new_books += 1;
                new.push(id);
            }
            Ok(Outcome::Skipped) => r.skipped += 1,
            Ok(Outcome::Unchanged) => {}
            Err(e) => {
                tracing::warn!("Library: {:?} could not be read: {e}", f.name);
                r.errors += 1;
                failed_files += 1;
            }
        }
    }
    let mut notes = Vec::new();
    if walked.failed > 0 {
        notes.push(format!("{} subfolder(s) could not be read.", walked.failed));
    }
    if failed_files > 0 {
        notes.push(format!("{failed_files} file(s) could not be read."));
    }
    if walked.limited {
        notes.push(LIMIT_NOTE.to_owned());
    }
    status((!notes.is_empty()).then(|| notes.join(" ")).as_deref()).await;
}

/// The book files of a directory (and, with `subfolders`, of the folders below it).
#[derive(Default)]
struct Walk {
    files: Vec<RemoteFile>,
    /// Subfolders that could not be listed.
    failed: usize,
    /// A depth or file limit was hit.
    limited: bool,
}

impl Walk {
    fn add(&mut self, files: Vec<RemoteFile>) {
        for f in files {
            if hidden(&f.name) || ext_of(&f.name).is_none() {
                continue;
            }
            if self.files.len() >= MAX_FILES {
                self.limited = true;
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
        if depth > MAX_DEPTH {
            w.limited = true;
            return;
        }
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
    let (files, subs) = dav.list_entries(&dir.path).await?;
    w.add(files);
    enqueue(&mut w, &mut queue, subs, 1);
    while let Some((path, depth)) = queue.pop_front() {
        if w.files.len() >= MAX_FILES {
            w.limited = true;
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

async fn mirror_file(st: &AppState, dav: &Webdav, account: &str, f: &RemoteFile) -> Result<Outcome, Fail> {
    let Some(ext) = ext_of(&f.name) else {
        return Ok(Outcome::Unchanged);
    };
    let size = i64::try_from(f.size).map_err(|_| Fail::Other("The file is too large.".into()))?;
    let modified = f.modified.and_then(|t| i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok());
    if let Some(old) = st.store.library_file(account, &f.path).await? {
        let same = match &f.etag {
            Some(e) => old.etag.as_deref() == Some(e.as_str()),
            None => old.modified == modified,
        };
        if old.size == size && same {
            return Ok(Outcome::Unchanged);
        }
    }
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
    if f.size > MAX_BOOK {
        st.store.upsert_library_file(&row(None, Some("too_large"))).await?;
        return Ok(Outcome::Skipped);
    }

    let tmp = Tmp(Some(oss::tmp_path(st)));
    let Some(sha) = download(dav, &f.path, f.size, tmp.path()).await? else {
        // Changed while downloading (or still being uploaded): no row, so the next pass retries.
        return Ok(Outcome::Skipped);
    };
    if st.store.book_by_sha(&sha).await?.is_some() {
        st.store.upsert_library_file(&row(Some(sha), None)).await?;
        return Ok(Outcome::Skipped);
    }
    let (path, len) = (tmp.path().to_owned(), f.size);
    let checked =
        tokio::task::spawn_blocking(
            move || {
                if looks_valid(&path, ext) { fingerprint(&path, len).map(Some) } else { Ok(None) }
            },
        )
        .await
        .map_err(|_| Fail::Other("The file check stopped.".into()))??;
    let Some(fp) = checked else {
        st.store.upsert_library_file(&row(None, Some("invalid"))).await?;
        return Ok(Outcome::Skipped);
    };
    if st.store.book_by_fingerprint(&fp).await?.is_some() {
        st.store.upsert_library_file(&row(None, Some("fingerprint_taken"))).await?;
        return Ok(Outcome::Skipped);
    }

    let book_id = new_book_id();
    let key = native_key(st.store.uid(), &book_id, ext);
    oss::store_own_file(st, &key, &tmp.take(), content_type(ext)).await?;
    let now = now_ms(st);
    st.store
        .insert_book(&BookRow {
            book_id: book_id.clone(),
            sha256: sha.clone(),
            fingerprint: fp,
            size,
            ext: ext.to_owned(),
            name: f.name.clone(),
            account: account.to_owned(),
            path: f.path.clone(),
            state: "stored".into(),
            error: None,
            published_at: None,
            created_at: now,
            updated_at: now,
        })
        .await?;
    st.store.upsert_library_file(&row(Some(sha), None)).await?;
    tracing::info!("Library: added {:?}", f.name);
    Ok(Outcome::New(book_id))
}

/// Streams the file into `dest` while hashing it. `None` when its length is not `listed` (it
/// changed since the listing); never reads more than `listed + 1` bytes (`listed` ≤ [`MAX_BOOK`]).
async fn download(dav: &Webdav, path: &str, listed: u64, dest: &Path) -> Result<Option<String>, Fail> {
    let mut resp = dav.get(path).await?;
    let mut out = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(dest).await?);
    let mut sha = Sha256::new();
    let mut n: u64 = 0;
    while let Some(chunk) = resp.chunk().await.map_err(WebdavError::from)? {
        n += chunk.len() as u64;
        if n > listed.min(MAX_BOOK) {
            return Ok(None);
        }
        sha.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    out.into_inner().sync_all().await?;
    Ok((n == listed).then(|| hex::encode(sha.finalize())))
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

impl<'a> Publisher<'a> {
    fn new(st: &'a AppState) -> Self {
        let uid = st.store.uid().to_owned();
        let lang = crate::boox::cluster::cluster(&st.cfg, &uid, &st.store.bucket())["lang"].clone();
        Self { st, uid, lang, stopped: false }
    }

    async fn publish_all(&mut self, books: &[BookRow], r: &mut PassReport) {
        if self.stopped {
            r.errors += books.len();
            return;
        }
        for (i, b) in books.iter().enumerate() {
            match self.publish(b).await {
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

    /// Puts `doc` as `id` unless it exists; `false` when it exists without our marker for `book`.
    async fn put_new(&self, id: &str, doc: &Value, book: &str) -> Result<bool, Error> {
        match self.st.gateway.get_doc(id).await? {
            None => {
                self.st.gateway.put_doc(id, doc).await?;
                Ok(true)
            }
            Some(old) => Ok(old.get(MARKER).and_then(Value::as_str) == Some(book)),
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
            if !self.put_new(&format!("{uid}#{book}"), &doc, book).await? {
                return blocked().await;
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
