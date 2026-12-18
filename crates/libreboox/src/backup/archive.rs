//! The backup archive: one uncompressed tar, written as a stream. `header.json` comes first so a
//! restore can refuse early; `manifest.json` comes last because it carries every other entry's size
//! and SHA-256, computed while the entry streams past, so nothing is read twice.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use axum::body::{Body, Bytes};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::FORMAT;
use super::gateway_docs;
use super::snapshot::{self, FileRef};
use crate::app::AppState;
use crate::error::Error;

/// The archive's first entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub format: u32,
    pub libreboox_version: String,
    /// Unix seconds.
    pub created_at: i64,
    pub uid: String,
    /// The server's address when the backup was made.
    pub public_url: String,
}

/// The archive's last entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// Every entry but `header.json` and the manifest itself.
    pub entries: Vec<Entry>,
    pub documents: u64,
    pub books: u64,
    pub templates: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// Counts and hashes what passes through.
struct Hashing<R> {
    inner: R,
    sha: Sha256,
    bytes: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.sha.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

fn tar_header(size: u64, mtime: i64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_size(size);
    h.set_mode(0o600);
    h.set_mtime(mtime.max(0) as u64);
    h
}

fn json<T: Serialize>(v: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec_pretty(v).map_err(io::Error::other)
}

/// Appends `path` from `file`, whose size is read first and checked after: a file that changed
/// size while streaming fails the backup rather than ending up in it half-written.
fn append_file<W: Write>(
    tar: &mut tar::Builder<W>,
    path: &str,
    file: &Path,
    mtime: i64,
    entries: &mut Vec<Entry>,
) -> io::Result<()> {
    let f = File::open(file).map_err(|e| io::Error::new(e.kind(), format!("Cannot read {path}: {e}")))?;
    let size = f.metadata()?.len();
    let mut r = Hashing { inner: f, sha: Sha256::new(), bytes: 0 };
    tar.append_data(&mut tar_header(size, mtime), path, &mut r)?;
    if r.bytes != size {
        return Err(io::Error::other(format!("{path} changed while it was being backed up.")));
    }
    entries.push(Entry { path: path.to_owned(), size, sha256: hex::encode(r.sha.finalize()) });
    Ok(())
}

/// Writes the archive to `w`. Blocking. `tmp` holds `libreboox.sqlite` and `docs.jsonl`; `files`
/// are read from `data_dir`. A file that is missing is an error, never skipped. `counts` is
/// (documents, books, templates).
pub fn write(
    w: impl Write,
    header: &Header,
    tmp: &Path,
    data_dir: &Path,
    files: &[FileRef],
    counts: (u64, u64, u64),
) -> io::Result<()> {
    let mut tar = tar::Builder::new(w);
    let at = header.created_at;
    let head = json(header)?;
    tar.append_data(&mut tar_header(head.len() as u64, at), "header.json", &head[..])?;
    let mut entries = Vec::with_capacity(files.len() + 2);
    append_file(&mut tar, "libreboox.sqlite", &tmp.join("libreboox.sqlite"), at, &mut entries)?;
    append_file(&mut tar, "gateway/docs.jsonl", &tmp.join("docs.jsonl"), at, &mut entries)?;
    for f in files {
        append_file(&mut tar, &f.archive, &data_dir.join(&f.disk), at, &mut entries)?;
    }
    let manifest = json(&Manifest { entries, documents: counts.0, books: counts.1, templates: counts.2 })?;
    tar.append_data(&mut tar_header(manifest.len() as u64, at), "manifest.json", &manifest[..])?;
    tar.into_inner()?.flush()
}

const CHUNK: usize = 256 * 1024;

type Item = io::Result<Bytes>;

/// Buffers into 256 KiB chunks for the HTTP body; a closed receiver (the client left) is an error.
struct Chunks {
    tx: mpsc::Sender<Item>,
    buf: Vec<u8>,
}

impl Chunks {
    fn send_buf(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK)));
        self.tx.blocking_send(Ok(chunk)).map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "The download ended."))
    }
}

