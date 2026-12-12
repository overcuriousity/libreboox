-- The SHA-256 of each stored object, computed while it streams to disk.
ALTER TABLE blob ADD COLUMN sha256 TEXT;
