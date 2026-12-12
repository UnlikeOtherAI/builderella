-- 0004: indexes for reporting, queue views, scheduling sweeps, logs and cache invalidation.

CREATE INDEX IF NOT EXISTS jobs_active_seq
    ON jobs (seq DESC) WHERE phase != 'finished';

CREATE INDEX IF NOT EXISTS jobs_project_active_seq
    ON jobs (project_id, seq DESC) WHERE phase != 'finished';

CREATE INDEX IF NOT EXISTS jobs_queued_warnings
    ON jobs (seq) WHERE phase = 'queued' AND dependency_warnings != '[]';

CREATE INDEX IF NOT EXISTS attempt_steps_by_pos
    ON attempt_steps (attempt_id, position);

CREATE INDEX IF NOT EXISTS attempts_expiring_offers
    ON attempts (offer_expires_at, offered_at, id)
    WHERE held = 1 AND start_committed_at IS NULL AND phase = 'offered';

CREATE INDEX IF NOT EXISTS attempts_authority_due
    ON attempts (authority_valid_until, id)
    WHERE held = 1 AND start_committed_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS jobs_component_invalidation
    ON jobs (project_id, principal_id, snapshot_id, recipe, finished_seq DESC)
    WHERE phase = 'finished' AND outcome != '"succeeded"';

CREATE INDEX IF NOT EXISTS artifacts_by_digest
    ON artifacts (digest);

CREATE INDEX IF NOT EXISTS log_chunks_by_job_step
    ON log_chunks (job_id, step, id, len);
