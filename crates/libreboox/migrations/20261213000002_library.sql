-- The library mirror's journal (WebDAV directories to the tablet's cloud library). Times are
-- Unix milliseconds.
CREATE TABLE library_book (
  book_id     TEXT PRIMARY KEY,         -- 32 hex
  sha256      TEXT NOT NULL UNIQUE,
  fingerprint TEXT NOT NULL,
  size        INTEGER NOT NULL,
  ext         TEXT NOT NULL,            -- 'epub' | 'pdf'
  name        TEXT NOT NULL,
  account     TEXT NOT NULL,
  path        TEXT NOT NULL,            -- remote path of the first file with these bytes
  state       TEXT NOT NULL,            -- stored | record | commit | published | blocked
  error       TEXT,
  published_at INTEGER,                 -- ms, fixed at first publish attempt
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE INDEX library_book_fingerprint ON library_book (fingerprint);
CREATE TABLE library_file (             -- what each remote file was, last time we looked
  account  TEXT NOT NULL,
  path     TEXT NOT NULL,
  size     INTEGER NOT NULL,
  etag     TEXT,
  modified INTEGER,
  sha256   TEXT,                        -- NULL: skipped (see note)
  note     TEXT,                        -- 'too_large' | 'invalid' | 'fingerprint_taken' | NULL
  seen_at  INTEGER NOT NULL,
  PRIMARY KEY (account, path)
);
CREATE TABLE library_dir_status (dir_id TEXT PRIMARY KEY, checked_at INTEGER, error TEXT);
