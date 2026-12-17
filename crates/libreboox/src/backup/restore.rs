//! Restore. Part 1: take an uploaded backup, check it as hostile input, and stage it under
//! `<data_dir>/restore/staged/`; nothing of the running server is touched. Part 2 ([`start`]):
//! replace the Gateway documents and restart. Part 3 ([`apply_pending`], at start): swap the
//! database and files, keep this server's sign-in, or put everything back.
//!
//! Layout of `<data_dir>/restore/`: `upload.tar` while the upload is checked; `staged/` once it
//! passed; later steps add `previous-gateway.jsonl`, `ready`, `previous/` (the server's own
//! database and files during the swap), `applied` (the swap worked, cleanup pending), and the
//! result for the page: `done.json` or `failed.txt`.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::FORMAT;
use super::archive::{Header, Manifest};
use super::gateway_docs;
use crate::app::AppState;
use crate::config::Config;
use crate::error::Error;

/// The largest backup the upload route takes.
pub const RESTORE_MAX: usize = 64 << 30;

const INCOMPLETE: &str = "The upload is incomplete or not a libreboox backup.";
/// `header.json` and `manifest.json` are read into memory: these are their limits.
const HEADER_MAX: u64 = 64 << 10;
const MANIFEST_MAX: u64 = 64 << 20;

/// What a staged backup holds, for the owner to confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub created_at: i64,
    pub public_url: String,
    pub libreboox_version: String,
    pub documents: u64,
    pub books: u64,
    pub templates: u64,
    /// The size of the files in the backup.
    pub bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("A backup or a restore is already running.")]
    Busy,
    /// The archive is not acceptable; the message says why.
    #[error("{0}")]
    Refused(String),
    #[error("The server could not store the backup: {0}")]
    Io(#[from] io::Error),
}

impl IntoResponse for RestoreError {
    fn into_response(self) -> Response {
        let status = match self {
            // 422, so the page shows the sentence (htmx swaps no other 4xx).
            Self::Busy | Self::Refused(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, self.to_string()).into_response()
    }
}

fn refused(why: &str) -> RestoreError {
    RestoreError::Refused(why.to_owned())
}

fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("restore")
}

/// Deletes `restore/` but for the result of the last restore (`done.json`, `failed.txt`).
pub fn discard(data_dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir(data_dir)) else { return };
    for e in read.flatten() {
        let name = e.file_name();
        // The result of the last restore, the only copy of the old documents if putting them
        // back failed, and the markers of a swap the next start finishes.
        if ["done.json", "failed.txt", COPY, "ready", "applied", "previous"].iter().any(|k| name == *k) {
            continue;
        }
        let p = e.path();
        let gone = if e.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        if let Err(err) = gone {
            tracing::warn!("Could not delete a leftover of the restore directory: {err}");
        }
    }
    // Only an empty directory goes: `done.json` and `failed.txt` stay.
    let _ = std::fs::remove_dir(dir(data_dir));
}

/// A restore swapped or about to be swapped at the next start (`ready` or `applied`): its files
/// are not to be touched until then.
fn unfinished(data_dir: &Path) -> bool {
    let root = dir(data_dir);
    root.join("ready").exists() || root.join("applied").exists()
}

/// Refuses while [`unfinished`]: an upload or a cancel must wait for the restart.
pub fn refuse_unfinished(data_dir: &Path) -> Result<(), RestoreError> {
    if unfinished(data_dir) {
        return Err(refused("The last restore is not finished yet. Restart libreboox first."));
    }
    Ok(())
}

/// The summary of the backup waiting under `restore/staged/`, if there is a complete one.
pub fn staged(data_dir: &Path) -> Option<Summary> {
    let staged = dir(data_dir).join("staged");
    let header: Header = serde_json::from_slice(&std::fs::read(staged.join("header.json")).ok()?).ok()?;
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(staged.join("manifest.json")).ok()?).ok()?;
    Some(summary(&header, &manifest))
}

fn summary(header: &Header, manifest: &Manifest) -> Summary {
    Summary {
        created_at: header.created_at,
        public_url: header.public_url.clone(),
        libreboox_version: header.libreboox_version.clone(),
        documents: manifest.documents,
        books: manifest.books,
        templates: manifest.templates,
        bytes: manifest.entries.iter().map(|e| e.size).sum(),
    }
}

/// The restore lock, plus the duty to delete `restore/` when it is let go without a staged
/// backup: after a refusal, a failure or a dropped request. The cleanup runs before the lock is
/// released, and the lock travels into the blocking extraction, so no thread still writes into
/// `restore/` once somebody else holds the lock.
struct Held {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    data_dir: PathBuf,
    armed: bool,
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.armed {
            discard(&self.data_dir);
        }
    }
}

/// Takes the upload, checks it and stages it. Fails with `Busy` while a backup or restore runs.
/// A refusal, a failure or a dropped request leaves nothing of the upload behind. `content_length`
/// is the request's, if it sent one.
pub async fn receive<E: std::fmt::Display>(
    st: &AppState,
    upload: impl Stream<Item = Result<Bytes, E>>,
    content_length: Option<u64>,
) -> Result<Summary, RestoreError> {
    receive_with_free(st, upload, content_length, free_space(st.store.data_dir())).await
}

