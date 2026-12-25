-- 0010: what threads are told is sent. Replaces the recorded-only messages.
DROP TABLE planned_messages;
CREATE TABLE notices (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    -- One notice per audience and problem.
    dedupe_key TEXT NOT NULL UNIQUE,
    at         INTEGER NOT NULL,
    rule       TEXT NOT NULL,
    audience   TEXT NOT NULL,
    -- The session whose thread it is for; NULL for the owner.
    session_id TEXT,
    -- The work a failure belongs to, to count how often it was reported.
    work_key   TEXT,
    project_id TEXT NOT NULL REFERENCES projects (id),
    job_id     TEXT NOT NULL REFERENCES jobs (id),
    text       TEXT NOT NULL,
    state      TEXT NOT NULL,
    detail     TEXT,
    sent_at    INTEGER
);
CREATE INDEX notices_waiting ON notices (session_id) WHERE state = 'waiting';
CREATE INDEX notices_sent ON notices (session_id, sent_at) WHERE state = 'sent';

-- When the session that submitted the job first read how it ended.
ALTER TABLE jobs ADD COLUMN result_seen_at INTEGER;
CREATE INDEX jobs_unread_results ON jobs (updated_at)
    WHERE phase = 'finished' AND session_id IS NOT NULL AND result_seen_at IS NULL;
