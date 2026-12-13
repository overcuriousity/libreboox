//! The library mirror's journal: books published from WebDAV directories, what each remote file
//! was when last seen, and each directory's last check; the Gateway feeds' checkpoints; folders
//! removed together with their books. Times are Unix milliseconds.

use oc_kit::OcError;

use super::Store;
use crate::error::Error;

/// A book of the library. `state`: stored, record, commit, published or blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookRow {
    pub book_id: String,
    pub sha256: String,
    pub fingerprint: String,
    pub size: i64,
    pub ext: String,
    pub name: String,
    pub account: String,
    pub path: String,
    pub state: String,
    pub error: Option<String>,
    pub published_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A remote file as last seen. `sha256` is `None` for a skipped file, then `note` says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub account: String,
    pub path: String,
    pub size: i64,
    pub etag: Option<String>,
    pub modified: Option<i64>,
    pub sha256: Option<String>,
    pub note: Option<String>,
    pub seen_at: i64,
}

/// A directory's last check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirStatus {
    pub dir_id: String,
    pub checked_at: Option<i64>,
    pub error: Option<String>,
}

/// A folder removed together with its books, until they are all removed (`library::removal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalRow {
    pub id: String,
    pub account: String,
    pub path: String,
    pub subfolders: bool,
    pub requested_at: i64,
}