impl Write for Chunks {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.send_buf()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_buf()
    }
}

/// Removes the directory when dropped.
struct TmpDir(std::path::PathBuf);

impl Drop for TmpDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!("Could not delete the backup's temporary directory: {e}");
        }
    }
}

fn step(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Config(format!("The backup stopped while {what}: {e}"))
}

/// `20261217T093000Z`.
fn stamp(unix: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(unix).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// Rows of `library_book`, and of `template_file` that are not in the Trash, in the snapshot.
async fn counts(snapshot: &Path) -> Result<(u64, u64), Error> {
    use sqlx::{ConnectOptions, Connection};
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(snapshot)
        .read_only(true)
        .connect()
        .await
        .map_err(|e| step("counting books", e))?;
    let books: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM library_book")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| step("counting books", e))?;
    let templates: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM template_file WHERE deleted_at IS NULL")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| step("counting templates", e))?;
    let _ = conn.close().await;
    Ok((books as u64, templates as u64))
}

/// Starts a backup and returns the file name and the body at once: the headers go out before
/// the slow part, so no proxy's read timeout runs out while the Gateway documents are exported and
/// the database is copied (spec 5.5: in that order); then the archive streams. Fails with 409 while
/// another backup runs; a later failure ends the body with an error. The temporary files and the
/// lock go when the stream ends, either way.
pub async fn download(st: &AppState) -> Result<(String, Body), Error> {
    let guard = st
        .backup
        .running
        .clone()
        .try_lock_owned()
        .map_err(|_| Error::Kit(oc_kit::OcError::Conflict("A backup is already running.".into())))?;
    let created_at = st.store.now();
    let name = format!("libreboox-backup-{}.tar", stamp(created_at));
    let (tx, mut rx) = mpsc::channel::<Item>(8);
    let st = st.clone();
    tokio::spawn(async move {
        if let Err(e) = produce(&st, guard, created_at, tx.clone()).await {
            tracing::warn!("A backup download failed: {e}");
            let _ = tx.send(Err(io::Error::other(e.to_string()))).await;
        }
    });
    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    Ok((name, Body::from_stream(stream)))
}

/// Exports, snapshots and writes the archive into `tx`. Holds `guard` until the archive is written
/// or the work stopped.
async fn produce(
    st: &AppState,
    guard: tokio::sync::OwnedMutexGuard<()>,
    created_at: i64,
    tx: mpsc::Sender<Item>,
) -> Result<(), Error> {
    let data_dir = st.store.data_dir().to_path_buf();
    let dir = data_dir.join(format!("backup-tmp-{}", crate::store::token()));
    std::fs::create_dir(&dir).map_err(|e| step("creating its temporary directory", e))?;
    let tmp = TmpDir(dir);

    let documents = gateway_docs::export_to(&st.gateway, &tmp.0.join("docs.jsonl")).await?;
    let db = tmp.0.join("libreboox.sqlite");
    snapshot::snapshot(&st.store, &db).await?;
    let files = snapshot::referenced_files(&db).await?;
    let (books, templates) = counts(&db).await?;

    let header = Header {
        format: FORMAT,
        libreboox_version: env!("CARGO_PKG_VERSION").to_owned(),
        created_at,
        uid: st.store.uid().to_owned(),
        public_url: st.cfg.public_url.to_string(),
    };
    let written = tokio::task::spawn_blocking(move || {
        let out = Chunks { tx, buf: Vec::with_capacity(CHUNK) };
        let result = write(out, &header, &tmp.0, &data_dir, &files, (documents, books, templates));
        // Gone before the stream ends, so a finished download leaves nothing behind.
        drop(tmp);
        drop(guard);
        result
    })
    .await
    .map_err(|e| step("writing the archive", e))?;
    written.map_err(|e| step("writing the archive", e))
}
