//! The owner's uploaded templates, which the Template Hub offers (see [`super::templates`]).
//!
//! Files live in `<data_dir>/templates/` under generated names (32 hex characters); the
//! `template_file` table maps each template's name (the uploaded file name, extension included) to
//! its file, size, MD5, upload time and, for a PNG, width and height. An upload streams to
//! `tmp-<random>` while its MD5 is computed and its size capped at [`MAX_TEMPLATE`], is checked
//! for a PDF (`%PDF-`) or PNG signature, then renamed, so the advertised MD5 always matches the
//! served bytes and an interrupted upload leaves nothing.
//!
//! - Same name again: replaced at once; the old file is kept for the Undo window
//!   ([`oc_kit::trash::UNDO_MS`]) with its MD5 and version, then deleted.
//! - Delete: to Trash (`deleted_at`), restorable for 30 days ([`oc_kit::trash`]), then purged. A
//!   new upload of a name in Trash replaces the trashed one.
//! - `version` comes from the `template_version` table: it goes up whenever a name's MD5 changes.
//!
//! `deleted_at` and `replaced_at` are wall-clock Unix seconds (the kit's purger compares them with
//! the real time); `uploaded_at` comes from the store's clock.

use std::path::PathBuf;
use std::time::Duration;

use axum::body::Bytes;
use futures_util::{Stream, StreamExt};
use md5::{Digest, Md5};
use oc_kit::OcError;
use oc_kit::trash::{SoftDelete, UNDO_MS};
use rand::RngExt;
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt;

use crate::error::Error;
use crate::store::Store;

/// Largest template accepted.
pub const MAX_TEMPLATE: u64 = 64 * 1024 * 1024;
/// Longest template name, in bytes.
pub const MAX_NAME: usize = 200;
const DIR: &str = "templates";
const TMP_PREFIX: &str = "tmp-";
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// One stored template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTemplate {
    pub id: i64,
    pub name: String,
    pub size: u64,
    /// Lowercase hex MD5 of `file`'s bytes.
    pub md5: String,
    pub version: i64,
    pub file: PathBuf,
    /// Unix seconds.
    pub uploaded_at: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// In Trash since (Unix seconds).
    pub deleted_at: Option<i64>,
}

impl StoredTemplate {
    /// The name without its extension: what the tablet shows.
    pub fn title(&self) -> &str {
        title(&self.name)
    }

    /// `"pdf"` or `"png"`.
    pub fn format(&self) -> &'static str {
        format(&self.name).unwrap_or("pdf")
    }
}

/// The name without its extension.
pub fn title(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// `"pdf"` or `"png"` for a template file name (case-insensitive), else `None`.
pub fn format(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "pdf" => Some("pdf"),
        "png" => Some("png"),
        _ => None,
    }
}

/// Why an upload was refused; the text is shown to the owner after the file's name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UploadError {
    #[error("Not a PDF or PNG file.")]
    NotPdfOrPng,
    #[error("Larger than 64 MiB.")]
    TooLarge,
    #[error("The file name cannot be used.")]
    BadName,
    #[error("{0}")]
    Io(String),
}

/// What an accepted upload did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutResult {
    /// The name was there already: the token that undoes the replace.
    pub replaced: Option<String>,
}

/// The template name for an uploaded file name: its last path segment, which must be non-empty, at
/// most [`MAX_NAME`] bytes, without NUL or control characters, not starting with `.`, and end in
/// `.pdf` or `.png`.
pub fn template_name(uploaded: &str) -> Result<String, UploadError> {
    let name = uploaded.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if name.is_empty() || name.len() > MAX_NAME || name.starts_with('.') || name.chars().any(char::is_control) {
        return Err(UploadError::BadName);
    }
    format(name).ok_or(UploadError::NotPdfOrPng)?;
    Ok(name.to_owned())
}

#[derive(Clone)]
pub struct TemplateStore {
    store: Store,
    dir: PathBuf,
}

struct Row {
    id: i64,
    name: String,
    file: String,
    size: i64,
    md5: String,
    uploaded_at: i64,
    width: Option<i64>,
    height: Option<i64>,
    deleted_at: Option<i64>,
}

