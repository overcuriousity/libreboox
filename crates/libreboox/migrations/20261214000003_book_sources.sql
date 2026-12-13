-- Books without WebDAV (owner, 2026-12-13). `source`: webdav (mirrored) or upload (the web app).
-- `library_hidden`: content hashes the mirror never publishes again (Hide), until shown again.
-- `library_book_removal`: Remove or Hide of one book, run by the minute tick once `undo_until`
-- passed. Times are Unix milliseconds.
ALTER TABLE library_book ADD COLUMN source TEXT NOT NULL DEFAULT 'webdav';
CREATE TABLE library_hidden (sha256 TEXT PRIMARY KEY, name TEXT NOT NULL, hidden_at INTEGER NOT NULL);
CREATE TABLE library_book_removal (
  book_id      TEXT PRIMARY KEY,
  requested_at INTEGER NOT NULL,
  hide         INTEGER NOT NULL,
  undo_until   INTEGER NOT NULL
);
