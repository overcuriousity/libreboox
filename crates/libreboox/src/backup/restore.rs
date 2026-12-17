//! Restore, part 1: take an uploaded backup, check it as hostile input, and stage it under
//! `<data_dir>/restore/staged/`. Nothing of the running server is touched here.
//!
//! Layout of `<data_dir>/restore/`: `upload.tar` while the upload is checked; `staged/` once it
//! passed; later steps add `previous-gateway.jsonl`, `previous/`, `ready`, `done.json` and
//! `failed.txt`.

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
    #[error("{0}")]
    Gateway(String),
}

impl IntoResponse for RestoreError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Busy => StatusCode::CONFLICT,
            Self::Refused(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Io(_) | Self::Gateway(_) => StatusCode::INTERNAL_SERVER_ERROR,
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
        // The result of the last restore, and the only copy of the old documents if putting them
        // back failed.
        if name == "done.json" || name == "failed.txt" || name == "previous-gateway.jsonl" {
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
/// asks the process to restart (`main` exits on `restart`). The work runs in a task of its own that
/// holds the restore lock and the library's work lock: a dropped request (reload, proxy timeout)
/// does not stop it half way. On success both locks stay held until the process exits. A failure
/// puts the previous documents back and changes nothing.
pub async fn start(st: &AppState, confirm: &str) -> Result<(), RestoreError> {
    if confirm != "restore" {
        return Err(refused("Type restore to confirm."));
    }
    let data_dir = st.store.data_dir().to_path_buf();
    if staged(&data_dir).is_none() {
        return Err(refused("There is no checked backup to restore. Upload it again."));
    }
    let guard = st.backup.running.clone().try_lock_owned().map_err(|_| RestoreError::Busy)?;
    // The only copy of the old documents, left by a restore that could not put them back.
    if dir(&data_dir).join("previous-gateway.jsonl").exists() {
        return Err(refused(
            "A previous restore could not put the synced documents back; they are kept in restore/previous-gateway.jsonl. Restart libreboox to retry putting them back.",
        ));
    }
    // Tablets are turned away and open tunnels end before the first Gateway call.
    st.backup.begin_restore();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let st = st.clone();
    tokio::spawn(async move {
        let _work = st.library.lock().await;
        let done = swap_gateway(&st, &data_dir).await;
        let ok = done.is_ok();
        if !ok {
            st.backup.end_restore();
        }
        let _ = tx.send(done);
        if ok {
            st.backup.restart.notify_one();
            // Until the process exits, nothing may take either lock.
            let _kept = guard;
            std::future::pending::<()>().await;
        }
    });
    rx.await.map_err(|_| RestoreError::Gateway("The restore stopped unexpectedly.".into()))?
}

/// Steps 2 and 3 of the restore: export, remove the device users, replace, mark `ready`. On an
/// error the restore directory holds no `ready` and no `previous-gateway.jsonl`.
async fn swap_gateway(st: &AppState, data_dir: &Path) -> Result<(), RestoreError> {
    let root = dir(data_dir);
    let (previous, ready) = (root.join("previous-gateway.jsonl"), root.join("ready"));
    let stopped = |e: &dyn std::fmt::Display| {
        RestoreError::Gateway(format!(
            "Restore stopped while writing the synced documents: {e}. The synced documents are as they were; a tablet whose sign-in was removed signs in again by itself."
        ))
    };
    let prepared = async {
        gateway_docs::export_to(&st.gateway, &previous).await?;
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
    if let Err(e) = prepared {
        let _ = tokio::fs::remove_file(&previous).await;
        return Err(stopped(&e));
    }
    let replaced = async {
        gateway_docs::replace_with(&st.gateway, &root.join("staged/gateway/docs.jsonl")).await?;
        tokio::fs::write(&ready, b"")
            .await
            .map_err(|_| crate::error::Error::Config("The restore marker could not be written.".into()))
    }
    .await;
    if let Err(e) = replaced {
        let _ = tokio::fs::remove_file(&ready).await;
        return match gateway_docs::replace_with(&st.gateway, &previous).await {
            Ok(_) => {
                let _ = tokio::fs::remove_file(&previous).await;
                Err(stopped(&e))
            }
            // The copy stays: it is all that is left of the old documents.
            Err(back) => Err(RestoreError::Gateway(format!(
                "Restore stopped while writing the synced documents: {e}. Putting the previous documents back failed too: {back}."
            ))),
        };
    }
    Ok(())
}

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
