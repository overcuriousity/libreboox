-- Who revoked the device: 'owner' (web UI, undoable for 10 s) or 'companion' (never undone).
ALTER TABLE device ADD COLUMN revoked_by TEXT;