/// [`receive`] with the free disk space given, so a test need not fill a disk.
#[doc(hidden)]
pub async fn receive_with_free<E: std::fmt::Display>(
    st: &AppState,
    upload: impl Stream<Item = Result<Bytes, E>>,
    content_length: Option<u64>,
    free: Option<u64>,
) -> Result<Summary, RestoreError> {
    let guard = st.backup.running.clone().try_lock_owned().map_err(|_| RestoreError::Busy)?;
    let data_dir = st.store.data_dir().to_path_buf();
    refuse_unfinished(&data_dir)?;
    let held = Held { _guard: guard, data_dir: data_dir.clone(), armed: true };
    discard(&data_dir);
    stage(held, upload, content_length, free).await
}

fn no_space(need: u64) -> RestoreError {
    RestoreError::Refused(format!("Not enough free disk space: the restore needs about {}.", human(need)))
}

async fn stage<E: std::fmt::Display>(
    held: Held,
    upload: impl Stream<Item = Result<Bytes, E>>,
    content_length: Option<u64>,
    free: Option<u64>,
) -> Result<Summary, RestoreError> {
    let data_dir = held.data_dir.clone();
    // The upload, its staged copy and the export of what is on the server now.
    if let (Some(len), Some(free)) = (content_length, free)
        && free < len.saturating_mul(3)
    {
        return Err(no_space(len.saturating_mul(3)));
    }
    // While streaming, stop before the disk is full: a margin of 5 %, at most 1 GiB, stays free.
    let limit = free.map(|f| f - (f / 20).min(1 << 30));
    let root = dir(&data_dir);
    tokio::fs::create_dir_all(&root).await?;
    let tar_path = root.join("upload.tar");
    let mut out = tokio::io::BufWriter::new(tokio::fs::File::create(&tar_path).await?);
    let mut size = 0u64;
    let mut upload = std::pin::pin!(upload);
    while let Some(chunk) = upload.next().await {
        // The message names no detail of the stream: it could echo the request.
        let chunk = chunk.map_err(|_| refused("The upload broke off. Try again."))?;
        size += chunk.len() as u64;
        if limit.is_some_and(|l| size > l) {
            return Err(no_space(size.saturating_mul(3)));
        }
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    drop(out);
    if size == 0 {
        return Err(refused("Choose the backup file to upload."));
    }
    // The staged copy and the export of what is on the server now, as an estimate.
    let need = size.saturating_mul(2);
    if let Some(free) = free_space(&data_dir)
        && free < need
    {
        return Err(no_space(need));
    }

    let (src, staging) = (tar_path.clone(), root.join("staging"));
    // The lock goes into the thread and comes back with the result.
    let (mut held, extracted) = tokio::task::spawn_blocking(move || {
        let r = extract(&src, &staging);
        (held, r)
    })
    .await
    .map_err(|e| RestoreError::Io(io::Error::other(e)))?;
    let (header, manifest) = extracted?;
    check_snapshot(&root.join("staging/libreboox.sqlite")).await?;
    // Staged in one step: a `staged/` that exists has passed every check.
    tokio::fs::rename(root.join("staging"), root.join("staged")).await?;
    if let Err(e) = tokio::fs::remove_file(&tar_path).await {
        tracing::warn!("Could not delete the uploaded archive: {e}");
    }
    held.armed = false;
    Ok(summary(&header, &manifest))
}

/// Part 2: replaces the Gateway documents with the staged backup's, marks the restore ready and
/// asks the process to restart (`main` exits on `restart`). Answers once the restore began: the
/// work runs in a task of its own that holds the restore lock and the library's work lock, so
/// neither the request's timeout nor a dropped request stops it half way. On success both locks
/// stay held until the process exits. A failure puts the previous documents back, changes nothing
/// else, and leaves its reason in `failed.txt` for the page.
pub async fn start(st: &AppState, confirm: &str) -> Result<(), RestoreError> {
    if confirm != "restore" {
        return Err(refused("Type restore to confirm."));
    }
    let guard = st.backup.running.clone().try_lock_owned().map_err(|_| RestoreError::Busy)?;
    let data_dir = st.store.data_dir().to_path_buf();
    // Checked under the lock: no upload can swap the staged backup after this.
    if staged(&data_dir).is_none() {
        return Err(refused("There is no checked backup to restore. Upload it again."));
    }
    // The only copy of the old documents, left by a restore that could not put them back.
    if dir(&data_dir).join(COPY).exists() {
        return Err(refused(
            "A previous restore could not put the synced documents back; they are kept in restore/previous-gateway.jsonl. Restart libreboox to retry putting them back.",
        ));
    }
    // The result of an earlier restore would hide this one's.
    for old in ["done.json", "failed.txt"] {
        let _ = std::fs::remove_file(dir(&data_dir).join(old));
    }
    // Tablets are turned away and open tunnels end before the first Gateway call.
    st.backup.begin_restore();
    let st = st.clone();
    tokio::spawn(async move {
        let _work = st.library.lock().await;
        match swap_gateway(&st, &data_dir).await {
            Ok(()) => {
                st.backup.restart.notify_one();
                // Until the process exits, nothing may take either lock.
                let _kept = guard;
                std::future::pending::<()>().await;
            }
            Err(Stopped { step, text }) => {
                tracing::warn!("Restore failed while {step}");
                let path = dir(&data_dir).join("failed.txt");
                let written = tokio::task::spawn_blocking(move || write_atomic(&path, text.as_bytes()))
                    .await
                    .map_err(io::Error::other)
                    .and_then(|r| r);
                if let Err(e) = written {
                    tracing::warn!("Restore: could not record the failure ({})", e.kind());
                }
                // Only now: the page polls until `restoring` ends, then reads `failed.txt`.
                st.backup.end_restore();
            }
        }
    });
    Ok(())
}

/// Why the Gateway swap stopped: the step for the log, the text for the page.
struct Stopped {
    step: &'static str,
    text: String,
}

/// Steps 2 and 3 of the restore: export, remove the device users, replace, mark `ready`. On an
/// error the restore directory holds no `ready`, and no `previous-gateway.jsonl` unless putting the
/// previous documents back failed too (then it is their only copy).
async fn swap_gateway(st: &AppState, data_dir: &Path) -> Result<(), Stopped> {
    let root = dir(data_dir);
    let (previous, ready) = (root.join(COPY), root.join("ready"));
    let stopped = |step, e: &dyn std::fmt::Display| Stopped {
        step,
        text: format!(
            "Restore failed while writing the synced documents: {e}. The server is as it was before; a tablet whose sign-in was removed signs in again by itself."
        ),
    };
    if let Err(e) = export_copy(&st.gateway, &root).await {
        let _ = tokio::fs::remove_file(&previous).await;
        return Err(stopped("copying the synced documents", &e));
    }
    let removed = async {
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM device")
            .fetch_all(st.store.pool())
            .await
            .map_err(|_| crate::error::Error::Config("The devices could not be read.".into()))?;
        for id in ids {
            st.gateway.delete_user(&crate::gateway::principal(&id)).await?;
        }
        Ok::<_, crate::error::Error>(())
    }
    .await;
    if let Err(e) = removed {
        let _ = tokio::fs::remove_file(&previous).await;
        return Err(stopped("removing the tablets' Gateway sign-ins", &e));
    }
    let replaced = async {
        gateway_docs::replace_with(&st.gateway, &root.join("staged/gateway/docs.jsonl")).await?;
        let marker = ready.clone();
        tokio::task::spawn_blocking(move || write_atomic(&marker, b""))
            .await
            .map_err(io::Error::other)
            .and_then(|r| r)
            .map_err(|_| crate::error::Error::Config("The restore marker could not be written.".into()))
    }
    .await;
    if let Err(e) = replaced {
        let _ = tokio::fs::remove_file(&ready).await;
        return match gateway_docs::replace_with(&st.gateway, &previous).await {
            Ok(_) => {
                let _ = tokio::fs::remove_file(&previous).await;
                Err(stopped("replacing the synced documents", &e))
            }
            // The copy stays: it is all that is left of the old documents. The next start puts
            // them back.
            Err(back) => Err(Stopped {
                step: "replacing the synced documents, and putting the previous ones back",
                text: format!(
                    "Restore failed while writing the synced documents: {e}. Putting the previous documents back failed too: {back}. They are kept; restart libreboox to put them back."
                ),
            }),
        };
    }
    Ok(())
}

/// Exports the Gateway's documents to `previous-gateway.jsonl`. The name appears only once the
/// export is complete and on disk: a copy under that name is always whole.
async fn export_copy(gw: &crate::gateway::Client, root: &Path) -> Result<(), Error> {
    let (tmp, copy) = (root.join(COPY_TMP), root.join(COPY));
    let exported = gateway_docs::export_to(gw, &tmp).await;
    let committed = match exported {
        Ok(_) => tokio::task::spawn_blocking(move || {
            File::open(&tmp)?.sync_all()?;
            std::fs::rename(&tmp, &copy)?;
            sync_dir(&copy)
        })
        .await
        .map_err(io::Error::other)
        .and_then(|r| r)
        .map_err(|_| Error::Config("The copy of the synced documents could not be written.".into())),
        Err(e) => Err(e),
    };
    if committed.is_err() {
        let _ = std::fs::remove_file(root.join(COPY_TMP));
    }
    committed
}

/// The previous Gateway documents, kept until a restore is finished or undone.
const COPY: &str = "previous-gateway.jsonl";
/// [`COPY`] while it is written; never acted on.
const COPY_TMP: &str = "previous-gateway.jsonl.tmp";

/// Bytes the server may still write to the data directory's file system; `None` if unknown.
fn free_space(data_dir: &Path) -> Option<u64> {
    let v = rustix::fs::statvfs(data_dir).ok()?;
    Some(v.f_bavail.saturating_mul(v.f_frsize))
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// The snapshot opens as SQLite and has one `identity` row. The file is untrusted: views and
/// triggers in it must not run, so `identity` has to be a plain table before it is read.
async fn check_snapshot(path: &Path) -> Result<(), RestoreError> {
    use sqlx::{ConnectOptions, Connection};
    let bad = || refused(INCOMPLETE);
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(true)
        .connect()
        .await
        .map_err(|_| bad())?;
    let checked = async {
        sqlx::query("PRAGMA trusted_schema = OFF").execute(&mut conn).await?;
        let kind: Option<String> = sqlx::query_scalar("SELECT type FROM sqlite_schema WHERE name = 'identity'")
            .fetch_optional(&mut conn)
            .await?;
        if kind.as_deref() != Some("table") {
            return Ok(false);
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM identity").fetch_one(&mut conn).await?;
        Ok::<_, sqlx::Error>(rows == 1)
    }
    .await;
    let _ = conn.close().await;
    if checked.map_err(|_| bad())? { Ok(()) } else { Err(bad()) }
}

/// Dotted integers, each part's leading digits: "0.12.3-rc1" is [0, 12, 3].
fn version(v: &str) -> Option<Vec<u64>> {
    v.split('.')
        .map(|p| {
            let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

fn newer(backup: &str, running: &str) -> Option<bool> {
    let (mut a, mut b) = (version(backup)?, version(running)?);
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    Some(a > b)
}

/// Counts and hashes what is written.
struct Sink<W> {
    inner: W,
    sha: Sha256,
    bytes: u64,
}

impl<W: Write> Write for Sink<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.sha.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The path of an entry if it is one the layout names, else why not. Names only: it touches no
/// file.
fn allowed(raw: &[u8]) -> Result<String, RestoreError> {
    let unsafe_path = || refused("The backup holds an unsafe file path and was not restored.");
    let path = std::str::from_utf8(raw).map_err(|_| unsafe_path())?;
    if path.contains(['\0', '\\']) || path.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return Err(unsafe_path());
    }
    let parts: Vec<&str> = path.split('/').collect();
    let known = matches!(path, "header.json" | "manifest.json" | "libreboox.sqlite" | "gateway/docs.jsonl")
        || (parts.len() >= 3 && parts[0] == "files" && matches!(parts[1], "blobs" | "templates" | "ai-files"));
    if known {
        Ok(path.to_owned())
    } else {
        Err(refused("The backup holds a file that is not part of a libreboox backup."))
    }
}

/// A read or copy error that comes from a short or broken archive rather than from this disk.
fn truncated(e: &io::Error) -> bool {
    !matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded | io::ErrorKind::PermissionDenied)
}

/// Reads the whole of a small entry, at most `max` bytes.
fn read_small(entry: impl Read, max: u64) -> Result<Vec<u8>, RestoreError> {
    let mut v = Vec::new();
    entry.take(max + 1).read_to_end(&mut v).map_err(|e| if truncated(&e) { refused(INCOMPLETE) } else { e.into() })?;
    if v.len() as u64 > max {
        return Err(refused(INCOMPLETE));
    }
    Ok(v)
}

/// The largest GNU long-name entry accepted: a path is at most a few hundred bytes.
const LONG_NAME_MAX: u64 = 4096;

/// Blocking. Reads only the 512-byte headers of the archive and refuses any entry the tar reader
/// would load whole into memory (PAX, long links) or that is not a plain file: the reader reads a
/// GNU long-name or PAX entry fully before any check of ours, whatever size it claims.
fn prescan(tar_path: &Path) -> Result<(), RestoreError> {
    use std::io::{Seek, SeekFrom};
    let incomplete = || refused(INCOMPLETE);
    let mut f = File::open(tar_path)?;
    let len = f.metadata()?.len();
    let mut at = 0u64;
    let mut block = [0u8; 512];
    while at < len {
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut block).map_err(|_| incomplete())?;
        if block.iter().all(|b| *b == 0) {
            return Ok(());
        }
        // A size in base-256 (high bit set) is for sizes no backup has: refused with the rest.
        let size = std::str::from_utf8(&block[124..136])
            .ok()
            .and_then(|s| u64::from_str_radix(s.trim_matches(|c| c == '\0' || c == ' '), 8).ok())
            .ok_or_else(incomplete)?;
        match block[156] {
            b'0' | 0 => {}
            b'L' if size <= LONG_NAME_MAX => {}
            _ => return Err(incomplete()),
        }
        at = at.saturating_add(512).saturating_add(size.div_ceil(512).saturating_mul(512));
    }
    Ok(())
}

/// Blocking. Unpacks `tar_path` into the new directory `staging`, refusing anything outside the
/// layout, then checks the manifest against what was written.
fn extract(tar_path: &Path, staging: &Path) -> Result<(Header, Manifest), RestoreError> {
    let incomplete = || refused(INCOMPLETE);
    prescan(tar_path)?;
    std::fs::create_dir(staging)?;
    let mut archive = tar::Archive::new(io::BufReader::new(File::open(tar_path)?));
    let entries = archive.entries().map_err(|_| incomplete())?;
    let mut written: HashMap<String, (u64, String)> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let (mut header, mut manifest) = (None, None);
    for (i, entry) in entries.enumerate() {
        let mut entry = entry.map_err(|_| incomplete())?;
        // Link, directory, device, pax or anything else but a plain file.
        if entry.header().entry_type() != tar::EntryType::Regular {
            return Err(refused("The backup holds something other than plain files and was not restored."));
        }
        let path = allowed(&entry.path_bytes())?;
        if !seen.insert(path.clone()) {
            return Err(refused("The backup holds the same file twice."));
        }
        if i == 0 && path != "header.json" {
            return Err(incomplete());
        }
        if i > 0 && path == "header.json" {
            return Err(incomplete());
        }
        match path.as_str() {
            "header.json" => {
                let bytes = read_small(&mut entry, HEADER_MAX)?;
                let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| incomplete())?;
                if v.get("format").and_then(serde_json::Value::as_u64) != Some(u64::from(FORMAT)) {
                    return Err(refused("This backup's format is not known to this libreboox."));
                }
                let h: Header = serde_json::from_value(v).map_err(|_| incomplete())?;
                match newer(&h.libreboox_version, env!("CARGO_PKG_VERSION")) {
                    None => return Err(incomplete()),
                    Some(true) => {
                        return Err(RestoreError::Refused(format!(
                            "This backup comes from a newer libreboox ({}). Update this server first.",
                            h.libreboox_version.chars().take(40).collect::<String>()
                        )));
                    }
                    Some(false) => {}
                }
                std::fs::write(staging.join("header.json"), &bytes)?;
                header = Some(h);
            }
            "manifest.json" => {
                let bytes = read_small(&mut entry, MANIFEST_MAX)?;
                manifest = Some(serde_json::from_slice::<Manifest>(&bytes).map_err(|_| incomplete())?);
                std::fs::write(staging.join("manifest.json"), &bytes)?;
            }
            _ => {
                let dest = staging.join(&path);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(clash)?;
                }
                let file = File::options().write(true).create_new(true).open(&dest).map_err(clash)?;
                let mut sink = Sink { inner: io::BufWriter::new(file), sha: Sha256::new(), bytes: 0 };
                io::copy(&mut entry, &mut sink).map_err(|e| if truncated(&e) { incomplete() } else { e.into() })?;
                sink.flush()?;
                written.insert(path, (sink.bytes, hex::encode(sink.sha.finalize())));
            }
        }
    }
    let (Some(header), Some(manifest)) = (header, manifest) else { return Err(incomplete()) };
    if !written.contains_key("libreboox.sqlite") || !written.contains_key("gateway/docs.jsonl") {
        return Err(incomplete());
    }
    let mismatch = || refused("The backup is damaged: a file in it does not match its checksum.");
    let mut listed = HashSet::new();
    for e in &manifest.entries {
        if !listed.insert(e.path.as_str()) {
            return Err(mismatch());
        }
        match written.get(&e.path) {
            Some((size, sha)) if *size == e.size && sha.eq_ignore_ascii_case(&e.sha256) => {}
            _ => return Err(mismatch()),
        }
    }
    if listed.len() != written.len() {
        return Err(mismatch());
    }
    Ok((header, manifest))
}

/// A name that is both a file and a folder in the archive, or similar, is a bad archive.
fn clash(e: io::Error) -> RestoreError {
    match e.kind() {
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory => {
            refused("The backup holds a file name that clashes with another.")
        }
        _ => e.into(),
    }
}

// ---- Part 3: at start, the staged backup takes the place of the database and files ----

/// What the last restore came to, for the Backup page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    None,
    Restored {
        created_at: i64,
    },
    /// The text the page shows.
    Failed(String),
}

