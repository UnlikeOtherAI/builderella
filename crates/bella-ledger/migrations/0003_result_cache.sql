ALTER TABLE jobs ADD COLUMN result_cache_key TEXT;
CREATE INDEX jobs_reusable_result ON jobs(project_id, principal_id, result_cache_key, seq DESC)
WHERE result_cache_key IS NOT NULL AND phase = 'finished' AND cleanup = 'released' AND cancel_requested = 0;
