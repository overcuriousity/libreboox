-- The last measurement each device's companion sent (`POST /api/v1/companion/probe`): the facts as
-- JSON (cluster entry values, Android settings, per host DNS and TCP results), judged when shown.
CREATE TABLE tablet_probe (
    device_id TEXT    NOT NULL PRIMARY KEY,
    at        INTEGER NOT NULL,
    report    TEXT    NOT NULL
) STRICT;
