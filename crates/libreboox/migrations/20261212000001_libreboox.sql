-- libreboox application tables. All times are INTEGER unix seconds.

CREATE TABLE identity (
    id  INTEGER PRIMARY KEY CHECK (id = 1),
    uid TEXT NOT NULL
);

CREATE TABLE device (
    id              TEXT PRIMARY KEY,
    installation_id TEXT UNIQUE,
    model           TEXT,
    identity_hint   TEXT,
    account         TEXT UNIQUE,
    login_hash      TEXT,
    companion_hash  TEXT UNIQUE,
    bearer_hash     TEXT,
    bearer_expires  INTEGER,
    fingerprint     TEXT,
    channels        TEXT NOT NULL DEFAULT '[]',
    revoked         INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER
);

CREATE TABLE enrollment (
    code_hash  TEXT PRIMARY KEY,
    expires_at INTEGER,
    used_at    INTEGER
);

CREATE TABLE grants (
    id              TEXT PRIMARY KEY,
    device_id       TEXT REFERENCES device (id),
    kind            TEXT CHECK (kind IN ('oss', 'session')),
    secret          TEXT,
    security_token  TEXT,
    expires_at      INTEGER,
    backend_session TEXT,
    backend_expires INTEGER
);

CREATE TABLE blob (
    key          TEXT PRIMARY KEY,
    size         INTEGER,
    md5          TEXT,
    content_type TEXT,
    modified     INTEGER,
    file         TEXT
);

CREATE TABLE unknown_request (
    method     TEXT,
    template   TEXT,
    category   TEXT,
    count      INTEGER,
    first_seen INTEGER,
    last_seen  INTEGER,
    PRIMARY KEY (method, template)
);
