-- Secrets entered in the web app (Nextcloud app passwords). Ids are "nextcloud:<account id>".
-- Values are never rendered back, logged, or sent to the tablet.
CREATE TABLE secret (
    id    TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;
