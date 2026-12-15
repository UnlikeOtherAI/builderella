-- Edges only point to already submitted jobs. Keep them for provenance.
CREATE TABLE build_inputs (
    consumer TEXT NOT NULL REFERENCES jobs(id),
    producer TEXT NOT NULL REFERENCES jobs(id),
    path TEXT NOT NULL,
    base_snapshot TEXT NOT NULL REFERENCES snapshots(id),
    resolved INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(consumer, path)
) WITHOUT ROWID;
CREATE INDEX waiting_inputs ON build_inputs(consumer, producer) WHERE resolved=0;
CREATE INDEX waiting_producers ON build_inputs(producer) WHERE resolved=0;
CREATE TABLE build_subscribers (
    job_id TEXT NOT NULL REFERENCES jobs(id),
    build_key TEXT NOT NULL,
    detached INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(job_id, build_key)
) WITHOUT ROWID;
CREATE INDEX sharing_candidates ON jobs(project_id, principal_id, result_cache_key)
WHERE result_cache_key IS NOT NULL AND phase != 'finished';
CREATE INDEX profile_samples ON jobs(project_id, recipe, finished_seq DESC)
WHERE phase='finished';
