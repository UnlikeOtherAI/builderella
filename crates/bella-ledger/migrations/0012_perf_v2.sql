-- 0012: materialized job columns, inventory hashes, and performance indexes.

ALTER TABLE machines ADD COLUMN inventory_hash TEXT;
ALTER TABLE attempts ADD COLUMN cache_inventory_hash TEXT;

ALTER TABLE jobs ADD COLUMN outcome_kind TEXT;
ALTER TABLE jobs ADD COLUMN has_caches INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN pinned_machine TEXT;

UPDATE jobs
   SET outcome_kind = json_extract(outcome, '$.type')
 WHERE outcome IS NOT NULL;

UPDATE jobs
   SET has_caches = CASE
           WHEN json_type(spec, '$.caches') = 'array'
            AND COALESCE(json_array_length(spec, '$.caches'), 0) > 0
           THEN 1 ELSE 0
       END,
       pinned_machine = CASE
           WHEN json_extract(spec, '$.placement.type') = 'machine'
           THEN json_extract(spec, '$.placement.machine')
           ELSE NULL
       END;

CREATE INDEX IF NOT EXISTS jobs_finished_seq
    ON jobs (seq DESC) WHERE phase = 'finished';

CREATE INDEX IF NOT EXISTS jobs_unindexed_failures
    ON jobs (updated_at DESC, seq DESC)
    WHERE phase = 'finished' AND generation > 0
      AND outcome_kind IN ('failed', 'timed_out', 'resource_exhausted');

CREATE INDEX IF NOT EXISTS job_failures_by_finished_at
    ON job_failures (finished_at DESC);

CREATE INDEX IF NOT EXISTS idempotency_keys_by_age
    ON idempotency_keys (created_at);

CREATE INDEX IF NOT EXISTS pairing_codes_by_expiry
    ON pairing_codes (expires_at);
