-- 0015: finished-attempt log chunk compaction state and compacted file generation.
-- `artifacts_by_job (job_id)` already exists since 0001_init.sql.

ALTER TABLE attempts ADD COLUMN logs_compacted INTEGER NOT NULL DEFAULT 0;
ALTER TABLE log_chunks ADD COLUMN file_gen INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS attempts_uncompacted_logs
    ON attempts (id, job_id)
    WHERE held = 0 AND logs_compacted = 0;
