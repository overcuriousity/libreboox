-- Write-back of handwriting into PDFs on WebDAV, and the state it needs. Times are Unix
-- milliseconds.
ALTER TABLE library_book ADD COLUMN ink_sig TEXT;          -- signature last written (NULL: never)
ALTER TABLE library_book ADD COLUMN ink_seen_sig TEXT;     -- signature last observed
ALTER TABLE library_book ADD COLUMN ink_seen_at INTEGER;   -- ms when ink_seen_sig was first observed
CREATE TABLE library_write (                               -- one row per copy written back
  account TEXT NOT NULL, path TEXT NOT NULL, book_id TEXT NOT NULL,
  state TEXT NOT NULL,          -- written | conflict | error
  error TEXT, written_sig TEXT, written_at INTEGER,
  PRIMARY KEY (account, path));
CREATE TABLE reader_note_map (book_id TEXT PRIMARY KEY, map_json TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE gateway_checkpoint (feed TEXT PRIMARY KEY, since TEXT NOT NULL);
