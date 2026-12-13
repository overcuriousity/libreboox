-- Folders removed together with their books, until every book in them is removed (see
-- library::removal). `subfolders`: 0 or 1, as the folder had it. Times are Unix milliseconds.
CREATE TABLE library_removal (id TEXT PRIMARY KEY, account TEXT NOT NULL, path TEXT NOT NULL,
  subfolders INTEGER NOT NULL, requested_at INTEGER NOT NULL);
