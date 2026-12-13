-- Write-back: what libreboox uploaded to a copy, so the mirror can tell its own writes from
-- someone else's by the bytes. `pending_sha256`: SHA-256 of a PUT under way (or whose result was not
-- stored), set before the PUT and cleared once settled. `written_sha256`: SHA-256 of the last write
-- known to have landed. `library_write.state` also takes `writing` while a PUT is under way.
ALTER TABLE library_write ADD COLUMN pending_sha256 TEXT;
ALTER TABLE library_write ADD COLUMN written_sha256 TEXT;