impl Store {
    pub async fn library_file(&self, account: &str, path: &str) -> Result<Option<FileRow>, Error> {
        sqlx::query_as!(
            FileRow,
            r#"SELECT account, path, size, etag, modified, sha256, note, seen_at
               FROM library_file WHERE account = ? AND path = ?"#,
            account,
            path
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn upsert_library_file(&self, f: &FileRow) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_file (account, path, size, etag, modified, sha256, note, seen_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(account, path) DO UPDATE SET size = excluded.size, etag = excluded.etag,
               modified = excluded.modified, sha256 = excluded.sha256, note = excluded.note,
               seen_at = excluded.seen_at",
            f.account,
            f.path,
            f.size,
            f.etag,
            f.modified,
            f.sha256,
            f.note,
            f.seen_at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn book_by_sha(&self, sha: &str) -> Result<Option<BookRow>, Error> {
        sqlx::query_as!(
            BookRow,
            r#"SELECT book_id AS "book_id!", sha256 AS "sha256!", fingerprint, size, ext, name, account, path, state,
                      error, published_at, created_at, updated_at FROM library_book WHERE sha256 = ?"#,
            sha
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn book_by_fingerprint(&self, fp: &str) -> Result<Option<BookRow>, Error> {
        sqlx::query_as!(
            BookRow,
            r#"SELECT book_id AS "book_id!", sha256 AS "sha256!", fingerprint, size, ext, name, account, path, state,
                      error, published_at, created_at, updated_at FROM library_book WHERE fingerprint = ? ORDER BY created_at LIMIT 1"#,
            fp
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// Fails when the book id or the SHA-256 is taken already.
    pub async fn insert_book(&self, b: &BookRow) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_book (book_id, sha256, fingerprint, size, ext, name, account, path, state,
               error, published_at, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            b.book_id,
            b.sha256,
            b.fingerprint,
            b.size,
            b.ext,
            b.name,
            b.account,
            b.path,
            b.state,
            b.error,
            b.published_at,
            b.created_at,
            b.updated_at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Sets the state and error; `published_at` is written only when given and never changed once set.
    pub async fn set_book_state(
        &self,
        book_id: &str,
        state: &str,
        error: Option<&str>,
        published_at: Option<i64>,
    ) -> Result<(), Error> {
        let now = self.now().saturating_mul(1000);
        sqlx::query!(
            "UPDATE library_book SET state = ?, error = ?, published_at = COALESCE(published_at, ?),
               updated_at = ? WHERE book_id = ?",
            state,
            error,
            published_at,
            now,
            book_id
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Books still to publish (stored, record or commit), oldest first.
    pub async fn unpublished_books(&self) -> Result<Vec<BookRow>, Error> {
        sqlx::query_as!(
            BookRow,
            r#"SELECT book_id AS "book_id!", sha256 AS "sha256!", fingerprint, size, ext, name, account, path, state,
                      error, published_at, created_at, updated_at FROM library_book
               WHERE state IN ('stored', 'record', 'commit') ORDER BY created_at, book_id"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// The newest books first.
    pub async fn recent_books(&self, limit: i64) -> Result<Vec<BookRow>, Error> {
        sqlx::query_as!(
            BookRow,
            r#"SELECT book_id AS "book_id!", sha256 AS "sha256!", fingerprint, size, ext, name, account, path, state,
                      error, published_at, created_at, updated_at FROM library_book ORDER BY created_at DESC, book_id LIMIT ?"#,
            limit
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn set_dir_status(&self, dir_id: &str, checked_at: i64, error: Option<&str>) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_dir_status (dir_id, checked_at, error) VALUES (?, ?, ?)
             ON CONFLICT(dir_id) DO UPDATE SET checked_at = excluded.checked_at, error = excluded.error",
            dir_id,
            checked_at,
            error
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Skipped files by reason (`too_large`, `invalid`, `fingerprint_taken`) and their counts.
    pub async fn skipped_counts(&self) -> Result<Vec<(String, i64)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT note AS "note!", COUNT(*) AS "n!: i64" FROM library_file
               WHERE sha256 IS NULL AND note IS NOT NULL GROUP BY note ORDER BY note"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows.into_iter().map(|r| (r.note, r.n)).collect())
    }

    /// Files whose bytes are a book first seen at another file (shown as duplicates).
    pub async fn duplicate_count(&self) -> Result<i64, Error> {
        sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM library_file f JOIN library_book b ON b.sha256 = f.sha256
               WHERE b.account <> f.account OR b.path <> f.path"#
        )
        .fetch_one(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// Books that were not added because their record id is in use on the tablet.
    pub async fn blocked_count(&self) -> Result<i64, Error> {
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM library_book WHERE state = 'blocked'"#)
            .fetch_one(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    pub async fn dir_statuses(&self) -> Result<Vec<DirStatus>, Error> {
        sqlx::query_as!(
            DirStatus,
            r#"SELECT dir_id AS "dir_id!", checked_at, error FROM library_dir_status ORDER BY dir_id"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// The remote files holding this book's bytes (any folder).
    pub async fn copies_of(&self, book_id: &str) -> Result<Vec<FileRow>, Error> {
        sqlx::query_as!(
            FileRow,
            r#"SELECT f.account AS "account!", f.path AS "path!", f.size, f.etag, f.modified, f.sha256, f.note,
                      f.seen_at
               FROM library_file f JOIN library_book b ON b.sha256 = f.sha256
               WHERE b.book_id = ? ORDER BY f.account, f.path"#,
            book_id
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// The `since` value a Gateway changes feed was last read up to.
    pub async fn checkpoint(&self, feed: &str) -> Result<Option<String>, Error> {
        sqlx::query_scalar!("SELECT since FROM gateway_checkpoint WHERE feed = ?", feed)
            .fetch_optional(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    pub async fn set_checkpoint(&self, feed: &str, since: &str) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO gateway_checkpoint (feed, since) VALUES (?, ?)
             ON CONFLICT(feed) DO UPDATE SET since = excluded.since",
            feed,
            since
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn insert_removal(&self, r: &RemovalRow) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_removal (id, account, path, subfolders, requested_at) VALUES (?, ?, ?, ?, ?)",
            r.id,
            r.account,
            r.path,
            r.subfolders,
            r.requested_at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Pending removals, oldest first.
    pub async fn removals(&self) -> Result<Vec<RemovalRow>, Error> {
        sqlx::query_as!(
            RemovalRow,
            r#"SELECT id AS "id!", account, path, subfolders AS "subfolders: bool", requested_at
               FROM library_removal ORDER BY requested_at, id"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn delete_removal(&self, id: &str) -> Result<(), Error> {
        sqlx::query!("DELETE FROM library_removal WHERE id = ?", id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Every remote file of `account` as last seen (books and skipped files), by path.
    pub async fn library_files_of(&self, account: &str) -> Result<Vec<FileRow>, Error> {
        sqlx::query_as!(
            FileRow,
            r#"SELECT account AS "account!", path AS "path!", size, etag, modified, sha256, note, seen_at
               FROM library_file WHERE account = ? ORDER BY path"#,
            account
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// Forgets one remote file: its `library_file` row.
    pub async fn forget_library_file(&self, account: &str, path: &str) -> Result<(), Error> {
        sqlx::query!("DELETE FROM library_file WHERE account = ? AND path = ?", account, path)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Forgets a book: the rows of every file holding its bytes, then the book itself. The same bytes
    /// seen again later become a new book.
    pub async fn forget_book(&self, book_id: &str) -> Result<(), Error> {
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        sqlx::query!(
            "DELETE FROM library_file WHERE sha256 = (SELECT sha256 FROM library_book WHERE book_id = ?)",
            book_id
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        sqlx::query!("DELETE FROM library_book WHERE book_id = ?", book_id)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(())
    }
}
