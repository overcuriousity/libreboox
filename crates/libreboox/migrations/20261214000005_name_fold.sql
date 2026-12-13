-- Book search folds case beyond ASCII (SQLite's LIKE folds ASCII only): each searchable name keeps
-- a lower-case copy made in Rust. Existing rows get theirs when libreboox starts (an empty
-- name_fold is filled then).
ALTER TABLE library_book ADD COLUMN name_fold TEXT NOT NULL DEFAULT '';
ALTER TABLE tablet_book ADD COLUMN name_fold TEXT NOT NULL DEFAULT '';
ALTER TABLE library_hidden ADD COLUMN name_fold TEXT NOT NULL DEFAULT '';
-- A tablet record whose file has not reached libreboox yet: kept, not listed, checked every tick.
ALTER TABLE tablet_book ADD COLUMN stored INTEGER NOT NULL DEFAULT 1;
