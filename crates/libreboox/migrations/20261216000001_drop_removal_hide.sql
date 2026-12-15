-- A book's Delete no longer has a Hide variant (2026.12.15): the column is never read.
ALTER TABLE library_book_removal DROP COLUMN hide;