/// A temp file, removed on drop unless kept.
struct Tmp(Option<PathBuf>);

impl Drop for Tmp {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn random_hex() -> String {
    let mut b = [0u8; 16];
    rand::rng().fill(&mut b);
    hex::encode(b)
}

fn wall_now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn kit(e: sqlx::Error) -> Error {
    OcError::from(e).into()
}

/// Width and height from a PNG's IHDR chunk, when `head` holds it.
fn png_size(head: &[u8]) -> (Option<u32>, Option<u32>) {
    if head.len() >= 24 && &head[12..16] == b"IHDR" {
        let n = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        (Some(n(&head[16..20])), Some(n(&head[20..24])))
    } else {
        (None, None)
    }
}

impl TemplateStore {
    /// Opens `<data_dir>/templates/`: leftover `tmp-*` files and files kept for an Undo window
    /// (which a restart ended) are deleted.
    pub async fn open(store: &Store) -> Result<Self, Error> {
        let dir = store.data_dir().join(DIR);
        tokio::fs::create_dir_all(&dir).await.map_err(|e| Error::Config(format!("{}: {e}", dir.display())))?;
        let t = Self { store: store.clone(), dir };
        t.remove_tmp().await;
        t.expire_replaced(None).await?;
        t.remove_unreferenced().await?;
        Ok(t)
    }

    async fn remove_tmp(&self) {
        let Ok(mut rd) = tokio::fs::read_dir(&self.dir).await else {
            return;
        };
        while let Ok(Some(e)) = rd.next_entry().await {
            if e.file_name().to_string_lossy().starts_with(TMP_PREFIX) {
                let _ = tokio::fs::remove_file(e.path()).await;
            }
        }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.join(file)
    }

    async fn remove(&self, file: &str) {
        if let Err(e) = tokio::fs::remove_file(self.path(file)).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("Templates: could not delete a stored file: {e}");
        }
    }

    async fn version(&self, name: &str, md5: &str) -> Result<i64, Error> {
        self.store.template_version(name, md5).await
    }

    async fn stored(&self, r: Row) -> Result<StoredTemplate, Error> {
        let version = self.version(&r.name, &r.md5).await?;
        let dim = |v: Option<i64>| v.and_then(|v| u32::try_from(v).ok());
        Ok(StoredTemplate {
            id: r.id,
            file: self.path(&r.file),
            size: u64::try_from(r.size).unwrap_or(0),
            version,
            uploaded_at: r.uploaded_at,
            width: dim(r.width),
            height: dim(r.height),
            deleted_at: r.deleted_at,
            md5: r.md5,
            name: r.name,
        })
    }

