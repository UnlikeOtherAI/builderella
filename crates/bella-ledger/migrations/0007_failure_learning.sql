-- 0007: what the controller learns from evictions and failed jobs.

-- Share of a machine's memory that attempts may reserve side by side.
ALTER TABLE machine_adaptation ADD COLUMN memory_scale_bps INTEGER NOT NULL DEFAULT 10000;
ALTER TABLE machine_adaptation ADD COLUMN evictions INTEGER NOT NULL DEFAULT 0;
ALTER TABLE machine_adaptation ADD COLUMN last_eviction_at INTEGER;

-- One row per failed job whose output has been searched. `work_key` names
-- the recipe, or the exact command of an ad-hoc job. Nothing here quotes
-- the output: `errors` holds counts and positions, `help` fixed text.
CREATE TABLE job_failures (
    job_id       TEXT PRIMARY KEY REFERENCES jobs (id),
    project_id   TEXT NOT NULL REFERENCES projects (id),
    work_key     TEXT NOT NULL,
    snapshot_id  TEXT NOT NULL,
    machine_id   TEXT NOT NULL REFERENCES machines (id),
    finished_seq INTEGER NOT NULL,
    finished_at  INTEGER NOT NULL,
    step         TEXT,
    errors       TEXT,
    help         TEXT
) WITHOUT ROWID;
CREATE INDEX job_failures_by_work ON job_failures (project_id, work_key, finished_seq);

-- Hashes of the distinct errors in that output, never the text.
CREATE TABLE job_error_signatures (
    job_id    TEXT NOT NULL REFERENCES job_failures (job_id),
    signature TEXT NOT NULL,
    PRIMARY KEY (job_id, signature)
) WITHOUT ROWID;