/// `restore/done.json`, and `restore/applied` before it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Done {
    created_at: i64,
    public_url_changed: bool,
}

/// What a restore swaps, relative to the data directory, with its place under `staged/` (the
/// database's `-wal` and `-shm` have none).
const SWAPPED: [(&str, Option<&str>); 6] = [
    ("libreboox.sqlite", Some("libreboox.sqlite")),
    ("libreboox.sqlite-wal", None),
    ("libreboox.sqlite-shm", None),
    ("blobs", Some("files/blobs")),
    ("templates", Some("files/templates")),
    ("ai-files", Some("files/ai-files")),
];

/// In `previous/` once everything of the server was moved there: from then on, what is in the
/// data directory came from the backup.
const MOVED_ASIDE: &str = ".complete";

/// Tries of a Gateway call while finishing a restore: the Gateway may start after libreboox.
const GATEWAY_TRIES: u32 = 10;
const GATEWAY_RETRY: std::time::Duration = std::time::Duration::from_secs(6);

/// Finishes a restore marked `ready` (call it before the store opens), and puts back Gateway
/// documents a failed restore could not put back. A failed restore is an `Ok(Failed)` and leaves
/// the server as it was. `Err` means the previous files could not be put back: the server must not
/// start (a missing database would be created empty); the next start tries again.
pub async fn apply_pending(cfg: &Config) -> Result<Applied, Error> {
    apply_pending_with(cfg, GATEWAY_RETRY).await
}

