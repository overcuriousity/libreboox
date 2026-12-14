-- A book can have several sources (owner, 2026-12-14): files in listed WebDAV folders
-- (`library_file` rows with its hash) and `uploaded`, set by an upload of its bytes and by
-- "Remove folder, keep books" for the books no listed folder holds any more. `source` stays where
-- the book came from first. Times are Unix milliseconds.
ALTER TABLE library_book ADD COLUMN uploaded INTEGER NOT NULL DEFAULT 0;
UPDATE library_book SET uploaded = 1 WHERE source = 'upload';
-- The tablet took the book out of its cloud library (its record's `status` is no longer 0, or the
-- record was deleted): shown, never published again on libreboox's own.
ALTER TABLE library_book ADD COLUMN tablet_deleted_at INTEGER;
-- Every book id whose Library record libreboox wrote. A record with one of these ids is
-- libreboox's even when the tablet dropped the `librebooxBook` marker.
CREATE TABLE library_own_book (book_id TEXT PRIMARY KEY, at INTEGER NOT NULL);
INSERT OR IGNORE INTO library_own_book (book_id, at)
  SELECT book_id, updated_at FROM library_book WHERE state IN ('record', 'commit', 'published');
-- `orphan`: not the owner's Remove but a check after a file changed or went away upstream: the
-- book goes when no source holds it any more. `claimed`: the minute tick started it; Undo is
-- possible until then.
ALTER TABLE library_book_removal ADD COLUMN orphan INTEGER NOT NULL DEFAULT 0;
ALTER TABLE library_book_removal ADD COLUMN claimed INTEGER NOT NULL DEFAULT 0;
-- A tablet's own upload: its content hash (computed from the stored object) and the record's
-- `hashTag`, so the same bytes are not added twice.
ALTER TABLE tablet_book ADD COLUMN sha256 TEXT;
ALTER TABLE tablet_book ADD COLUMN hash_tag TEXT;
CREATE INDEX tablet_book_sha256 ON tablet_book (sha256);
CREATE INDEX library_file_sha256 ON library_file (sha256);
-- An object libreboox is storing for a new book, until the book's row exists. A row left behind
-- (a crash in between) names an object no book owns: the sweep deletes that key only.
CREATE TABLE library_pending_blob (key TEXT PRIMARY KEY, book_id TEXT NOT NULL, created_at INTEGER NOT NULL);
