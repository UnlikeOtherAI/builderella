-- Durable reservations holding part or all of a machine for workloads
-- running outside Builderella.

CREATE TABLE external_reservations (
    id             TEXT PRIMARY KEY,
    machine_id     TEXT NOT NULL REFERENCES machines(id),
    owner_id       TEXT NOT NULL REFERENCES principals(id),
    share          TEXT NOT NULL,
    exclusive      INTEGER NOT NULL,
    resources      TEXT NOT NULL,
    reason         TEXT NOT NULL DEFAULT '',
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER,
    released_at    INTEGER,
    released_by    TEXT REFERENCES principals(id),
    release_reason TEXT
);

CREATE INDEX idx_external_reservations_active
    ON external_reservations(machine_id, expires_at)
    WHERE released_at IS NULL;

CREATE INDEX idx_external_reservations_expiring
    ON external_reservations(expires_at)
    WHERE released_at IS NULL AND expires_at IS NOT NULL;
