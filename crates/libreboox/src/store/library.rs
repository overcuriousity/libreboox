//! The library mirror's journal: books published from WebDAV directories, what each remote file
//! was when last seen, and each directory's last check; the Gateway feeds' checkpoints; folders
//! removed together with their books; single books to remove or hide, and the hidden hashes. Times
//! are Unix milliseconds.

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

/// [`Store::insert_book_from`]: a book from a WebDAV folder.
pub const SOURCE_WEBDAV: &str = "webdav";
/// [`Store::insert_book_from`]: a book uploaded in the web app.
pub const SOURCE_UPLOAD: &str = "upload";

/// One book of the catalog: a journalled book (source `webdav` or `upload`) or a book a tablet put
/// into the cloud library (source `tablet`, `state` "published").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogBook {
    pub book_id: String,
    pub name: String,
    pub size: i64,
    pub source: String,
    pub state: String,
    /// A Remove or Hide waits for its Undo window.
    pub removing: bool,
    /// Where a WebDAV book was found first (empty otherwise).
    pub account: String,
    pub path: String,
    pub created_at: i64,
}

/// [`CatalogBook::source`] of a book a tablet uploaded.
pub const SOURCE_TABLET: &str = "tablet";

/// A book a tablet put into the cloud library (`tablet_book`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabletBook {
    pub doc_id: String,
    pub book_id: String,
    pub name: String,
    pub size: i64,
    pub ext: String,
    pub oss_key: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A content hash the mirror does not publish (Hide), with the name it had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenRow {
    pub sha256: String,
    pub name: String,
    pub hidden_at: i64,
}

