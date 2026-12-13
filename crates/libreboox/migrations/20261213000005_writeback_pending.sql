-- Write-back: the SHA-256 of the bytes being uploaded to a copy, set before its PUT and cleared once
-- the new state is stored. A later listing whose bytes have this hash is libreboox's own write
-- (adopted, not a conflict). `library_write.state` also takes `writing` while a PUT is under way.
ALTER TABLE library_write ADD COLUMN pending_sha256 TEXT;
