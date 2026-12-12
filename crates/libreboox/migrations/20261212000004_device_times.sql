-- When the device last signed in, and when it was revoked (Undo is offered for 10 s).
ALTER TABLE device ADD COLUMN last_signin_at INTEGER;
ALTER TABLE device ADD COLUMN revoked_at INTEGER;
