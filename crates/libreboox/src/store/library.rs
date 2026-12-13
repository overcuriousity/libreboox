//! The library mirror's journal: books published from WebDAV directories, what each remote file
//! was when last seen, and each directory's last check; for write-back, each book's ink signatures,
//! each copy written back, the tablet's page-name maps and the Gateway feeds' checkpoints; folders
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

/// A book's ink signatures (write-back).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InkState {
    /// Last written; `None`: never.
    pub sig: Option<String>,
    /// Last observed.
    pub seen_sig: Option<String>,
    /// When `seen_sig` was first observed.
    pub seen_at: Option<i64>,
}

/// A copy written back. `state`: writing (a PUT under way), written, conflict or error. `written_sig`/`written_at`: the
/// signature last written and when; on an error row (drawing failed, the stored original unreadable,
/// the server refused the write, an upload that failed), `written_sig` is the signature that failed,
/// so the same ink is not drawn again, or only after `retry_at` (see `library::writeback`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRow {
    pub account: String,
    pub path: String,
    pub book_id: String,
    pub state: String,
    pub error: Option<String>,
    pub written_sig: Option<String>,
    pub written_at: Option<i64>,
    /// SHA-256 of the bytes of a PUT that is under way or whose result was not stored yet.
    pub pending_sha256: Option<String>,
    /// SHA-256 of the last write known to have landed.
    pub written_sha256: Option<String>,
    /// Failed uploads in a row of `written_sig` (an error row); 0 otherwise.
    pub attempts: i64,
    /// Unix ms before which `written_sig` is not uploaded again (after a failed upload).
    pub retry_at: Option<i64>,
}

/// What the last write-back of a book left out: strokes on side notes, other marks (typed text,
/// shapes, erasers) and strokes that matched no page of the PDF.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InkNote {
    pub side_notes: i64,
    pub other: i64,
    pub unplaced: i64,
}

