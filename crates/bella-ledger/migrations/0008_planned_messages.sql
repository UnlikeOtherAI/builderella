-- 0008: messages the controller would send to a thread or to the owner.
-- They are recorded and shown to administrators; nothing sends them.
CREATE TABLE planned_messages (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    -- One message per audience, work and error.
    dedupe_key TEXT NOT NULL UNIQUE,
    at         INTEGER NOT NULL,
    rule       TEXT NOT NULL,
    audience   TEXT NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects (id),
    job_id     TEXT NOT NULL REFERENCES jobs (id),
    text       TEXT NOT NULL
);
