-- The tablet's trash (owner, 2026-12-15): Löschen on the tablet sets a Library record's `status` to
-- 1 and moves the book to the Library's trash, from which it can be restored; only Delete
-- permanently deletes the record. libreboox keeps such a book and shows it as "In the tablet's
-- trash" until the record is deleted. Unix ms of when the record was seen in the trash.
ALTER TABLE library_book ADD COLUMN tablet_trash_at INTEGER;
ALTER TABLE tablet_book ADD COLUMN trash_at INTEGER;
