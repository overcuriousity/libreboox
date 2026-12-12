-- Owner-editable settings (Integrations in the web app): one JSON value per top-level key.
CREATE TABLE setting (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
