-- The notebooks and folders Sync Gateway holds (channel `<uid>-NOTE`), read from its changes feed
-- by `notes::sync` (checkpoint `NOTES`): one row per live document, kind 1 notebook, 0 folder.
-- Deleted documents and those in the notes app's trash are dropped.
CREATE TABLE gateway_note (
    doc_id TEXT    NOT NULL PRIMARY KEY,
    kind   INTEGER NOT NULL CHECK (kind IN (0, 1))
) STRICT;

-- The last count each device's companion sent (`POST /api/v1/companion/notes`). `at`: received
-- (Unix seconds); `measured_at`: the tablet's clock (Unix milliseconds); NULL counts: the notes
-- app could not be read. `ahead_since`: since when the tablet has counted more notebooks than
-- libreboox holds (Unix seconds), NULL while it has not.
CREATE TABLE tablet_notes (
    device_id   TEXT    NOT NULL PRIMARY KEY,
    at          INTEGER NOT NULL,
    measured_at INTEGER NOT NULL,
    notebooks   INTEGER,
    folders     INTEGER,
    ahead_since INTEGER
) STRICT;
