-- The APKs the USB setup installs (Integrations → Tablet apps), one per kind. The file itself is
-- `<data_dir>/apks/<sha256>.apk`; `file` is that name.
CREATE TABLE tablet_app (
    kind         TEXT PRIMARY KEY CHECK (kind IN ('companion', 'rethinkdns')),
    file         TEXT NOT NULL,
    package      TEXT NOT NULL,
    version_code INTEGER NOT NULL,
    version_name TEXT NOT NULL,
    cert_sha256  TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    uploaded_at  INTEGER NOT NULL
) STRICT;
