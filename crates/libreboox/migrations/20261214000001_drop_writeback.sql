-- Write-back is removed (owner, 2026-12-13): WebDAV is read only. Its tables and columns go;
-- gateway_checkpoint stays for other change feeds.
DROP TABLE IF EXISTS library_write;
DROP TABLE IF EXISTS library_ink_note;
DROP TABLE IF EXISTS reader_note_map;
DROP TRIGGER IF EXISTS reader_note_record_forget;
DROP INDEX IF EXISTS reader_note_record_book;
DROP TABLE IF EXISTS reader_note_record;
DELETE FROM gateway_checkpoint WHERE feed = 'READER_LIBRARY';
ALTER TABLE library_book DROP COLUMN ink_sig;
ALTER TABLE library_book DROP COLUMN ink_seen_sig;
ALTER TABLE library_book DROP COLUMN ink_seen_at;
