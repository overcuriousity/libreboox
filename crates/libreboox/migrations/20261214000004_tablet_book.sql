-- Books a tablet put into the cloud library itself ("upload to cloud"), read from the
-- READER_LIBRARY changes feed (checkpoint feed TABLET_BOOKS): records without libreboox's marker
-- whose file is in libreboox's store. `doc_id` is the record's Sync Gateway id. Times are Unix ms.
CREATE TABLE tablet_book (
  doc_id     TEXT PRIMARY KEY,
  book_id    TEXT NOT NULL,
  name       TEXT NOT NULL,
  size       INTEGER NOT NULL,
  ext        TEXT NOT NULL,
  oss_key    TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
