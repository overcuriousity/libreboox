-- When the device last made a request with its native bearer (at most every 30 s), so USB setup's
-- `signed-in` sees the tablet back after its restart: the companion signs in during provision,
-- before `finish`, and the bearer lives 180 days, so a fresh sign-in after the restart is rare.
ALTER TABLE device ADD COLUMN last_seen_at INTEGER;
