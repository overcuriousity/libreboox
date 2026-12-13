-- Write-back: a copy whose upload failed waits before the next try instead of being uploaded every
-- minute. `attempts`: failed uploads in a row of the signature in `written_sig`; `retry_at`: Unix
-- ms before which that signature is not uploaded again (new ink is uploaded at once).
ALTER TABLE library_write ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE library_write ADD COLUMN retry_at INTEGER;
