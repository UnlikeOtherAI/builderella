-- 0009: models' explanations of failed jobs, kept to be compared with what
-- fixed them. `names` holds the file names the note and its lines mention.
CREATE TABLE failure_notes (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id           TEXT NOT NULL REFERENCES job_failures (job_id),
    model            TEXT NOT NULL,
    principal_id     TEXT NOT NULL REFERENCES principals (id),
    at               INTEGER NOT NULL,
    class            TEXT NOT NULL,
    cause            TEXT NOT NULL,
    lines            TEXT NOT NULL,
    others           INTEGER NOT NULL,
    elapsed_ms       INTEGER,
    names            TEXT NOT NULL,
    -- Later passes up to this event have been compared with the note.
    compared_through INTEGER NOT NULL DEFAULT 0,
    fix              TEXT,
    UNIQUE (job_id, model)
);
