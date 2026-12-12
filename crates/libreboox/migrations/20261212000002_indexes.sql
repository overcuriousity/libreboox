-- Lookups by device and by native bearer.
CREATE INDEX grants_device_id ON grants (device_id);
CREATE INDEX device_bearer_hash ON device (bearer_hash);
