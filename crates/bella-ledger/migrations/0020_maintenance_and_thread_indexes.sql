-- 0020: eliminate full table/index scans in hourly maintenance and `watch_threads`,
-- and fix the broken `jobs_component_invalidation` partial index predicate.

-- Hourly event pruning (`WHERE at < ?1`) previously scanned the entire `events`
-- table on every pass.
CREATE INDEX IF NOT EXISTS events_by_at
    ON events (at);

-- Track attempts whose logs have already been pruned (or never existed) so
-- hourly finished-log pruning seeks only newly-expired attempts instead of
-- scanning every historical row in `attempts`.
ALTER TABLE attempts ADD COLUMN logs_pruned INTEGER NOT NULL DEFAULT 0;

UPDATE attempts
SET logs_pruned = 1
WHERE held = 0
  AND NOT EXISTS (SELECT 1 FROM log_streams ls WHERE ls.attempt_id = attempts.id);

CREATE INDEX IF NOT EXISTS attempts_unpruned_logs
    ON attempts (held, logs_pruned, released_at, id, job_id)
    WHERE held = 0 AND logs_pruned = 0;

-- Narrow the unread-threaded partial index to non-succeeded, non-cancelled
-- finished jobs so `watch_threads` skips unread successful runs entirely.
DROP INDEX IF EXISTS jobs_unread_threaded;
CREATE INDEX IF NOT EXISTS jobs_unread_failed_threaded
    ON jobs (phase, has_thread, updated_at)
    WHERE phase = 'finished'
      AND has_thread = 1
      AND result_seen_at IS NULL
      AND outcome_type IS NOT NULL
      AND outcome_type != 'succeeded'
      AND outcome_type != 'cancelled';

-- Migration 0005 used `outcome != '"succeeded"'`, which never matched the JSON
-- encoding `{"type":"succeeded"}` and indexed every finished job while being
-- unusable by the cache-invalidation query. Key on `outcome_type` instead.
DROP INDEX IF EXISTS jobs_component_invalidation;
CREATE INDEX IF NOT EXISTS jobs_component_invalidation
    ON jobs (project_id, principal_id, snapshot_id, recipe, finished_seq DESC)
    WHERE phase = 'finished'
      AND outcome_type IS NOT NULL
      AND outcome_type != 'succeeded';
