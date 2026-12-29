-- 0016: expose offer rejection details on attempts, index artifact creation
-- time for retention pruning, and clear superseded runtime mirrors on `machines`.

ALTER TABLE attempts ADD COLUMN rejection_detail TEXT;

CREATE INDEX IF NOT EXISTS artifacts_by_created_at
    ON artifacts (created_at);

UPDATE machines
SET telemetry = NULL,
    effective_budget = NULL,
    last_seen_at = NULL,
    admitting = 0,
    worker_flags = '[]',
    local_control = '{"paused":false,"draining":false}'
WHERE id IN (SELECT machine_id FROM machine_runtime);
