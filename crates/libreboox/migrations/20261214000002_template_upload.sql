-- Templates are uploads (owner, 2026-12-13): files under <data_dir>/templates/ by generated name.
-- `name` is the uploaded file name, extension included. Times are Unix seconds. `deleted_at`: in
-- Trash since then (oc_kit::trash). `replaced_*`: the file a re-upload replaced, kept for its Undo
-- window (oc_kit::trash::UNDO_MS), with the version it had.
CREATE TABLE template_file (
    id               INTEGER PRIMARY KEY,
    name             TEXT NOT NULL UNIQUE,
    file             TEXT NOT NULL,
    size             INTEGER NOT NULL,
    md5              TEXT NOT NULL,
    uploaded_at      INTEGER NOT NULL,
    width            INTEGER,
    height           INTEGER,
    deleted_at       INTEGER,
    replaced_token   TEXT,
    replaced_file    TEXT,
    replaced_size    INTEGER,
    replaced_md5     TEXT,
    replaced_at      INTEGER,
    replaced_upload  INTEGER,
    replaced_width   INTEGER,
    replaced_height  INTEGER,
    replaced_version INTEGER
) STRICT;
-- The template source setting is retired; libreboox deletes it on start as well.
DELETE FROM setting WHERE key = 'templates';
