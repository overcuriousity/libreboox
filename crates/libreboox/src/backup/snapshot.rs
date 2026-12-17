//! The database half of a backup: `VACUUM INTO` a copy, then empty the tables that hold sign-in
//! and device credentials, so the copy never holds them (not even in free pages).

use std::path::{Component, Path, PathBuf};

use oc_kit::OcError;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Connection, SqlitePool};

use crate::error::Error;
use crate::store::Store;

/// Tables copied as they are.
pub const KEPT: &[&str] = &[
    "identity",
    "setting",
    "secret",
    "blob",
    "template_file",
    "template_version",
    "ai_conversation",
    "ai_record",
    "ai_job",
    "ai_file",
    "ai_seen",
    "library_book",
    "library_file",
    "library_dir_status",
    "library_hidden",
    "library_own_book",
    "library_pending_blob",
    "library_removal",
    "library_book_removal",
    "tablet_book",
    "gateway_note",
    "unknown_request",
    "_sqlx_migrations",
];

/// Tables emptied in the copy: owner sign-in, devices and their grants, per-installation state.
pub const EMPTIED: &[&str] = &[
    "oc_users",
    "oc_passkeys",
    "oc_api_tokens",
    "oc_oidc_identities",
    "oc_preferences",
    "oc_sessions",
    "device",
    "grants",
    "enrollment",
    "setup_session",
    "setup_info",
    "tablet_probe",
    "tablet_notes",
    "gateway_checkpoint",
];

/// The `oc_*` entries of [`EMPTIED`], `oc_users` first (the others refer to it).
pub const AUTH: &[&str] =
    &["oc_users", "oc_passkeys", "oc_api_tokens", "oc_oidc_identities", "oc_preferences", "oc_sessions"];

fn db(e: sqlx::Error) -> Error {
    Error::Kit(OcError::from(e))
}

/// Writes a copy of the database to `out` (which must not exist) without the [`EMPTIED`] tables'
/// rows. On failure no file is left at `out`: before the tables are emptied it holds everything.
pub async fn snapshot(store: &Store, out: &Path) -> Result<(), Error> {
    let target = out.to_str().ok_or_else(|| Error::Config("The backup path is not valid text.".into()))?;
    sqlx::query("VACUUM INTO ?").bind(target).execute(store.pool()).await.map_err(db)?;
    let result = empty_tables(out, EMPTIED).await;
    if result.is_err() {
        remove_with_sidecars(out);
    }
    result
}

async fn empty_tables(out: &Path, tables: &[&str]) -> Result<(), Error> {
    let mut conn = SqliteConnectOptions::new()
        .filename(out)
        .foreign_keys(false)
        .journal_mode(SqliteJournalMode::Delete)
        .connect()
        .await
        .map_err(db)?;
    let result = async {
        for table in tables {
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
                    .bind(table)
                    .fetch_optional(&mut conn)
                    .await
                    .map_err(db)?;
            if exists.is_some() {
                sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM \"{table}\"")))
                    .execute(&mut conn)
                    .await
                    .map_err(db)?;
            }
        }
        sqlx::query("VACUUM").execute(&mut conn).await.map_err(db)?;
        Ok(())
    }
    .await;
    let closed = conn.close().await.map_err(db);
    result.and(closed)
}

/// Removes `path` and its `-wal` and `-shm` files, ignoring what is not there.
fn remove_with_sidecars(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}

/// Test hook: [`snapshot`]'s emptying step with the tables given, removing `out` on failure.
#[doc(hidden)]
pub async fn empty_or_remove(out: &Path, tables: &[&str]) -> Result<(), Error> {
    let r = empty_tables(out, tables).await;
    if r.is_err() {
        remove_with_sidecars(out);
    }
    r
}

/// Tables in the database that are in neither [`KEPT`] nor [`EMPTIED`]: a migration added one and
/// nobody decided whether a backup carries it.
pub async fn unclassified(pool: &SqlitePool) -> Result<Vec<String>, Error> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .map_err(db)?;
    Ok(names.into_iter().filter(|n| !KEPT.contains(&n.as_str()) && !EMPTIED.contains(&n.as_str())).collect())
}

/// A file the database names: its place in the archive and on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// `files/blobs/<file>`, `files/templates/<file>` or `files/ai-files/<file>`.
    pub archive: String,
    /// Relative to the data directory.
    pub disk: PathBuf,
}

/// A file name from the database that stays below its directory: relative, plain components only.
fn safe(name: &str) -> bool {
    !name.is_empty() && Path::new(name).components().all(|c| matches!(c, Component::Normal(_)))
}

/// The files the snapshot at `snapshot` names: `blob.file`, `template_file.file` and
/// `replaced_file`, `ai_file.file`; sorted, each once. A name that is not a plain relative path is
/// an error naming the table.
pub async fn referenced_files(snapshot: &Path) -> Result<Vec<FileRef>, Error> {
    let mut conn = SqliteConnectOptions::new().filename(snapshot).read_only(true).connect().await.map_err(db)?;
    let mut out = Vec::new();
    let sets = [
        ("blobs", "blob", "SELECT file FROM blob WHERE file IS NOT NULL"),
        ("templates", "template_file", "SELECT file FROM template_file"),
        ("templates", "template_file", "SELECT replaced_file FROM template_file WHERE replaced_file IS NOT NULL"),
        ("ai-files", "ai_file", "SELECT file FROM ai_file"),
    ];
    for (dir, table, sql) in sets {
        let files: Vec<String> = sqlx::query_scalar(sql).fetch_all(&mut conn).await.map_err(db)?;
        for f in files {
            if !safe(&f) {
                return Err(Error::Config(format!(
                    "The database names a file outside its directory (table {table}); the backup stopped."
                )));
            }
            out.push(FileRef { archive: format!("files/{dir}/{f}"), disk: Path::new(dir).join(&f) });
        }
    }
    conn.close().await.map_err(db)?;
    out.sort_by(|a, b| a.archive.cmp(&b.archive));
    out.dedup_by(|a, b| a.archive == b.archive);
    Ok(out)
}
