-- What the last write-back left out of a book, for the library status: strokes on side notes,
-- other marks (typed text, shapes, erasers), and strokes that matched no page of the PDF.
CREATE TABLE library_ink_note (
  book_id TEXT PRIMARY KEY,
  side_notes INTEGER NOT NULL, other INTEGER NOT NULL, unplaced INTEGER NOT NULL);
