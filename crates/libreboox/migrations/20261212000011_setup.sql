-- USB setup (spec 2026-12-12-usb-setup-design §6.2). A setup session is one press of "Set up tablet":
-- its code is stored only as SHA-256, valid 30 minutes, bound to the owner who made it.
CREATE TABLE setup_session (
    code_hash    TEXT PRIMARY KEY,
    owner_id     INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    -- Enrollment codes handed out under this session (capped).
    enroll_codes INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX setup_session_owner ON setup_session (owner_id, created_at);

-- What setup changed on one tablet, keyed by the companion's random installation id (never a
-- hardware identifier). `record` is the JSON the tablet keeps a copy of.
CREATE TABLE setup_record (
    installation_id TEXT PRIMARY KEY,
    record          TEXT NOT NULL,
    updated_at      INTEGER NOT NULL
) STRICT;
