-- 0019: align the unread-results partial index with `threads::load`
-- (`has_thread = 1` introduced in 0012), replacing the unused
-- `jobs_unread_results` index that keyed on `session_id IS NOT NULL`
-- and forced a full `jobs` table scan every 30 s. Including `phase` and
-- `has_thread` as leading key columns ensures SQLite's planner ranks this
-- partial index ahead of `jobs_by_phase (phase, seq)` both with and without
-- `sqlite_stat1` statistics.
DROP INDEX IF EXISTS jobs_unread_results;
CREATE INDEX IF NOT EXISTS jobs_unread_threaded
    ON jobs (phase, has_thread, updated_at)
    WHERE phase = 'finished' AND has_thread = 1 AND result_seen_at IS NULL;
