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
    /// A Remove or Hide waits for its Undo window (or the minute tick).
    pub removing: bool,
    /// The waiting removal is the owner's (Remove or Hide), so it can be undone.
    pub undoable: bool,
    /// An upload (or "Remove folder, keep books") holds the book.
    pub uploaded: bool,
    /// The tablet took the book out of its cloud library.
    pub tablet_deleted: bool,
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
    /// False while the record's file is not in libreboox's store yet: kept, not listed.
    pub stored: bool,
    /// The record's `hashTag` (the BOOX fingerprint).
    pub hash_tag: Option<String>,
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
    /// A check after a file changed or went away upstream, not the owner's Remove.
    pub orphan: bool,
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

    /// A book with its source ([`SOURCE_WEBDAV`] or [`SOURCE_UPLOAD`]; an upload also sets
    /// `uploaded`); its pending object row ([`Store::add_pending_blob`]) goes in the same
    /// transaction. Fails when the book id or the SHA-256 is taken already.
    pub async fn insert_book_from(&self, b: &BookRow, source: &str) -> Result<(), Error> {
        match self.try_insert_book(b, source).await? {
            true => Ok(()),
            false => Err(OcError::Conflict("A book with these bytes exists already.".into()).into()),
        }
    }

    /// [`Store::insert_book_from`], but `Ok(false)` when another book has the same SHA-256 (two
    /// adds of the same bytes at once).
    pub async fn try_insert_book(&self, b: &BookRow, source: &str) -> Result<bool, Error> {
        let fold = fold(&b.name);
        let uploaded = source == SOURCE_UPLOAD;
        let key = crate::library::book::native_key(self.uid(), &b.book_id, &b.ext);
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let inserted = sqlx::query!(
            "INSERT INTO library_book (book_id, sha256, fingerprint, size, ext, name, account, path, state,
               error, published_at, created_at, updated_at, source, name_fold, uploaded)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
            source,
            fold,
            uploaded
        )
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(sqlx::Error::Database(d)) if d.is_unique_violation() && d.message().contains("sha256") => {
                return Ok(false);
            }
            Err(e) => return Err(OcError::from(e).into()),
        }
        sqlx::query!("DELETE FROM library_pending_blob WHERE key = ?", key)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(true)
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

    /// Books (journalled and the tablet's stored ones) whose folded name ([`fold`]) matches
    /// `pattern` (a `LIKE` pattern over folded text, `\` escapes), newest first. A tablet's book
    /// with the bytes of a journalled book, or of an older tablet book, is listed once.
    pub async fn catalog(&self, pattern: &str, limit: i64, offset: i64) -> Result<Vec<CatalogBook>, Error> {
        sqlx::query_as!(
            CatalogBook,
            r#"SELECT book_id AS "book_id!", name AS "name!", size AS "size!", source AS "source!", state AS "state!",
                      removing AS "removing!: bool", undoable AS "undoable!: bool", uploaded AS "uploaded!: bool",
                      tablet_deleted AS "tablet_deleted!: bool", account AS "account!", path AS "path!",
                      created_at AS "created_at!"
               FROM (SELECT b.book_id, b.name, b.size, b.source, b.state, r.book_id IS NOT NULL AS removing,
                            (r.book_id IS NOT NULL AND r.orphan = 0 AND r.claimed = 0) AS undoable,
                            b.uploaded, b.tablet_deleted_at IS NOT NULL AS tablet_deleted,
                            b.account, b.path, b.created_at, b.name_fold
                     FROM library_book b LEFT JOIN library_book_removal r ON r.book_id = b.book_id
                     UNION ALL
                     SELECT t.book_id, t.name, t.size, 'tablet', 'published', 0, 0, 0, 0, '', '', t.created_at,
                            t.name_fold
                     FROM tablet_book t WHERE t.stored = 1 AND (t.sha256 IS NULL OR (
                       NOT EXISTS (SELECT 1 FROM library_book b WHERE b.sha256 = t.sha256)
                       AND NOT EXISTS (SELECT 1 FROM tablet_book o WHERE o.stored = 1 AND o.sha256 = t.sha256
                         AND (o.created_at < t.created_at OR (o.created_at = t.created_at AND o.doc_id < t.doc_id))))))
               WHERE name_fold LIKE ?1 ESCAPE '\'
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
            r#"SELECT (SELECT COUNT(*) FROM library_book WHERE name_fold LIKE ?1 ESCAPE '\')
                    + (SELECT COUNT(*) FROM tablet_book t WHERE t.stored = 1 AND t.name_fold LIKE ?1 ESCAPE '\'
                       AND (t.sha256 IS NULL OR (
                         NOT EXISTS (SELECT 1 FROM library_book b WHERE b.sha256 = t.sha256)
                         AND NOT EXISTS (SELECT 1 FROM tablet_book o WHERE o.stored = 1 AND o.sha256 = t.sha256
                           AND (o.created_at < t.created_at OR (o.created_at = t.created_at AND o.doc_id < t.doc_id))))))
                    AS "n!: i64""#,
            pattern
        )
        .fetch_one(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    pub async fn upsert_tablet_book(&self, t: &TabletBook) -> Result<(), Error> {
        let fold = fold(&t.name);
        sqlx::query!(
            "INSERT INTO tablet_book (doc_id, book_id, name, size, ext, oss_key, created_at, updated_at, name_fold,
               stored, hash_tag)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(doc_id) DO UPDATE SET book_id = excluded.book_id, name = excluded.name, size = excluded.size,
               ext = excluded.ext, oss_key = excluded.oss_key, created_at = excluded.created_at,
               updated_at = excluded.updated_at, name_fold = excluded.name_fold, stored = excluded.stored,
               hash_tag = excluded.hash_tag,
               sha256 = CASE WHEN tablet_book.oss_key = excluded.oss_key AND excluded.stored = 1
                             THEN tablet_book.sha256 END",
            t.doc_id,
            t.book_id,
            t.name,
            t.size,
            t.ext,
            t.oss_key,
            t.created_at,
            t.updated_at,
            fold,
            t.stored,
            t.hash_tag
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// The tablet's records still waiting for their file: (document id, OSS key).
    pub async fn unstored_tablet_books(&self) -> Result<Vec<(String, String)>, Error> {
        let rows = sqlx::query!(r#"SELECT doc_id AS "doc_id!", oss_key FROM tablet_book WHERE stored = 0"#)
            .fetch_all(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(rows.into_iter().map(|r| (r.doc_id, r.oss_key)).collect())
    }

    /// The file of a waiting record arrived: list it with the stored size.
    pub async fn tablet_book_stored(&self, doc_id: &str, size: i64) -> Result<(), Error> {
        sqlx::query!("UPDATE tablet_book SET stored = 1, size = ? WHERE doc_id = ?", size, doc_id)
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
               undo_until = excluded.undo_until, orphan = 0, claimed = 0",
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

    /// Undo: false when no Remove or Hide of the owner's waits for that book, or the minute tick
    /// has started it (see [`Store::claim_book_removals`]). The notice's Undo pauses while
    /// hovered, so the window is not cut at `undo_until`.
    pub async fn cancel_book_removal(&self, book_id: &str) -> Result<bool, Error> {
        let n =
            sqlx::query!("DELETE FROM library_book_removal WHERE book_id = ? AND claimed = 0 AND orphan = 0", book_id)
                .execute(self.pool())
                .await
                .map_err(OcError::from)?
                .rows_affected();
        Ok(n > 0)
    }

    /// Drops a pending Remove or Hide whatever its window (the tick is done with it).
    pub async fn drop_book_removal(&self, book_id: &str) -> Result<bool, Error> {
        let n = sqlx::query!("DELETE FROM library_book_removal WHERE book_id = ?", book_id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?
            .rows_affected();
        Ok(n > 0)
    }

    /// Marks the Removes and Hides whose Undo window ended by `now` as started (no Undo from now
    /// on) and returns every started one, oldest first. Checks after an upstream change
    /// (`orphan`) are left out while `with_orphans` is false (a pass runs: a moved file may be
    /// found again in another folder).
    pub async fn claim_book_removals(&self, now: i64, with_orphans: bool) -> Result<Vec<BookRemoval>, Error> {
        sqlx::query!("UPDATE library_book_removal SET claimed = 1 WHERE undo_until <= ? AND orphan = 0", now)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        sqlx::query_as!(
            BookRemoval,
            r#"SELECT book_id AS "book_id!", requested_at, hide AS "hide: bool", orphan AS "orphan: bool"
               FROM library_book_removal
               WHERE claimed = 1 OR (orphan = 1 AND ? AND undo_until <= ?) ORDER BY requested_at, book_id"#,
            with_orphans,
            now
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// Asks the minute tick to remove `book_id` once no source holds it (a file of it changed or
    /// went away upstream). An owner's waiting Remove or Hide is left as it is.
    pub async fn request_orphan_check(&self, book_id: &str, now: i64) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO library_book_removal (book_id, requested_at, hide, undo_until, orphan) VALUES (?, ?, 0, ?, 1)
             ON CONFLICT(book_id) DO NOTHING",
            book_id,
            now,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Whether a Remove, Hide or check waits for `book_id`, and whether the owner can still undo it.
    pub async fn book_removal_state(&self, book_id: &str) -> Result<Option<bool>, Error> {
        let r = sqlx::query!(
            r#"SELECT (orphan = 0 AND claimed = 0) AS "undoable!: bool" FROM library_book_removal WHERE book_id = ?"#,
            book_id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(r.map(|r| r.undoable))
    }

    /// How many single-book removals wait (the owner's and checks after upstream changes).
    pub async fn book_removal_count(&self) -> Result<i64, Error> {
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM library_book_removal"#)
            .fetch_one(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    pub async fn hide(&self, sha256: &str, name: &str, at: i64) -> Result<(), Error> {
        let fold = fold(name);
        sqlx::query!(
            "INSERT INTO library_hidden (sha256, name, hidden_at, name_fold) VALUES (?, ?, ?, ?)
             ON CONFLICT(sha256) DO UPDATE SET name = excluded.name, hidden_at = excluded.hidden_at,
               name_fold = excluded.name_fold",
            sha256,
            name,
            at,
            fold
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
            r#"SELECT sha256 AS "sha256!", name, hidden_at FROM library_hidden WHERE name_fold LIKE ?1 ESCAPE '\'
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
        sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM library_hidden WHERE name_fold LIKE ? ESCAPE '\'"#,
            pattern
        )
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
            r#"SELECT doc_id AS "doc_id!", book_id, name, size, ext, oss_key, created_at, updated_at,
                      stored AS "stored: bool", hash_tag
               FROM tablet_book WHERE book_id = ? AND stored = 1 LIMIT 1"#,
            book_id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }
}

/// A book's sources and tablet state beside its [`BookRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookFlags {
    /// Where it came from first: [`SOURCE_WEBDAV`] or [`SOURCE_UPLOAD`].
    pub source: String,
    /// An upload (or "Remove folder, keep books") holds it.
    pub uploaded: bool,
    /// When the tablet took it out of its cloud library.
    pub tablet_deleted_at: Option<i64>,
}

impl Store {
    pub async fn book_flags(&self, book_id: &str) -> Result<Option<BookFlags>, Error> {
        let r = sqlx::query!(
            r#"SELECT source, uploaded AS "uploaded!: bool", tablet_deleted_at FROM library_book WHERE book_id = ?"#,
            book_id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(r.map(|r| BookFlags { source: r.source, uploaded: r.uploaded, tablet_deleted_at: r.tablet_deleted_at }))
    }

    /// Adds or drops the upload source of a book.
    pub async fn set_uploaded(&self, book_id: &str, uploaded: bool) -> Result<(), Error> {
        sqlx::query!("UPDATE library_book SET uploaded = ? WHERE book_id = ?", uploaded, book_id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Records (`Some`) or clears (`None`) that the tablet took the book out of its cloud library.
    pub async fn set_tablet_deleted(&self, book_id: &str, at: Option<i64>) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE library_book SET tablet_deleted_at = CASE WHEN ?1 IS NULL THEN NULL
               ELSE COALESCE(tablet_deleted_at, ?1) END WHERE book_id = ?2",
            at,
            book_id
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Gives a book deleted on the tablet a new id, to be published again as a new book: state
    /// `stored`, no publish time, not deleted. The old id stays in [`Store::is_own_book`].
    pub async fn renew_book_id(&self, old: &str, new: &str) -> Result<(), Error> {
        let now = self.now().saturating_mul(1000);
        sqlx::query!(
            "UPDATE library_book SET book_id = ?, state = 'stored', error = NULL, published_at = NULL,
               tablet_deleted_at = NULL, updated_at = ? WHERE book_id = ?",
            new,
            now,
            old
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Records that libreboox wrote the Library record of `book_id`.
    pub async fn add_own_book(&self, book_id: &str, at: i64) -> Result<(), Error> {
        sqlx::query!("INSERT OR IGNORE INTO library_own_book (book_id, at) VALUES (?, ?)", book_id, at)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Whether libreboox wrote the Library record of `book_id` (now or before).
    pub async fn is_own_book(&self, book_id: &str) -> Result<bool, Error> {
        let n = sqlx::query_scalar!(
            r#"SELECT (EXISTS (SELECT 1 FROM library_own_book WHERE book_id = ?1)
                      OR EXISTS (SELECT 1 FROM library_book WHERE book_id = ?1 AND state <> 'blocked'
                                 AND state <> 'stored')) AS "n!: bool""#,
            book_id
        )
        .fetch_one(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(n)
    }

    /// Every remote file as last seen, by account and path.
    pub async fn all_library_files(&self) -> Result<Vec<FileRow>, Error> {
        sqlx::query_as!(
            FileRow,
            r#"SELECT account AS "account!", path AS "path!", size, etag, modified, sha256, note, seen_at
               FROM library_file ORDER BY account, path"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// Files whose bytes another file has too, the other one first by account and path: (account, path).
    pub async fn duplicate_files(&self) -> Result<Vec<(String, String)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT f.account AS "account!", f.path AS "path!" FROM library_file f
               WHERE f.sha256 IS NOT NULL AND f.note IS NULL AND EXISTS (SELECT 1 FROM library_file g
                 WHERE g.sha256 = f.sha256 AND g.note IS NULL
                   AND (g.account < f.account OR (g.account = f.account AND g.path < f.path)))"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows.into_iter().map(|r| (r.account, r.path)).collect())
    }

    /// The content hashes of every book.
    pub async fn book_hashes(&self) -> Result<Vec<String>, Error> {
        sqlx::query_scalar!(r#"SELECT sha256 AS "s!" FROM library_book"#)
            .fetch_all(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    /// A file of `account` with this size and ETag whose bytes are known (a moved or renamed file).
    pub async fn file_by_size_etag(&self, account: &str, size: i64, etag: &str) -> Result<Option<FileRow>, Error> {
        sqlx::query_as!(
            FileRow,
            r#"SELECT account AS "account!", path AS "path!", size, etag, modified, sha256, note, seen_at
               FROM library_file WHERE account = ? AND size = ? AND etag = ? AND sha256 IS NOT NULL
                 AND note IS NULL LIMIT 1"#,
            account,
            size,
            etag
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// The tablet's stored book with these bytes, the oldest first.
    pub async fn tablet_book_by_sha(&self, sha: &str) -> Result<Option<TabletBook>, Error> {
        sqlx::query_as!(
            TabletBook,
            r#"SELECT doc_id AS "doc_id!", book_id, name, size, ext, oss_key, created_at, updated_at,
                      stored AS "stored: bool", hash_tag
               FROM tablet_book WHERE sha256 = ? AND stored = 1 ORDER BY created_at, doc_id LIMIT 1"#,
            sha
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// The tablet's stored book with this `hashTag` (BOOX fingerprint), the oldest first.
    pub async fn tablet_book_by_hash_tag(&self, tag: &str) -> Result<Option<TabletBook>, Error> {
        sqlx::query_as!(
            TabletBook,
            r#"SELECT doc_id AS "doc_id!", book_id, name, size, ext, oss_key, created_at, updated_at,
                      stored AS "stored: bool", hash_tag
               FROM tablet_book WHERE hash_tag = ? AND stored = 1 ORDER BY created_at, doc_id LIMIT 1"#,
            tag
        )
        .fetch_optional(self.pool())
        .await
        .map_err(|e| OcError::from(e).into())
    }

    /// The tablet's stored books whose content hash is not computed yet: (document id, OSS key).
    pub async fn tablet_books_without_hash(&self) -> Result<Vec<(String, String)>, Error> {
        let rows =
            sqlx::query!(r#"SELECT doc_id AS "doc_id!", oss_key FROM tablet_book WHERE stored = 1 AND sha256 IS NULL"#)
                .fetch_all(self.pool())
                .await
                .map_err(OcError::from)?;
        Ok(rows.into_iter().map(|r| (r.doc_id, r.oss_key)).collect())
    }

    pub async fn set_tablet_book_hash(&self, doc_id: &str, sha: &str) -> Result<(), Error> {
        sqlx::query!("UPDATE tablet_book SET sha256 = ? WHERE doc_id = ?", sha, doc_id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Forgets the rows of WebDAV files skipped because a tablet book had their bytes, where no
    /// stored tablet book has them any more: the next pass reads them again.
    pub async fn forget_files_of_gone_tablet_books(&self) -> Result<(), Error> {
        sqlx::query!(
            "DELETE FROM library_file WHERE note = 'on_tablet' AND sha256 NOT IN
               (SELECT sha256 FROM tablet_book WHERE stored = 1 AND sha256 IS NOT NULL)"
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Notes that libreboox is about to store `key` for the new book `book_id`.
    pub async fn add_pending_blob(&self, key: &str, book_id: &str, at: i64) -> Result<(), Error> {
        sqlx::query!(
            "INSERT OR REPLACE INTO library_pending_blob (key, book_id, created_at) VALUES (?, ?, ?)",
            key,
            book_id,
            at
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Objects noted by [`Store::add_pending_blob`] before `before` whose book row never came:
    /// (key, book id). A row whose book exists is dropped on the way.
    pub async fn stale_pending_blobs(&self, before: i64) -> Result<Vec<(String, String)>, Error> {
        sqlx::query!("DELETE FROM library_pending_blob WHERE book_id IN (SELECT book_id FROM library_book)")
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        let rows = sqlx::query!(
            r#"SELECT key AS "key!", book_id FROM library_pending_blob WHERE created_at < ? ORDER BY key"#,
            before
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows.into_iter().map(|r| (r.key, r.book_id)).collect())
    }

    pub async fn drop_pending_blob(&self, key: &str) -> Result<(), Error> {
        sqlx::query!("DELETE FROM library_pending_blob WHERE key = ?", key)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Whether the one-time step `key` (a `setting` row) has run.
    pub async fn library_step_done(&self, key: &str) -> Result<bool, Error> {
        let n = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM setting WHERE key = ?"#, key)
            .fetch_one(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(n > 0)
    }

    pub async fn set_library_step_done(&self, key: &str) -> Result<(), Error> {
        let now = self.now();
        sqlx::query!(
            "INSERT INTO setting (key, value, updated_at) VALUES (?, '1', ?) ON CONFLICT(key) DO NOTHING",
            key,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// How many books libreboox journals (uploads and WebDAV).
    pub async fn library_book_count(&self) -> Result<i64, Error> {
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM library_book"#)
            .fetch_one(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    /// How many books the tablet took out of its cloud library.
    pub async fn tablet_deleted_count(&self) -> Result<i64, Error> {
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM library_book WHERE tablet_deleted_at IS NOT NULL"#)
            .fetch_one(self.pool())
            .await
            .map_err(|e| OcError::from(e).into())
    }

    /// A signature of everything the books list shows; it changes when the list would.
    pub async fn books_signature(&self) -> Result<String, Error> {
        let r = sqlx::query!(
            r#"SELECT (SELECT COUNT(*) FROM library_book) AS "a!: i64",
                      (SELECT COALESCE(MAX(updated_at), 0) FROM library_book) AS "b!: i64",
                      (SELECT COALESCE(SUM(uploaded + COALESCE(tablet_deleted_at, 0)), 0) FROM library_book) AS "c!: i64",
                      (SELECT COUNT(*) FROM tablet_book WHERE stored = 1) AS "d!: i64",
                      (SELECT COALESCE(MAX(updated_at), 0) FROM tablet_book) AS "e!: i64",
                      (SELECT COUNT(*) FROM tablet_book WHERE sha256 IS NOT NULL) AS "f!: i64",
                      (SELECT COUNT(*) + COALESCE(SUM(claimed), 0) FROM library_book_removal) AS "g!: i64",
                      (SELECT COUNT(*) FROM library_hidden) AS "h!: i64""#
        )
        .fetch_one(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(format!("{}.{}.{}.{}.{}.{}.{}.{}", r.a, r.b, r.c, r.d, r.e, r.f, r.g, r.h))
    }
}

/// `s` with `%`, `_` and `\` escaped for `LIKE … ESCAPE '\'`.
/// A name as the books search compares it: lower case beyond ASCII (Über and über match).
pub fn fold(name: &str) -> String {
    name.to_lowercase()
}

impl Store {
    /// Fills `name_fold` where a migration left it empty (rows from before it existed).
    pub(crate) async fn refold_names(&self) -> Result<(), Error> {
        let books = sqlx::query!(r#"SELECT book_id AS "id!", name FROM library_book WHERE name_fold = ''"#)
            .fetch_all(self.pool())
            .await
            .map_err(OcError::from)?;
        for r in books {
            let f = fold(&r.name);
            sqlx::query!("UPDATE library_book SET name_fold = ? WHERE book_id = ?", f, r.id)
                .execute(self.pool())
                .await
                .map_err(OcError::from)?;
        }
        let tablet = sqlx::query!(r#"SELECT doc_id AS "id!", name FROM tablet_book WHERE name_fold = ''"#)
            .fetch_all(self.pool())
            .await
            .map_err(OcError::from)?;
        for r in tablet {
            let f = fold(&r.name);
            sqlx::query!("UPDATE tablet_book SET name_fold = ? WHERE doc_id = ?", f, r.id)
                .execute(self.pool())
                .await
                .map_err(OcError::from)?;
        }
        let hidden = sqlx::query!(r#"SELECT sha256 AS "id!", name FROM library_hidden WHERE name_fold = ''"#)
            .fetch_all(self.pool())
            .await
            .map_err(OcError::from)?;
        for r in hidden {
            let f = fold(&r.name);
            sqlx::query!("UPDATE library_hidden SET name_fold = ? WHERE sha256 = ?", f, r.id)
                .execute(self.pool())
                .await
                .map_err(OcError::from)?;
        }
        Ok(())
    }
}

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
