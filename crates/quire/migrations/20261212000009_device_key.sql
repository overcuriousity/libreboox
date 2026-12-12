-- The installation's secret key for device identity hashes (HMAC-SHA256), filled at start. The
-- plain SHA-256 values stored before can be reversed by brute force (a MAC has 48 bits), so they
-- are dropped: a device's fingerprint binds again at its next sign-in, and its identity hint is
-- taken from its next enrollment.
ALTER TABLE identity ADD COLUMN device_key TEXT;
UPDATE device SET fingerprint = NULL, identity_hint = NULL;
