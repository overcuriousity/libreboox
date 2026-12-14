-- Prompt names and chat types the tablet sent, for the AI page ("Seen from the tablet"): one row per
-- kind and value, with the last time it came. Kept small by the code (newest 20 per kind).
CREATE TABLE ai_seen (
    kind    TEXT    NOT NULL,
    value   TEXT    NOT NULL,
    last_at INTEGER NOT NULL,
    PRIMARY KEY (kind, value)
) STRICT;
