-- Each live reading record (modeType 7, status 0, no commitType) with a page-name map, by its
-- Sync Gateway document id. A book's map (reader_note_map) is its newest record's, recomputed
-- whenever one of its records changes, is deleted or stops being live.
CREATE TABLE reader_note_record (
  doc_id TEXT PRIMARY KEY,
  book_id TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  map_json TEXT NOT NULL
);
CREATE INDEX reader_note_record_book ON reader_note_record (book_id, updated_at);
CREATE TRIGGER reader_note_record_forget AFTER DELETE ON library_book
BEGIN
  DELETE FROM reader_note_record WHERE book_id = old.book_id;
END;
-- Read the reading records again from the start, so every record is known.
DELETE FROM gateway_checkpoint WHERE feed = 'READER_LIBRARY';
