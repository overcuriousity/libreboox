-- USB Undo is gone (spec 2026-12-14-minimal-companion-design §7a): no setup record any more. Per
-- tablet libreboox keeps only the companion version setup installed, when setup last reported and
-- when its `finish` step last reported ok (the start of "signed in since").
CREATE TABLE setup_info (
    installation_id TEXT PRIMARY KEY,
    companion       TEXT,
    updated_at      INTEGER NOT NULL,
    finished_at     INTEGER
) STRICT;

INSERT INTO setup_info (installation_id, companion, updated_at, finished_at)
SELECT installation_id,
       json_extract(record, '$.companion'),
       updated_at,
       (SELECT json_extract(s.value, '$.at') FROM json_each(record, '$.steps') AS s
         WHERE json_extract(s.value, '$.id') = 'finish' AND json_extract(s.value, '$.ok') = 1)
  FROM setup_record
 WHERE json_valid(record);

DROP TABLE setup_record;
