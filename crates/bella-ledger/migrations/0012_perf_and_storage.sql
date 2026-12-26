-- 0012: smaller database footprint, deduplicated specs/inventories, separated
-- volatile machine runtime state, compressed log chunks, and hot-path indexes.

-- Content-addressed, zstd-compressed job specifications.
CREATE TABLE IF NOT EXISTS job_specs (
    digest TEXT PRIMARY KEY,
    spec   BLOB NOT NULL
) WITHOUT ROWID;

-- Denormalized hot-path fields on jobs so list/queue/report/failure queries
-- never parse `spec` or `outcome` JSON in SQL.
ALTER TABLE jobs ADD COLUMN spec_digest TEXT;
ALTER TABLE jobs ADD COLUMN has_caches INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN pinned_machine TEXT;
ALTER TABLE jobs ADD COLUMN work_key TEXT;
ALTER TABLE jobs ADD COLUMN placement_compat_digest TEXT;
ALTER TABLE jobs ADD COLUMN timeout_secs INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN outcome_type TEXT;
ALTER TABLE jobs ADD COLUMN needs_failure_index INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN has_thread INTEGER NOT NULL DEFAULT 0;

UPDATE jobs SET
    has_caches = CASE WHEN json_type(spec, '$.caches') = 'array'
                       AND COALESCE(json_array_length(spec, '$.caches'), 0) > 0
                      THEN 1 ELSE 0 END,
    pinned_machine = CASE WHEN json_extract(spec, '$.placement.type') = 'machine'
                          THEN json_extract(spec, '$.placement.machine') ELSE NULL END,
    timeout_secs = COALESCE(CAST(json_extract(spec, '$.timeout_secs') AS INTEGER), 0),
    outcome_type = CASE WHEN outcome IS NOT NULL THEN json_extract(outcome, '$.type') ELSE NULL END,
    has_thread = CASE WHEN session IS NOT NULL
                       AND json_extract(session, '$.thread_ref') IS NOT NULL
                      THEN 1 ELSE 0 END,
    needs_failure_index = CASE
        WHEN phase = 'finished' AND generation > 0
         AND json_extract(outcome, '$.type') IN ('failed', 'timed_out', 'resource_exhausted')
         AND NOT EXISTS (SELECT 1 FROM job_failures f WHERE f.job_id = jobs.id)
        THEN 1 ELSE 0 END;

-- Slim volatile 5-second heartbeat state out of `machines` so heartbeats never
-- rewrite 5-25 KB `inventory` + `policy` blobs into the WAL.
CREATE TABLE IF NOT EXISTS machine_runtime (
    machine_id       TEXT PRIMARY KEY REFERENCES machines (id),
    heartbeat_seq    INTEGER NOT NULL DEFAULT 0,
    last_seen_at     INTEGER,
    telemetry        TEXT,
    effective_budget TEXT,
    admitting        INTEGER NOT NULL DEFAULT 0,
    worker_flags     TEXT NOT NULL DEFAULT '[]',
    local_control    TEXT NOT NULL
) WITHOUT ROWID;

INSERT OR IGNORE INTO machine_runtime
    (machine_id, heartbeat_seq, last_seen_at, telemetry, effective_budget,
     admitting, worker_flags, local_control)
SELECT id, heartbeat_seq, last_seen_at, telemetry, effective_budget,
       admitting, worker_flags, local_control
FROM machines;

-- Promote static machine fields queried on every offer and heartbeat.
ALTER TABLE machines ADD COLUMN inventory_digest TEXT;
ALTER TABLE machines ADD COLUMN physical_host TEXT;
ALTER TABLE machines ADD COLUMN policy_revision INTEGER NOT NULL DEFAULT 1;
UPDATE machines SET
    physical_host = json_extract(policy, '$.physical_host'),
    policy_revision = COALESCE(CAST(json_extract(policy, '$.revision') AS INTEGER), 1);

-- Replace 5-25 KB `attempts.cache_inventory` JSON copies with a 64-byte digest,
-- and store `cpu_time_ms` and `quarantine_reason` directly.
ALTER TABLE attempts ADD COLUMN cache_inventory_digest TEXT;
ALTER TABLE attempts ADD COLUMN cpu_time_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE attempts ADD COLUMN quarantine_reason TEXT;
UPDATE attempts SET
    cpu_time_ms = COALESCE(CAST(json_extract(usage, '$.cpu_time_ms') AS INTEGER), 0)
WHERE usage IS NOT NULL;

-- Support zstd-compressed log chunks (backward-compatible: 0 = raw).
ALTER TABLE log_chunks ADD COLUMN stored_len INTEGER;
ALTER TABLE log_chunks ADD COLUMN compressed INTEGER NOT NULL DEFAULT 0;

-- Surgical hot-path indexes.
CREATE INDEX IF NOT EXISTS jobs_unindexed_failures
    ON jobs (seq DESC) WHERE needs_failure_index = 1;

CREATE INDEX IF NOT EXISTS jobs_by_recipe
    ON jobs (recipe, seq DESC);

CREATE INDEX IF NOT EXISTS jobs_active_threaded
    ON jobs (seq) WHERE phase != 'finished' AND has_thread = 1;

CREATE INDEX IF NOT EXISTS job_failures_by_time
    ON job_failures (finished_at DESC, finished_seq DESC);

CREATE INDEX IF NOT EXISTS job_failures_by_work_time
    ON job_failures (project_id, work_key, finished_at, finished_seq);

CREATE INDEX IF NOT EXISTS failure_notes_by_job
    ON failure_notes (job_id);

CREATE INDEX IF NOT EXISTS log_chunks_by_job_len
    ON log_chunks (job_id, id, len);

CREATE INDEX IF NOT EXISTS machines_by_physical_host
    ON machines (physical_host) WHERE physical_host IS NOT NULL;
