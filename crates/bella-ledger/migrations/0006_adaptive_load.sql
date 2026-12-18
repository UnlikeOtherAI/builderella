-- 0006: persisted per-machine adaptive load state (learned from unresponsiveness,
-- overload distress, and subsequent clean attempt completions).

CREATE TABLE IF NOT EXISTS machine_adaptation (
    machine_id           TEXT PRIMARY KEY REFERENCES machines(id),
    cpu_scale_bps        INTEGER NOT NULL DEFAULT 10000,
    clean_runs           INTEGER NOT NULL DEFAULT 0,
    distress_events      INTEGER NOT NULL DEFAULT 0,
    last_distress_at     INTEGER,
    last_distress_reason TEXT,
    updated_at           INTEGER NOT NULL
) WITHOUT ROWID;
