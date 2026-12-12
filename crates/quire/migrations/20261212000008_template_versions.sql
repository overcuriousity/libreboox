-- The Template Hub's `version` per template name: it goes up by one whenever the name's MD5 changes.
CREATE TABLE template_version (
    name    TEXT PRIMARY KEY,
    md5     TEXT NOT NULL,
    version INTEGER NOT NULL
) STRICT;
