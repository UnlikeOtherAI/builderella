-- 0014: drop redundant `log_chunks_by_job` index.
-- `log_chunks_by_job_len (job_id, id, len)` is a strict superset of `(job_id, id)`
-- and satisfies every `(job_id, id)` range, ordering, and existence query while
-- also covering `tail_start` lookups. Removing the duplicate saves ~15% of ledger
-- size and cuts `log_chunks` B-tree write amplification by a third.
DROP INDEX IF EXISTS log_chunks_by_job;