    async fn rows(&self, rows: Vec<Row>) -> Result<Vec<StoredTemplate>, Error> {
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(self.stored(r).await?);
        }
        Ok(out)
    }

    /// Stores an upload under `name` (from [`template_name`]). The upload's bytes are read to the
    /// end or to the cap; nothing is kept when it is refused or breaks off.
    pub async fn put<E: std::fmt::Display>(
        &self,
        st: &crate::app::AppState,
        name: &str,
        body: impl Stream<Item = Result<Bytes, E>>,
    ) -> Result<PutResult, UploadError> {
        let name = template_name(name)?;
        let io = |e: std::io::Error| {
            tracing::warn!("Templates: could not store an upload: {e}");
            UploadError::Io("libreboox could not store the file.".into())
        };
        let tmp = Tmp(Some(self.dir.join(format!("{TMP_PREFIX}{}", random_hex()))));
        let tmp_path = tmp.0.clone().unwrap_or_default();
        let mut out = tokio::fs::File::create(&tmp_path).await.map_err(io)?;
        let mut md5 = Md5::new();
        let (mut size, mut head) = (0u64, Vec::with_capacity(24));
        let mut too_large = false;
        let mut body = std::pin::pin!(body);
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| UploadError::Io(format!("The upload broke off: {e}")))?;
            if too_large {
                continue;
            }
            size += chunk.len() as u64;
            if size > MAX_TEMPLATE {
                too_large = true;
                continue;
            }
            if head.len() < 24 {
                head.extend_from_slice(&chunk[..chunk.len().min(24 - head.len())]);
            }
            md5.update(&chunk);
            out.write_all(&chunk).await.map_err(io)?;
        }
        if too_large {
            return Err(UploadError::TooLarge);
        }
        let ok = match format(&name) {
            Some("pdf") => head.starts_with(b"%PDF-"),
            Some("png") => head.starts_with(PNG_SIGNATURE),
            _ => false,
        };
        if !ok {
            return Err(UploadError::NotPdfOrPng);
        }
        out.sync_all().await.map_err(io)?;
        drop(out);
        let (width, height) = if format(&name) == Some("png") { png_size(&head) } else { (None, None) };
        let file = random_hex();
        tokio::fs::rename(&tmp_path, self.path(&file)).await.map_err(io)?;
        let mut tmp = tmp;
        tmp.0 = None;
        let md5 = hex::encode(md5.finalize());
        let stored = self.record(st, &name, &file, size, &md5, width, height).await;
        match stored {
            Ok(r) => Ok(r),
            Err(e) => {
                self.remove(&file).await;
                tracing::warn!("Templates: could not record an upload: {e}");
                Err(UploadError::Io("libreboox could not store the file.".into()))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn record(
        &self,
        st: &crate::app::AppState,
        name: &str,
        file: &str,
        size: u64,
        md5: &str,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Result<PutResult, Error> {
        let size = i64::try_from(size).unwrap_or(i64::MAX);
        let (width, height) = (width.map(i64::from), height.map(i64::from));
        let uploaded_at = st.store.now();
        let mut tx = self.store.pool().begin().await.map_err(kit)?;
        let old = sqlx::query!(
            r#"SELECT file, size, md5, uploaded_at, width, height, deleted_at, replaced_file
               FROM template_file WHERE name = ?"#,
            name
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(kit)?;
        let mut gone = vec![];
        let replaced = match old {
            None => {
                sqlx::query!(
                    "INSERT INTO template_file (name, file, size, md5, uploaded_at, width, height)
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                    name,
                    file,
                    size,
                    md5,
                    uploaded_at,
                    width,
                    height
                )
                .execute(&mut *tx)
                .await
                .map_err(kit)?;
                None
            }
            Some(o) => {
                gone.extend(o.replaced_file);
                let undo = if o.deleted_at.is_some() {
                    // A name in Trash: the trashed one is replaced for good.
                    gone.push(o.file.clone());
                    None
                } else {
                    Some(random_hex())
                };
                let version = sqlx::query_scalar!("SELECT version FROM template_version WHERE name = ?", name)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(kit)?
                    .unwrap_or(1);
                let keep = undo.is_some();
                let (r_file, r_size, r_md5, r_up, r_w, r_h, r_v, r_at) = if keep {
                    (
                        Some(o.file),
                        Some(o.size),
                        Some(o.md5),
                        Some(o.uploaded_at),
                        o.width,
                        o.height,
                        Some(version),
                        Some(wall_now()),
                    )
                } else {
                    (None, None, None, None, None, None, None, None)
                };
                sqlx::query!(
                    "UPDATE template_file SET file = ?, size = ?, md5 = ?, uploaded_at = ?, width = ?, height = ?,
                       deleted_at = NULL, replaced_token = ?, replaced_file = ?, replaced_size = ?, replaced_md5 = ?,
                       replaced_upload = ?, replaced_width = ?, replaced_height = ?, replaced_version = ?,
                       replaced_at = ?
                     WHERE name = ?",
                    file,
                    size,
                    md5,
                    uploaded_at,
                    width,
                    height,
                    undo,
                    r_file,
                    r_size,
                    r_md5,
                    r_up,
                    r_w,
                    r_h,
                    r_v,
                    r_at,
                    name
                )
                .execute(&mut *tx)
                .await
                .map_err(kit)?;
                undo
            }
        };
        tx.commit().await.map_err(kit)?;
        for f in gone {
            self.remove(&f).await;
        }
        self.version(name, md5).await?;
        if let Some(token) = &replaced {
            let me = self.clone();
            let token = token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(u64::from(UNDO_MS) + 1000)).await;
                if let Err(e) = me.expire_replaced(Some(&token)).await {
                    tracing::warn!("Templates: could not delete a replaced file: {e}");
                }
            });
        }
        Ok(PutResult { replaced })
    }

    /// Deletes the files kept for an Undo: the one of `token`, or (`None`) every one.
    async fn expire_replaced(&self, token: Option<&str>) -> Result<(), Error> {
        let mut tx = self.store.pool().begin().await.map_err(kit)?;
        let files = sqlx::query_scalar!(
            "SELECT replaced_file FROM template_file
             WHERE replaced_file IS NOT NULL AND (?1 IS NULL OR replaced_token = ?1)",
            token
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(kit)?;
        sqlx::query!(
            "UPDATE template_file SET replaced_token = NULL, replaced_file = NULL, replaced_size = NULL,
               replaced_md5 = NULL, replaced_upload = NULL, replaced_width = NULL, replaced_height = NULL,
               replaced_version = NULL, replaced_at = NULL
             WHERE replaced_file IS NOT NULL AND (?1 IS NULL OR replaced_token = ?1)",
            token
        )
        .execute(&mut *tx)
        .await
        .map_err(kit)?;
        tx.commit().await.map_err(kit)?;
        for f in files.into_iter().flatten() {
            self.remove(&f).await;
        }
        Ok(())
    }

    /// Deletes stored files no row names (an upload stored but never recorded).
    async fn remove_unreferenced(&self) -> Result<(), Error> {
        let known: std::collections::HashSet<String> = sqlx::query_scalar!("SELECT file FROM template_file")
            .fetch_all(self.store.pool())
            .await
            .map_err(kit)?
            .into_iter()
            .collect();
        let Ok(mut rd) = tokio::fs::read_dir(&self.dir).await else {
            return Ok(());
        };
        while let Ok(Some(e)) = rd.next_entry().await {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()) && !known.contains(&n) {
                let _ = tokio::fs::remove_file(e.path()).await;
            }
        }
        Ok(())
    }

    /// The live templates, newest upload first.
    pub async fn list(&self) -> Result<Vec<StoredTemplate>, Error> {
        let rows = sqlx::query_as!(
            Row,
            r#"SELECT id AS "id!", name, file, size, md5, uploaded_at, width, height, deleted_at
               FROM template_file WHERE deleted_at IS NULL ORDER BY uploaded_at DESC, id DESC"#
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(kit)?;
        self.rows(rows).await
    }

    /// The templates in Trash, most recently deleted first.
    pub async fn trashed(&self) -> Result<Vec<StoredTemplate>, Error> {
        let rows = sqlx::query_as!(
            Row,
            r#"SELECT id AS "id!", name, file, size, md5, uploaded_at, width, height, deleted_at
               FROM template_file WHERE deleted_at IS NOT NULL ORDER BY deleted_at DESC, id DESC"#
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(kit)?;
        self.rows(rows).await
    }

    /// The live template called `name`.
    pub async fn get(&self, name: &str) -> Result<Option<StoredTemplate>, Error> {
        let row = sqlx::query_as!(
            Row,
            r#"SELECT id AS "id!", name, file, size, md5, uploaded_at, width, height, deleted_at
               FROM template_file WHERE name = ? AND deleted_at IS NULL"#,
            name
        )
        .fetch_optional(self.store.pool())
        .await
        .map_err(kit)?;
        match row {
            Some(r) => Ok(Some(self.stored(r).await?)),
            None => Ok(None),
        }
    }

    /// Moves the live template `name` to Trash; the token that restores it.
    pub async fn delete(&self, name: &str) -> Result<Option<String>, Error> {
        let id = sqlx::query_scalar!("SELECT id FROM template_file WHERE name = ? AND deleted_at IS NULL", name)
            .fetch_optional(self.store.pool())
            .await
            .map_err(kit)?;
        let Some(id) = id else {
            return Ok(None);
        };
        self.soft_delete(id, OffsetDateTime::now_utc()).await?;
        Ok(Some(id.to_string()))
    }

    /// Takes a template out of Trash; false when the token names none there.
    pub async fn restore(&self, token: &str) -> Result<bool, Error> {
        let Ok(id) = token.parse::<i64>() else {
            return Ok(false);
        };
        let n = sqlx::query!("UPDATE template_file SET deleted_at = NULL WHERE id = ? AND deleted_at IS NOT NULL", id)
            .execute(self.store.pool())
            .await
            .map_err(kit)?
            .rows_affected();
        Ok(n > 0)
    }

    /// Puts back the file a replace replaced, with its MD5 and version; false when the token names
    /// no replace still in its Undo window.
    pub async fn undo_replace(&self, token: &str) -> Result<bool, Error> {
        let mut tx = self.store.pool().begin().await.map_err(kit)?;
        let r = sqlx::query!(
            r#"SELECT name, file, replaced_md5 AS "replaced_md5!", replaced_version AS "replaced_version!"
               FROM template_file
               WHERE replaced_token = ? AND deleted_at IS NULL AND replaced_file IS NOT NULL"#,
            token
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(kit)?;
        let Some(r) = r else {
            return Ok(false);
        };
        sqlx::query!(
            "UPDATE template_file SET file = replaced_file, size = replaced_size, md5 = replaced_md5,
               uploaded_at = replaced_upload, width = replaced_width, height = replaced_height,
               replaced_token = NULL, replaced_file = NULL, replaced_size = NULL, replaced_md5 = NULL,
               replaced_upload = NULL, replaced_width = NULL, replaced_height = NULL, replaced_version = NULL,
               replaced_at = NULL
             WHERE replaced_token = ?",
            token
        )
        .execute(&mut *tx)
        .await
        .map_err(kit)?;
        sqlx::query!(
            "INSERT INTO template_version (name, md5, version) VALUES (?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET md5 = excluded.md5, version = excluded.version",
            r.name,
            r.replaced_md5,
            r.replaced_version
        )
        .execute(&mut *tx)
        .await
        .map_err(kit)?;
        tx.commit().await.map_err(kit)?;
        self.remove(&r.file).await;
        Ok(true)
    }
}

impl SoftDelete for TemplateStore {
    async fn soft_delete(&self, id: i64, now: OffsetDateTime) -> Result<(), OcError> {
        let at = now.unix_timestamp();
        let mut tx = self.store.pool().begin().await?;
        let kept =
            sqlx::query_scalar!("SELECT replaced_file FROM template_file WHERE id = ? AND deleted_at IS NULL", id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
        sqlx::query!(
            "UPDATE template_file SET deleted_at = ?, replaced_token = NULL, replaced_file = NULL, replaced_size = NULL,
               replaced_md5 = NULL, replaced_upload = NULL, replaced_width = NULL, replaced_height = NULL,
               replaced_version = NULL, replaced_at = NULL
             WHERE id = ? AND deleted_at IS NULL",
            at,
            id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if let Some(f) = kept {
            self.remove(&f).await;
        }
        Ok(())
    }

    async fn restore(&self, id: i64) -> Result<(), OcError> {
        sqlx::query!("UPDATE template_file SET deleted_at = NULL WHERE id = ?", id).execute(self.store.pool()).await?;
        Ok(())
    }

    async fn purge_older_than(&self, cutoff: OffsetDateTime) -> Result<u64, OcError> {
        let cutoff = cutoff.unix_timestamp();
        let files = sqlx::query_scalar!(
            r#"DELETE FROM template_file WHERE deleted_at IS NOT NULL AND deleted_at < ? RETURNING file AS "file!""#,
            cutoff
        )
        .fetch_all(self.store.pool())
        .await?;
        for f in &files {
            self.remove(f).await;
        }
        // Files kept for an Undo whose window ended without the delayed clean-up (a crash).
        let stale = wall_now() - i64::from(UNDO_MS / 1000) - 60;
        let kept = sqlx::query_scalar!(
            "SELECT replaced_token FROM template_file WHERE replaced_at IS NOT NULL AND replaced_at < ?",
            stale
        )
        .fetch_all(self.store.pool())
        .await?;
        for t in kept.into_iter().flatten() {
            if let Err(e) = self.expire_replaced(Some(&t)).await {
                tracing::warn!("Templates: could not delete a replaced file: {e}");
            }
        }
        Ok(files.len() as u64)
    }
}
