-- A book deleted on the tablet is deleted on libreboox too (owner, 2026-12-14): the tablet's
-- deletion is a removal request without an Undo window. `tablet`: the tablet asked for it, so the
-- owner's Undo cannot cancel it. Books marked deleted on the tablet before get one now, and the
-- mark goes.
ALTER TABLE library_book_removal ADD COLUMN tablet INTEGER NOT NULL DEFAULT 0;
INSERT INTO library_book_removal (book_id, requested_at, hide, undo_until, tablet)
  SELECT book_id, tablet_deleted_at, 0, 0, 1 FROM library_book WHERE tablet_deleted_at IS NOT NULL
  ON CONFLICT(book_id) DO UPDATE SET tablet = 1, undo_until = 0, orphan = 0;
ALTER TABLE library_book DROP COLUMN tablet_deleted_at;
