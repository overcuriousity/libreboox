-- Why a job failed, as a kind (the tablet's error code follows from it, never from the message),
-- and when it started and finished (the AI page's job list).
ALTER TABLE ai_job ADD COLUMN error_kind TEXT CHECK (error_kind IN ('not_set_up', 'upstream', 'other'));
ALTER TABLE ai_job ADD COLUMN started_at INTEGER;
ALTER TABLE ai_job ADD COLUMN finished_at INTEGER;

-- Jobs that failed before this column: their kind from the sentences libreboox stored then.
UPDATE ai_job SET error_kind = CASE error
    WHEN 'AI is not set up in libreboox.' THEN 'not_set_up'
    WHEN 'The AI endpoint did not answer.' THEN 'upstream'
    WHEN 'The AI endpoint refused the request.' THEN 'upstream'
    ELSE 'other' END
WHERE status = 'failed';
UPDATE ai_job SET finished_at = updated_at WHERE status IN ('done', 'failed');
