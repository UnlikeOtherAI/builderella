ALTER TABLE jobs ADD COLUMN result_cache_key TEXT;
ALTER TABLE jobs ADD COLUMN finished_seq INTEGER;
ALTER TABLE attempts ADD COLUMN cache_inventory TEXT;
CREATE INDEX jobs_reusable_result ON jobs(project_id, principal_id, result_cache_key, finished_seq DESC)
WHERE result_cache_key IS NOT NULL AND phase = 'finished';

CREATE INDEX jobs_component_terminal ON jobs(project_id, principal_id, snapshot_id, finished_seq DESC)
WHERE phase = 'finished';

CREATE TABLE component_builds (
    principal_id TEXT NOT NULL REFERENCES principals(id),
    project_id TEXT NOT NULL REFERENCES projects(id),
    build_key TEXT NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (principal_id, project_id, build_key)
) WITHOUT ROWID;
