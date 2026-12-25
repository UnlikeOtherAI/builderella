-- 0011: what earlier runs say about a machine is looked up after every failed
-- job. Without these it reads every finished job of the fleet.
CREATE INDEX IF NOT EXISTS job_failures_by_machine
    ON job_failures (machine_id, finished_at);

CREATE INDEX IF NOT EXISTS jobs_finished_by_source
    ON jobs (snapshot_id, project_id, recipe) WHERE phase = 'finished';

-- Heartbeats were timed when the controller got round to them, so its own
-- stalls lowered the CPU cap of every machine. Those caps are learned anew.
UPDATE machine_adaptation SET cpu_scale_bps = 10000, clean_runs = 0
    WHERE last_distress_reason LIKE 'heartbeat lagged%';