/// A book's page-name map as the tablet last stored it (`updated_at` is the tablet's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteMap {
    pub map_json: String,
    pub updated_at: i64,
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

    /// The remote files holding this book's bytes (any folder; the caller filters by mode).
    pub async fn writable_copies(&self, book_id: &str) -> Result<Vec<FileRow>, Error> {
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

    /// Every remote file holding a PDF book's bytes, with that book's id; book by book (oldest
    /// first), each book's files by account and path. The caller filters by folder mode.
    pub async fn pdf_copies(&self) -> Result<Vec<(String, FileRow)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT b.book_id AS "book_id!", f.account AS "account!", f.path AS "path!", f.size, f.etag, f.modified,
                      f.sha256, f.note, f.seen_at
               FROM library_file f JOIN library_book b ON b.sha256 = f.sha256
               WHERE b.ext = 'pdf' ORDER BY b.created_at, b.book_id, f.account, f.path"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let file = FileRow {
                    account: r.account,
                    path: r.path,
                    size: r.size,
                    etag: r.etag,
                    modified: r.modified,
                    sha256: r.sha256,
                    note: r.note,
                    seen_at: r.seen_at,
                };
                (r.book_id, file)
            })
            .collect())
    }

    /// `None` when there is no such book.
    pub async fn ink_state(&self, book_id: &str) -> Result<Option<InkState>, Error> {
        sqlx::query_as!(
            InkState,
            "SELECT ink_sig AS sig, ink_seen_sig AS seen_sig, ink_seen_at AS seen_at FROM library_book WHERE book_id = ?",
            book_id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// Records `sig` as observed first at `at`.
    pub async fn set_ink_seen(&self, book_id: &str, sig: &str, at: i64) -> Result<(), Error> {
        sqlx::query!("UPDATE library_book SET ink_seen_sig = ?, ink_seen_at = ? WHERE book_id = ?", sig, at, book_id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Records `sig` as written.
    pub async fn set_ink_written(&self, book_id: &str, sig: &str) -> Result<(), Error> {
        sqlx::query!("UPDATE library_book SET ink_sig = ? WHERE book_id = ?", sig, book_id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Every copy written back (or tried), for the status.
    pub async fn library_writes(&self) -> Result<Vec<WriteRow>, Error> {
        sqlx::query_as!(
            WriteRow,
            r#"SELECT account AS "account!", path AS "path!", book_id, state, error, written_sig, written_at,
                      pending_sha256, written_sha256, attempts, retry_at
               FROM library_write ORDER BY account, path"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// Records what the last write-back of the book left out.
    pub async fn set_ink_note(&self, book_id: &str, n: &InkNote) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_ink_note (book_id, side_notes, other, unplaced) VALUES (?, ?, ?, ?)
             ON CONFLICT(book_id) DO UPDATE SET side_notes = excluded.side_notes, other = excluded.other,
               unplaced = excluded.unplaced",
            book_id,
            n.side_notes,
            n.other,
            n.unplaced
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// The left-out counts of every book that has any.
    pub async fn ink_notes(&self) -> Result<Vec<(String, InkNote)>, Error> {
        let rows = sqlx::query!(r#"SELECT book_id AS "book_id!", side_notes, other, unplaced FROM library_ink_note"#)
            .fetch_all(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.book_id, InkNote { side_notes: r.side_notes, other: r.other, unplaced: r.unplaced }))
            .collect())
    }

    pub async fn library_write(&self, account: &str, path: &str) -> Result<Option<WriteRow>, Error> {
        sqlx::query_as!(
            WriteRow,
            r#"SELECT account AS "account!", path AS "path!", book_id, state, error, written_sig, written_at,
                      pending_sha256, written_sha256, attempts, retry_at
               FROM library_write WHERE account = ? AND path = ?"#,
            account,
            path
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn upsert_library_write(&self, w: &WriteRow) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_write (account, path, book_id, state, error, written_sig, written_at, pending_sha256,
               written_sha256, attempts, retry_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(account, path) DO UPDATE SET book_id = excluded.book_id, state = excluded.state,
               error = excluded.error, written_sig = excluded.written_sig, written_at = excluded.written_at,
               pending_sha256 = excluded.pending_sha256, written_sha256 = excluded.written_sha256,
               attempts = excluded.attempts, retry_at = excluded.retry_at",
            w.account,
            w.path,
            w.book_id,
            w.state,
            w.error,
            w.written_sig,
            w.written_at,
            w.pending_sha256,
            w.written_sha256,
            w.attempts,
            w.retry_at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Copies of `account` (every account when `None`) that wait after a failed upload or a refused
    /// write are tried again at the next write-back tick: the owner changed the account or asked
    /// for a check. Their error stays shown until then.
    pub async fn retry_writes_now(&self, account: Option<&str>) -> Result<(), Error> {
        let forbidden = crate::library::writeback::FORBIDDEN;
        sqlx::query!(
            "UPDATE library_write SET attempts = 0, retry_at = NULL,
               written_sig = CASE WHEN error = ? THEN NULL ELSE written_sig END
             WHERE state = 'error' AND (retry_at IS NOT NULL OR error = ?) AND (? IS NULL OR account = ?)",
            forbidden,
            forbidden,
            account,
            account
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn note_map(&self, book_id: &str) -> Result<Option<NoteMap>, Error> {
        sqlx::query_as!(NoteMap, "SELECT map_json, updated_at FROM reader_note_map WHERE book_id = ?", book_id)
            .fetch_optional(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    pub async fn upsert_note_map(&self, book_id: &str, map_json: &str, updated_at: i64) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO reader_note_map (book_id, map_json, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(book_id) DO UPDATE SET map_json = excluded.map_json, updated_at = excluded.updated_at",
            book_id,
            map_json,
            updated_at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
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

    /// Forgets one remote file: its `library_file` row and its write-back row.
    pub async fn forget_library_file(&self, account: &str, path: &str) -> Result<(), Error> {
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        sqlx::query!("DELETE FROM library_write WHERE account = ? AND path = ?", account, path)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        sqlx::query!("DELETE FROM library_file WHERE account = ? AND path = ?", account, path)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(())
    }

    /// Forgets a book: the rows of every file holding its bytes, its write-back and page-map rows,
    /// then the book itself. The same bytes seen again later become a new book.
    pub async fn forget_book(&self, book_id: &str) -> Result<(), Error> {
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        sqlx::query!(
            "DELETE FROM library_write WHERE book_id = ?1 OR (account, path) IN (SELECT f.account, f.path
               FROM library_file f JOIN library_book b ON b.sha256 = f.sha256 WHERE b.book_id = ?1)",
            book_id
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        sqlx::query!(
            "DELETE FROM library_file WHERE sha256 = (SELECT sha256 FROM library_book WHERE book_id = ?)",
            book_id
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        sqlx::query!("DELETE FROM reader_note_map WHERE book_id = ?", book_id)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        sqlx::query!("DELETE FROM library_ink_note WHERE book_id = ?", book_id)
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
