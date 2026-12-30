-- Keep policy available to the lightweight job and report projections.
-- NULL identifies old specifications until the transactional Rust backfill.
ALTER TABLE jobs ADD COLUMN delegates_to_daemon INTEGER;
ALTER TABLE jobs ADD COLUMN is_environment INTEGER NOT NULL DEFAULT 0;
CREATE INDEX jobs_missing_observation_policy ON jobs(spec_digest)
    WHERE delegates_to_daemon IS NULL;

-- Match the work before applying the history bound. Distinct commands should
-- not evict one another from the sample window.
CREATE INDEX jobs_finished_work ON jobs(project_id, work_key, finished_seq DESC)
    WHERE phase='finished';