/// A Remove or Hide of one book whose Undo window has ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookRemoval {
    pub book_id: String,
    pub requested_at: i64,
    pub hide: bool,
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

    /// A book from a WebDAV folder. Fails when the book id or the SHA-256 is taken already.
    pub async fn insert_book(&self, b: &BookRow) -> Result<(), Error> {
        self.insert_book_from(b, SOURCE_WEBDAV).await
    }

    /// A book with its source ([`SOURCE_WEBDAV`] or [`SOURCE_UPLOAD`]). Fails when the book id or
    /// the SHA-256 is taken already.
    pub async fn insert_book_from(&self, b: &BookRow, source: &str) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_book (book_id, sha256, fingerprint, size, ext, name, account, path, state,
               error, published_at, created_at, updated_at, source)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
            b.updated_at,
            source
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn book_by_id(&self, book_id: &str) -> Result<Option<BookRow>, Error> {
        sqlx::query_as!(
            BookRow,
            r#"SELECT book_id AS "book_id!", sha256 AS "sha256!", fingerprint, size, ext, name, account, path, state,
                      error, published_at, created_at, updated_at FROM library_book WHERE book_id = ?"#,
            book_id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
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

    /// Forgets a book: the rows of every file holding its bytes, a waiting Remove or Hide, then the
    /// book itself. The same bytes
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
        sqlx::query!("DELETE FROM library_book_removal WHERE book_id = ?", book_id)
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

    /// Books (journalled and the tablet's) whose name contains `pattern` (a `LIKE` pattern, `\`
    /// escapes), newest first.
    pub async fn catalog(&self, pattern: &str, limit: i64, offset: i64) -> Result<Vec<CatalogBook>, Error> {
        sqlx::query_as!(
            CatalogBook,
            r#"SELECT book_id AS "book_id!", name AS "name!", size AS "size!", source AS "source!", state AS "state!",
                      removing AS "removing!: bool", account AS "account!", path AS "path!",
                      created_at AS "created_at!"
               FROM (SELECT b.book_id, b.name, b.size, b.source, b.state, r.book_id IS NOT NULL AS removing,
                            b.account, b.path, b.created_at
                     FROM library_book b LEFT JOIN library_book_removal r ON r.book_id = b.book_id
                     UNION ALL
                     SELECT t.book_id, t.name, t.size, 'tablet', 'published', 0, '', '', t.created_at
                     FROM tablet_book t)
               WHERE name LIKE ?1 ESCAPE '\'
               ORDER BY created_at DESC, book_id LIMIT ?2 OFFSET ?3"#,
            pattern,
            limit,
            offset
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn catalog_count(&self, pattern: &str) -> Result<i64, Error> {
        sqlx::query_scalar!(
            r#"SELECT (SELECT COUNT(*) FROM library_book WHERE name LIKE ?1 ESCAPE '\')
                    + (SELECT COUNT(*) FROM tablet_book WHERE name LIKE ?1 ESCAPE '\') AS "n!: i64""#,
            pattern
        )
        .fetch_one(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn upsert_tablet_book(&self, t: &TabletBook) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO tablet_book (doc_id, book_id, name, size, ext, oss_key, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(doc_id) DO UPDATE SET book_id = excluded.book_id, name = excluded.name, size = excluded.size,
               ext = excluded.ext, oss_key = excluded.oss_key, created_at = excluded.created_at,
               updated_at = excluded.updated_at",
            t.doc_id,
            t.book_id,
            t.name,
            t.size,
            t.ext,
            t.oss_key,
            t.created_at,
            t.updated_at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn forget_tablet_book(&self, doc_id: &str) -> Result<(), Error> {
        sqlx::query!("DELETE FROM tablet_book WHERE doc_id = ?", doc_id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Asks for a book's Remove (or Hide); the minute tick runs it once `now + UNDO_MS` passed.
    /// Asking again starts the window again.
    pub async fn request_book_removal(&self, book_id: &str, hide: bool, now: i64) -> Result<(), Error> {
        let until = now + i64::from(oc_kit::trash::UNDO_MS);
        sqlx::query!(
            "INSERT INTO library_book_removal (book_id, requested_at, hide, undo_until) VALUES (?, ?, ?, ?)
             ON CONFLICT(book_id) DO UPDATE SET requested_at = excluded.requested_at, hide = excluded.hide,
               undo_until = excluded.undo_until",
            book_id,
            now,
            hide,
            until
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Undo: false when nothing waited for that book (it was removed already, or never asked for).
    pub async fn cancel_book_removal(&self, book_id: &str) -> Result<bool, Error> {
        let n = sqlx::query!("DELETE FROM library_book_removal WHERE book_id = ?", book_id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?
            .rows_affected();
        Ok(n > 0)
    }

    /// The Removes and Hides whose Undo window ended by `now`, oldest first.
    pub async fn due_book_removals(&self, now: i64) -> Result<Vec<BookRemoval>, Error> {
        sqlx::query_as!(
            BookRemoval,
            r#"SELECT book_id AS "book_id!", requested_at, hide AS "hide: bool" FROM library_book_removal
               WHERE undo_until <= ? ORDER BY requested_at, book_id"#,
            now
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn hide(&self, sha256: &str, name: &str, at: i64) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_hidden (sha256, name, hidden_at) VALUES (?, ?, ?)
             ON CONFLICT(sha256) DO UPDATE SET name = excluded.name, hidden_at = excluded.hidden_at",
            sha256,
            name,
            at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn is_hidden(&self, sha256: &str) -> Result<bool, Error> {
        let n = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM library_hidden WHERE sha256 = ?"#, sha256)
            .fetch_one(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(n > 0)
    }

    /// Hidden hashes whose name contains `pattern` (`LIKE`, `\` escapes), most recently hidden first.
    pub async fn hidden(&self, pattern: &str, limit: i64, offset: i64) -> Result<Vec<HiddenRow>, Error> {
        sqlx::query_as!(
            HiddenRow,
            r#"SELECT sha256 AS "sha256!", name, hidden_at FROM library_hidden WHERE name LIKE ?1 ESCAPE '\'
               ORDER BY hidden_at DESC, sha256 LIMIT ?2 OFFSET ?3"#,
            pattern,
            limit,
            offset
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn hidden_count(&self, pattern: &str) -> Result<i64, Error> {
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM library_hidden WHERE name LIKE ? ESCAPE '\'"#, pattern)
            .fetch_one(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    /// Shows a hidden hash again: its row goes, and so do the rows of files holding it, so the next
    /// pass downloads them and publishes a new book. False when it was not hidden.
    pub async fn unhide(&self, sha256: &str) -> Result<bool, Error> {
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let n = sqlx::query!("DELETE FROM library_hidden WHERE sha256 = ?", sha256)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?
            .rows_affected();
        sqlx::query!("DELETE FROM library_file WHERE sha256 = ?", sha256)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(n > 0)
    }

    pub async fn tablet_book(&self, book_id: &str) -> Result<Option<TabletBook>, Error> {
        sqlx::query_as!(
            TabletBook,
            r#"SELECT doc_id AS "doc_id!", book_id, name, size, ext, oss_key, created_at, updated_at
               FROM tablet_book WHERE book_id = ? LIMIT 1"#,
            book_id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// How many books the files of `account` at or under `path` (relative, no slashes around)
    /// hold, counting each content once.
    pub async fn folder_book_count(&self, account: &str, path: &str) -> Result<i64, Error> {
        let prefix = if path.is_empty() { "%".to_owned() } else { format!("{}/%", like_escape(path)) };
        sqlx::query_scalar!(
            r#"SELECT COUNT(DISTINCT f.sha256) AS "n!: i64" FROM library_file f
               JOIN library_book b ON b.sha256 = f.sha256
               WHERE f.account = ? AND f.path LIKE ? ESCAPE '\' AND f.note IS NULL"#,
            account,
            prefix
        )
        .fetch_one(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }
}

/// `s` with `%`, `_` and `\` escaped for `LIKE … ESCAPE '\'`.
pub fn like_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}