/// [`apply_pending`] with the pause between Gateway tries given.
#[doc(hidden)]
pub async fn apply_pending_with(cfg: &Config, retry: std::time::Duration) -> Result<Applied, Error> {
    let data_dir = cfg.data_dir.as_path();
    let root = dir(data_dir);
    let ready = root.join("ready");
    // A copy whose export did not finish is not a copy.
    let _ = std::fs::remove_file(root.join(COPY_TMP));
    if !ready.exists() {
        remove_upload_leftovers(&root);
    }
    // The restore was applied; the start that opens it decides ([`open`]).
    if let Some(done) = applied(&root) {
        return Ok(Applied::Restored { created_at: done.created_at });
    }
    if !ready.exists() {
        if root.join(COPY).exists() {
            return Ok(match put_back_documents(cfg, &root, retry).await {
                Some(failed) => failed,
                None => {
                    record_put_back(&root);
                    outcome(data_dir)
                }
            });
        }
        return Ok(Applied::None);
    }
    // A start that stopped while swapping the files.
    if root.join("previous").exists() {
        put_files_back(data_dir)?;
        return Ok(failed(cfg, &root, "an earlier start stopped while swapping the files", retry).await);
    }
    // The result of an earlier restore goes.
    for old in ["done.json", "failed.txt"] {
        let _ = std::fs::remove_file(root.join(old));
    }
    match swap(cfg, &root).await {
        Ok(done) => {
            let written = serde_json::to_vec(&done)
                .map_err(io::Error::other)
                .and_then(|json| write_atomic(&root.join("applied"), &json));
            match written {
                Ok(()) => Ok(Applied::Restored { created_at: done.created_at }),
                Err(e) => {
                    put_files_back(data_dir)?;
                    Ok(failed(cfg, &root, &format!("recording the result: {}", e.kind()), retry).await)
                }
            }
        }
        Err(why) => {
            put_files_back(data_dir)?;
            Ok(failed(cfg, &root, &why, retry).await)
        }
    }
}

/// Added to `failed.txt` once a start put back the documents an earlier failure left behind: the
/// reason on record may still say they are missing.
const PUT_BACK: &str = " The synced documents were put back at the next start; the server is as it was before.";

fn record_put_back(root: &Path) {
    let path = root.join("failed.txt");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    if text.ends_with(PUT_BACK) {
        return;
    }
    if let Err(e) = write_atomic(&path, format!("{text}{PUT_BACK}").as_bytes()) {
        tracing::warn!("Restore: could not record the result ({})", e.kind());
    }
}

/// At start, without `ready`: an upload that a crash or restart cut short leaves the archive and
/// its half-checked copy, with every secret in them. Nothing else goes: not the staged backup,
/// the result, the documents' copy or a swap's leftovers. Failures are logged, never fatal.
fn remove_upload_leftovers(root: &Path) {
    let Ok(read) = std::fs::read_dir(root) else { return };
    for e in read.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name == "upload.tar" || name == "staging" || name.ends_with(".tmp") {
            match remove_any(&e.path()) {
                Ok(()) => tracing::info!("Restore: deleted an upload left by an earlier run"),
                Err(err) => {
                    tracing::warn!("Restore: could not delete an upload left by an earlier run ({})", err.kind())
                }
            }
        }
    }
}

/// The result of a swap that worked and waits for its first start (`restore/applied`).
fn applied(root: &Path) -> Option<Done> {
    std::fs::read(root.join("applied")).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// Opens the server: finishes a pending restore ([`apply_pending`]), then [`AppState::open`].
/// A restore is final only once the restored data opened; if it does not, the restore is undone
/// (files and Gateway documents) and the previous state is opened instead.
pub async fn open(cfg: Config) -> Result<AppState, Error> {
    open_with(cfg, GATEWAY_RETRY).await
}

/// [`open`] with the pause between Gateway tries given.
#[doc(hidden)]
pub async fn open_with(cfg: Config, retry: std::time::Duration) -> Result<AppState, Error> {
    match apply_pending_with(&cfg, retry).await? {
        Applied::None => {}
        Applied::Restored { .. } => tracing::info!("Restore: opening the restored data"),
        Applied::Failed(why) => tracing::warn!("{why}"),
    }
    let root = dir(&cfg.data_dir);
    let opened = AppState::open(cfg.clone()).await;
    if applied(&root).is_none() {
        return opened;
    }
    match opened {
        Ok(st) => {
            finish(&root);
            tracing::info!("Restored a backup");
            Ok(st)
        }
        Err(e) => {
            let why = format!("starting with the restored data: {}", step_error(&e, &cfg.data_dir));
            // Without the old documents' copy the restore cannot be undone in step: it stays.
            if !root.join(COPY).is_file() || !root.join("previous").is_dir() {
                return Err(e);
            }
            // `applied` goes first: from then on a start that stops anywhere finds `ready` and
            // `previous/`, and undoes the swap. While it stays, nothing is undone.
            remove_any(&root.join("applied")).and_then(|()| sync_dir(&root.join("applied"))).map_err(|err| {
                Error::Config(format!(
                    "The restored data could not be opened ({why}), and the restore could not be undone ({}). Start libreboox again to retry.",
                    err.kind()
                ))
            })?;
            put_files_back(&cfg.data_dir)?;
            let failed = failed(&cfg, &root, &why, retry).await;
            if let Applied::Failed(text) = failed {
                tracing::warn!("{text}");
            }
            AppState::open(cfg).await
        }
    }
}

/// Reads the result of the last restore: `done.json` or `failed.txt`.
pub fn outcome(data_dir: &Path) -> Applied {
    let root = dir(data_dir);
    if let Some(done) = std::fs::read(root.join("done.json")).ok().and_then(|b| serde_json::from_slice::<Done>(&b).ok())
    {
        return Applied::Restored { created_at: done.created_at };
    }
    match std::fs::read_to_string(root.join("failed.txt")) {
        Ok(text) => Applied::Failed(text),
        Err(_) => Applied::None,
    }
}

/// Deletes the result of the last restore.
pub fn dismiss(data_dir: &Path) {
    let root = dir(data_dir);
    for f in ["done.json", "failed.txt"] {
        let _ = std::fs::remove_file(root.join(f));
    }
    // Only an empty directory goes.
    let _ = std::fs::remove_dir(&root);
}

/// Asks systemd for more start-up time before a slow step (a no-op without systemd).
fn more_time() {
    let _ = sd_notify::notify(&[sd_notify::NotifyState::ExtendTimeoutUsec(120_000_000)]);
}

/// Steps 1–3: the files swapped, the restored database opened (and migrated forward), this
/// server's sign-in carried into it. `Err` names the step; the caller puts the files back.
async fn swap(cfg: &Config, root: &Path) -> Result<Done, String> {
    let data_dir = cfg.data_dir.as_path();
    let staged = root.join("staged");
    let header: Header = std::fs::read(staged.join("header.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("reading the backup: its description is missing")?;
    if !staged.join("libreboox.sqlite").is_file() {
        return Err("reading the backup: its database is missing".into());
    }
    more_time();
    move_files(data_dir, root).map_err(|e| format!("moving the files: {}", e.kind()))?;
    more_time();
    let store = crate::store::Store::open(data_dir)
        .await
        .map_err(|e| format!("opening the restored database: {}", step_error(&e, data_dir)))?;
    let carried = async {
        drop_foreign_schema(store.pool())
            .await
            .map_err(|e| format!("removing the backup's triggers and views: {}", sql_error(&e)))?;
        carry_sign_in(store.pool(), &root.join("previous/libreboox.sqlite"))
            .await
            .map_err(|e| format!("keeping this server's sign-in: {}", sql_error(&e)))
    }
    .await;
    store.pool().close().await;
    carried?;
    let changed = url::Url::parse(&header.public_url).map_or(true, |u| u.origin().ascii_serialization() != cfg.base());
    Ok(Done { created_at: header.created_at, public_url_changed: changed })
}

/// An error's text, the data directory's path left out.
fn step_error(e: &Error, data_dir: &Path) -> String {
    let text = match e {
        Error::Kit(oc_kit::OcError::Internal(s)) => s.clone(),
        e => e.to_string(),
    };
    text.replace(&data_dir.display().to_string(), "the data directory")
}

fn sql_error(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(d) => d.message().to_owned(),
        sqlx::Error::Migrate(_) => "a database migration failed".into(),
        _ => "a database error".into(),
    }
}

/// Moves the server's database and file dirs into `previous/`, marks that done, then moves the
/// staged ones in. Renames only: the data directory is one file system.
fn move_files(data_dir: &Path, root: &Path) -> io::Result<()> {
    let previous = root.join("previous");
    std::fs::create_dir(&previous)?;
    for (name, _) in SWAPPED {
        match std::fs::rename(data_dir.join(name), previous.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    write_atomic(&previous.join(MOVED_ASIDE), b"")?;
    for (name, staged) in SWAPPED {
        let Some(staged) = staged else { continue };
        match std::fs::rename(root.join("staged").join(staged), data_dir.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Undoes [`move_files`], however far it got: what came from the backup goes, what is in
/// `previous/` comes back. Safe to repeat after a crash.
fn put_files_back(data_dir: &Path) -> Result<(), Error> {
    let previous = dir(data_dir).join("previous");
    if !previous.exists() {
        return Ok(());
    }
    let back = || -> io::Result<()> {
        if previous.join(MOVED_ASIDE).exists() {
            for (name, _) in SWAPPED {
                remove_any(&data_dir.join(name))?;
            }
            std::fs::remove_file(previous.join(MOVED_ASIDE))?;
        }
        for (name, _) in SWAPPED {
            match std::fs::rename(previous.join(name), data_dir.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        std::fs::remove_dir_all(&previous)
    };
    back().map_err(|e| {
        Error::Config(format!(
            "A restore failed and the previous database and files could not be put back ({}). They are in the restore folder of the data directory; start libreboox again to retry.",
            e.kind()
        ))
    })
}

/// Removes a file or a directory; one that is not there is fine.
fn remove_any(path: &Path) -> io::Result<()> {
    let r = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Writes `path` whole or not at all.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    sync_dir(path)
}

/// Makes a rename or a new file in `path`'s directory durable.
fn sync_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => File::open(parent)?.sync_all(),
        None => Ok(()),
    }
}

/// Triggers and views libreboox's and oc-kit's migrations leave in a database. None today: the one
/// trigger ever created (`reader_note_record_forget`, 20261213000008) is dropped by 20261214000001.
/// A test checks a fresh database against this list.
pub const OWN_TRIGGERS_AND_VIEWS: &[&str] = &[];

/// Drops every trigger and view of the restored (uploaded) database that is not in
/// [`OWN_TRIGGERS_AND_VIEWS`]: they would run on this server's writes, the sign-in included.
async fn drop_foreign_schema(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let found: Vec<(String, String)> =
        sqlx::query_as("SELECT type, name FROM main.sqlite_master WHERE type IN ('trigger', 'view')")
            .fetch_all(&mut *tx)
            .await?;
    for (kind, name) in found {
        if OWN_TRIGGERS_AND_VIEWS.contains(&name.as_str()) {
            continue;
        }
        let what = if kind == "view" { "VIEW" } else { "TRIGGER" };
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP {what} main.\"{}\"", name.replace('"', "\"\""))))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Copies this server's [`AUTH`](super::snapshot::AUTH) tables from its previous database into
/// the restored one, replacing what is there. The restored database holds no foreign triggers by
/// now ([`drop_foreign_schema`]), so nothing there sees the sign-in.
async fn carry_sign_in(pool: &sqlx::SqlitePool, previous: &Path) -> Result<(), sqlx::Error> {
    use sqlx::Connection;
    if !previous.is_file() {
        return Ok(());
    }
    let path = previous.to_str().ok_or_else(|| sqlx::Error::Protocol("path".into()))?;
    let mut conn = pool.acquire().await?;
    sqlx::query("ATTACH DATABASE ? AS prev").bind(path).execute(&mut *conn).await?;
    let copied = async {
        let mut tx = conn.begin().await?;
        let tables = super::snapshot::AUTH;
        let mut present = Vec::new();
        for t in tables {
            let sql: Option<String> =
                sqlx::query_scalar("SELECT sql FROM prev.sqlite_master WHERE type = 'table' AND name = ?")
                    .bind(t)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(sql) = sql {
                present.push((*t, sql));
            }
        }
        for (t, sql) in &present {
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?")
                    .bind(t)
                    .fetch_optional(&mut *tx)
                    .await?;
            if exists.is_none() {
                sqlx::query(sqlx::AssertSqlSafe(sql.clone())).execute(&mut *tx).await?;
            }
        }
        // The others refer to `oc_users`: emptied last to first, filled first to last.
        for (t, _) in present.iter().rev() {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM main.\"{t}\""))).execute(&mut *tx).await?;
        }
        for (t, _) in &present {
            sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO main.\"{t}\" SELECT * FROM prev.\"{t}\"")))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    }
    .await;
    let detached = sqlx::query("DETACH DATABASE prev").execute(&mut *conn).await.map(|_| ());
    copied.and(detached)
}

/// Step 4, once the restored data opened ([`open`]): the restore is final. Removes what it left and
/// turns `applied` into `done.json`. The old Gateway documents' copy goes first: without `ready`
/// and `applied`, a copy left behind would be put back at the next start.
fn finish(root: &Path) {
    let removed = remove_any(&root.join(COPY))
        .and_then(|()| remove_any(&root.join("ready")))
        .and_then(|()| sync_dir(&root.join("ready")));
    if let Err(e) = removed {
        // `applied` stays: the next start finishes.
        tracing::warn!("Restore: could not clean up after the restore ({}); the next start tries again", e.kind());
        return;
    }
    for leftover in ["previous", "staged"] {
        if let Err(e) = remove_any(&root.join(leftover)) {
            tracing::warn!("Restore: could not delete a leftover of the restore ({})", e.kind());
        }
    }
    let renamed =
        std::fs::rename(root.join("applied"), root.join("done.json")).and_then(|()| sync_dir(&root.join("done.json")));
    if let Err(e) = renamed {
        tracing::warn!("Restore: could not record the result ({})", e.kind());
    }
}

/// After the files were put back: records the failure, drops the staged backup, and puts the
/// previous Gateway documents back.
async fn failed(cfg: &Config, root: &Path, why: &str, retry: std::time::Duration) -> Applied {
    let text = format!("Restore failed: {why}. The server is as it was before.");
    if let Err(e) = std::fs::write(root.join("failed.txt"), &text) {
        tracing::warn!("Restore: could not record the failure ({})", e.kind());
    }
    // From here on, `previous-gateway.jsonl` without `ready` says what is left to do. While
    // `ready` stays, the next start swaps again: the Gateway must keep the backup's documents.
    if let Err(e) = remove_any(&root.join("ready")).and_then(|()| sync_dir(&root.join("ready"))) {
        tracing::warn!("Restore: could not remove the restore marker ({}); the next start tries again", e.kind());
        return Applied::Failed(text);
    }
    if let Err(e) = remove_any(&root.join("staged")) {
        tracing::warn!("Restore: could not delete the staged backup ({})", e.kind());
    }
    match put_back_documents(cfg, root, retry).await {
        Some(worse) => worse,
        None => Applied::Failed(text),
    }
}

/// Replaces the Gateway's documents with `previous-gateway.jsonl`, trying [`GATEWAY_TRIES`] times;
/// deletes the copy when that worked. `Some(Failed)` when it did not: the copy stays for the next
/// start and `failed.txt` says so.
async fn put_back_documents(cfg: &Config, root: &Path, retry: std::time::Duration) -> Option<Applied> {
    let copy = root.join(COPY);
    // Without the copy a purge would only empty the Gateway.
    if !copy.is_file() {
        tracing::warn!("Restore: the old documents' copy is missing; the synced documents stay as they are");
        return None;
    }
    // The uid only names a device user's channels; purge and import do not use it.
    let last = match crate::gateway::Client::new(&cfg.gateway, "") {
        Err(e) => e,
        Ok(gw) => {
            let mut last = None;
            for n in 0..GATEWAY_TRIES {
                if n > 0 {
                    tokio::time::sleep(retry).await;
                }
                match gateway_docs::replace_with_ticks(&gw, &copy, more_time).await {
                    Ok(_) => {
                        if let Err(e) = std::fs::remove_file(&copy) {
                            tracing::warn!("Restore: could not delete the old documents' copy ({})", e.kind());
                        }
                        return None;
                    }
                    Err(e) => last = Some(e),
                }
            }
            last.unwrap_or_else(|| Error::Gateway("Sync Gateway did not answer.".into()))
        }
    };
    let text = format!(
        "Restore failed: putting the synced documents back: {last}. They are kept; restart libreboox to try again."
    );
    tracing::warn!("{text}");
    if let Err(e) = std::fs::write(root.join("failed.txt"), &text) {
        tracing::warn!("Restore: could not record the failure ({})", e.kind());
    }
    Some(Applied::Failed(text))
}
