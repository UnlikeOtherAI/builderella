//! Jobs: idempotent submission, queries, and the job-level phase changes
//! the attempt transitions drive.

use crate::db::{
    Ctx, all_rows, clamp_int, count, enum_text, enumeration, exec, flag, id, json, ms, opt_id,
    opt_json, opt_row, opt_text, opt_time, snapshot_id, text, time, to_json, uint, uint32,
};
use crate::events::emit;
use crate::identity::{load_principal, require_role};
use crate::{
    JobCounts, JobWarningSummary, Ledger, LedgerError, QueuedJob, QueuedJobSnapshot, Result, phase,
    projects,
};
use bella_core::UnixMillis;
use bella_core::api::{
    AttemptView, CacheStatus, EntityKind, JobView, ListJobsQuery, Role, StepView, SubmissionKind,
    SubmitJobRequest,
};
use bella_core::ids::{Digest, JobId, PrincipalId, ProjectId, SessionId, SnapshotId};
use bella_core::job::{
    CleanupState, JobPhase, JobSpec, Outcome, Priority, QueueReason, RetryClass,
};
use bella_core::platform::{PlacementChoice, Platform, PlatformSelector};
use bella_core::snapshot::SnapshotMeta;
use rusqlite::{Row, params};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

/// The part of a job that transitions read.
pub(crate) struct JobRow {
    pub id: JobId,
    pub project_id: ProjectId,
    pub snapshot_id: SnapshotId,
    pub phase: JobPhase,
    pub outcome: Option<Outcome>,
    pub cleanup: CleanupState,
    pub cancel_requested: bool,
    /// Generation of the newest attempt; 0 before the first offer.
    pub generation: u32,
    pub retry_class: RetryClass,
    pub max_attempts: u32,
}

pub(crate) fn load_row(c: &Ctx<'_>, job: &JobId) -> Result<JobRow> {
    opt_row(
        c.conn,
        "SELECT id, project_id, snapshot_id, phase, outcome, cleanup, cancel_requested,
                generation, retry_class, max_attempts
         FROM jobs WHERE id = ?1",
        params![job.as_str()],
        |row| {
            Ok(JobRow {
                id: id(row, "id")?,
                project_id: id(row, "project_id")?,
                snapshot_id: snapshot_id(row, "snapshot_id")?,
                phase: enumeration(row, "phase")?,
                outcome: opt_json(row, "outcome")?,
                cleanup: enumeration(row, "cleanup")?,
                cancel_requested: flag(row, "cancel_requested")?,
                generation: uint32(row, "generation")?,
                retry_class: enumeration(row, "retry_class")?,
                max_attempts: uint32(row, "max_attempts")?,
            })
        },
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("job {job}")))
}

pub(crate) fn decode_spec_blob(raw_text: Option<&str>, blob: Option<&[u8]>) -> Result<JobSpec> {
    if let Some(compressed) = blob {
        let decompressed = crate::compress::decompress_spec(compressed)?;
        let text = std::str::from_utf8(&decompressed)
            .map_err(|e| LedgerError::Corrupt(format!("stored spec is not UTF-8: {e}")))?;
        return crate::db::from_json(text);
    }
    if let Some(raw) = raw_text
        && !raw.is_empty()
    {
        return crate::db::from_json(raw);
    }
    Err(LedgerError::Corrupt(
        "missing job specification payload".into(),
    ))
}

pub(crate) fn store_spec(c: &Ctx<'_>, spec: &JobSpec) -> Result<(Digest, String, Digest)> {
    let spec_json = to_json(spec)?;
    let digest = Digest::of_bytes(spec_json.as_bytes());
    let exists = opt_row(
        c.conn,
        "SELECT 1 FROM job_specs WHERE digest = ?1",
        params![digest.as_str()],
        |_| Ok(()),
    )?
    .is_some();
    if !exists {
        let compressed = crate::compress::compress(spec_json.as_bytes())?;
        exec(
            c.conn,
            "INSERT OR IGNORE INTO job_specs (digest, spec) VALUES (?1, ?2)",
            params![digest.as_str(), compressed],
        )?;
    }
    let work_key = crate::work::Work::of(spec)?.key;
    let pc_digest = Digest::of_bytes(to_json(&(&spec.placement, &spec.compatibility))?.as_bytes());
    Ok((digest, work_key, pc_digest))
}

pub(crate) fn load_spec(c: &Ctx<'_>, job: &JobId) -> Result<JobSpec> {
    opt_row(
        c.conn,
        "SELECT j.spec, js.spec
         FROM jobs j LEFT JOIN job_specs js ON js.digest = j.spec_digest
         WHERE j.id = ?1",
        params![job.as_str()],
        |row| {
            let raw = row.get_ref(0)?.as_str().ok();
            let blob = row.get_ref(1)?.as_blob().ok();
            decode_spec_blob(raw, blob)
        },
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("job {job}")))
}

/// Attempts of this job that received a start permit.
pub(crate) fn started_attempts(c: &Ctx<'_>, job: &JobId) -> Result<u64> {
    count(
        c.conn,
        "SELECT COUNT(*) FROM attempts WHERE job_id = ?1 AND start_committed_at IS NOT NULL",
        params![job.as_str()],
    )
}

/// May a fresh attempt be created automatically after `outcome`?
pub(crate) fn will_retry(c: &Ctx<'_>, job: &JobRow, outcome: &Outcome) -> Result<bool> {
    if job.cancel_requested || !outcome.is_retryable(job.retry_class) {
        return Ok(false);
    }
    Ok(started_attempts(c, &job.id)? < u64::from(job.max_attempts.max(1)))
}

/// Move a job to `to` as part of its attempt's progress. Does nothing when
/// it is already there.
pub(crate) fn set_phase(c: &Ctx<'_>, job: &JobRow, to: JobPhase) -> Result<()> {
    if job.phase == to {
        return Ok(());
    }
    phase::check(&format!("job {}", job.id), job.phase, to)?;
    let name = enum_text(&to)?;
    exec(
        c.conn,
        "UPDATE jobs SET phase = ?1, queue_reason = NULL WHERE id = ?2",
        params![name, job.id.as_str()],
    )?;
    emit(
        c,
        EntityKind::Job,
        job.id.as_str(),
        Some(&job.id),
        &format!("job.{name}"),
        json!({ "generation": job.generation }),
    )?;
    Ok(())
}

/// Finish a job. An outcome the job already carries is kept.
pub(crate) fn finish(
    c: &Ctx<'_>,
    job: &JobRow,
    outcome: &Outcome,
    cleanup: CleanupState,
) -> Result<()> {
    phase::check(&format!("job {}", job.id), job.phase, JobPhase::Finished)?;
    let outcome = job.outcome.as_ref().unwrap_or(outcome);
    let outcome_type = crate::db::outcome_type_str(outcome);
    let needs_index = job.generation > 0
        && matches!(
            outcome,
            Outcome::Failed { .. } | Outcome::TimedOut { .. } | Outcome::ResourceExhausted { .. }
        );
    exec(
        c.conn,
        "UPDATE jobs SET phase = 'finished', outcome = ?1, outcome_type = ?2,
                needs_failure_index = ?3, cleanup = ?4, queue_reason = NULL
         WHERE id = ?5",
        params![
            to_json(outcome)?,
            outcome_type,
            needs_index,
            enum_text(&cleanup)?,
            job.id.as_str()
        ],
    )?;
    if job.phase == JobPhase::Queued {
        exec(
            c.conn,
            "UPDATE build_inputs SET resolved=1 WHERE consumer=?1 AND resolved=0",
            params![job.id.as_str()],
        )?;
    }
    let finished_seq = emit(
        c,
        EntityKind::Job,
        job.id.as_str(),
        Some(&job.id),
        "job.finished",
        json!({ "outcome": outcome, "generation": job.generation }),
    )?;
    exec(
        c.conn,
        "UPDATE jobs SET finished_seq = ?1 WHERE id = ?2",
        params![crate::db::int(finished_seq)?, job.id.as_str()],
    )?;
    c.finished_bumped.set(true);
    Ok(())
}

/// Put a job back in the queue after its attempt's reservation was
/// released. `retry` marks a fresh attempt after a retryable outcome, as
/// opposed to an offer that never started.
pub(crate) fn requeue(
    c: &Ctx<'_>,
    job: &JobRow,
    reason: Option<&QueueReason>,
    retry: bool,
) -> Result<()> {
    phase::check(&format!("job {}", job.id), job.phase, JobPhase::Queued)?;
    let reason_json = match reason {
        Some(reason) => Some(to_json(reason)?),
        None => None,
    };
    exec(
        c.conn,
        "UPDATE jobs SET phase = 'queued', outcome = NULL, outcome_type = NULL,
                needs_failure_index = 0, cleanup = 'not_started',
                queue_reason = ?1, environment_id = NULL, result_seen_at = NULL,
                queued_at = CASE WHEN ?2 THEN ?3 ELSE queued_at END
         WHERE id = ?4",
        params![reason_json, retry, ms(c.now), job.id.as_str()],
    )?;
    emit(
        c,
        EntityKind::Job,
        job.id.as_str(),
        Some(&job.id),
        "job.queued",
        json!({ "retry": retry, "after_generation": job.generation }),
    )?;
    Ok(())
}

// -------------------------------------------------------------------- views

// All three projections expose the same policy columns. Only a detail
// read joins the compressed specification table.
const JOB_COLUMNS: &str = "j.id, j.project_id, p.name AS project_name, j.principal_id,
     j.session, j.snapshot_id, j.recipe, j.priority, j.phase, j.outcome, j.cleanup,
     j.cancel_requested, j.queue_reason, j.envelope, j.created_at, j.updated_at,
     j.environment_id, j.last_event, j.dependency_warnings,
     (j.result_cache_key IS NOT NULL) AS result_cacheable,
     j.has_caches, j.pinned_machine, j.auto_size, j.delegates_to_daemon,
     (j.is_environment OR j.environment_id IS NOT NULL) AS is_environment";
const JOB_FROM: &str = "FROM jobs j JOIN projects p ON p.id = j.project_id";

fn initial_cache_status(result_cacheable: bool, has_caches: bool) -> Option<CacheStatus> {
    if has_caches {
        None
    } else if result_cacheable {
        Some(CacheStatus::ResultCacheable)
    } else {
        Some(CacheStatus::Uncached)
    }
}

fn view_from(row: &Row<'_>, with_spec: bool) -> Result<JobView> {
    let phase: JobPhase = enumeration(row, "phase")?;
    let result_cacheable = flag(row, "result_cacheable")?;
    let has_caches = flag(row, "has_caches")?;
    let pinned_machine: Option<String> = row.get("pinned_machine")?;
    let auto_size = flag(row, "auto_size")?;
    Ok(JobView {
        failure_help: None,
        failure_errors: None,
        failure_history: None,
        submission: None,
        cache_status: initial_cache_status(result_cacheable, has_caches),
        optimization_hints: Vec::new(),
        pinned_machine,
        auto_size,
        delegates_to_daemon: flag(row, "delegates_to_daemon")?,
        is_environment: flag(row, "is_environment")?,
        id: id(row, "id")?,
        project_id: id(row, "project_id")?,
        project_name: text(row, "project_name")?,
        principal_id: id(row, "principal_id")?,
        session: opt_json(row, "session")?,
        snapshot_id: snapshot_id(row, "snapshot_id")?,
        recipe: text(row, "recipe")?,
        priority: enumeration(row, "priority")?,
        phase,
        outcome: opt_json(row, "outcome")?,
        cleanup: enumeration(row, "cleanup")?,
        cancel_requested: flag(row, "cancel_requested")?,
        queue_reason: if phase == JobPhase::Queued {
            opt_json(row, "queue_reason")?
        } else {
            None
        },
        envelope: json(row, "envelope")?,
        created_at: time(row, "created_at")?,
        updated_at: time(row, "updated_at")?,
        attempts: Vec::new(),
        environment_id: opt_id(row, "environment_id")?,
        last_event: uint(row, "last_event")?,
        dependency_warnings: json(row, "dependency_warnings")?,
        warnings: Vec::new(),
        spec: if with_spec {
            let raw = row.get_ref("raw_spec")?.as_str().ok();
            let blob = row.get_ref("packed_spec")?.as_blob().ok();
            Some(decode_spec_blob(raw, blob)?)
        } else {
            None
        },
    })
}

/// Batch-load attempts, steps, and (if needed) quarantine reasons for a slice
/// of `JobView`s in 2–3 cached queries instead of `O(jobs * attempts)` N+1 queries.
pub(crate) fn attach_attempts_batch(c: &Ctx<'_>, views: &mut [JobView]) -> Result<()> {
    if views.is_empty() {
        return Ok(());
    }
    const CHUNK: usize = 500;
    let mut job_index: HashMap<JobId, usize> = HashMap::with_capacity(views.len());
    for (idx, v) in views.iter().enumerate() {
        job_index.insert(v.id.clone(), idx);
    }

    let mut attempts_by_id: HashMap<String, (usize, usize)> = HashMap::new();
    let mut all_attempt_ids: Vec<&str> = Vec::new();
    let mut quarantined_missing: Vec<(usize, usize)> = Vec::new();

    let job_ids: Vec<JobId> = views.iter().map(|v| v.id.clone()).collect();
    for chunk in job_ids.chunks(CHUNK) {
        let chunk_strs: Vec<&str> = chunk.iter().map(JobId::as_str).collect();
        let ids_json = to_json(&chunk_strs)?;
        let mut stmt = c.conn.prepare_cached(
            "SELECT a.job_id, a.id, a.generation, a.machine_id, m.name, a.phase, a.outcome,
                    a.cleanup, a.uncertain, a.start_committed_at, a.reserved, a.usage,
                    a.offered_at, a.started_at, a.exited_at, a.released_at, a.quarantine_reason,
                    a.release_reason, a.rejection_detail, a.observation_started_at
             FROM attempts a JOIN machines m ON m.id = a.machine_id
             WHERE a.job_id IN (SELECT value FROM json_each(?1))
             ORDER BY a.job_id, a.generation",
        )?;
        let mut rows = stmt.query(params![ids_json])?;
        while let Some(row) = rows.next()? {
            let job_id: JobId = id(row, 0)?;
            let Some(&j_idx) = job_index.get(&job_id) else {
                continue;
            };
            let q_reason: Option<String> = row.get(16)?;
            let release_reason: Option<String> = row.get(17)?;
            let rejection_detail: Option<String> = row.get(18)?;
            let attempt_view = AttemptView {
                id: id(row, 1)?,
                generation: uint32(row, 2)?,
                machine_id: id(row, 3)?,
                machine_name: text(row, 4)?,
                phase: enumeration(row, 5)?,
                outcome: opt_json(row, 6)?,
                cleanup: enumeration(row, 7)?,
                uncertain: flag(row, 8)?,
                start_committed: opt_time(row, 9)?.is_some(),
                reserved: json(row, 10)?,
                usage: opt_json(row, 11)?,
                offered_at: time(row, 12)?,
                observation_started_at: opt_time(row, 19)?,
                started_at: opt_time(row, 13)?,
                exited_at: opt_time(row, 14)?,
                released_at: opt_time(row, 15)?,
                quarantine_reason: q_reason,
                release_reason,
                rejection_detail,
                steps: Vec::new(),
            };
            let is_q = (attempt_view.cleanup == CleanupState::Quarantined
                || attempt_view.phase == JobPhase::Quarantined)
                && attempt_view.quarantine_reason.is_none();
            let a_id_str = attempt_view.id.as_str().to_string();
            let a_idx = views[j_idx].attempts.len();
            views[j_idx].attempts.push(attempt_view);
            attempts_by_id.insert(a_id_str, (j_idx, a_idx));
            if is_q {
                quarantined_missing.push((j_idx, a_idx));
            }
        }
    }

    all_attempt_ids.reserve(attempts_by_id.len());
    for key in attempts_by_id.keys() {
        all_attempt_ids.push(key.as_str());
    }
    for chunk in all_attempt_ids.chunks(CHUNK) {
        let ids_json = to_json(chunk)?;
        let mut stmt = c.conn.prepare_cached(
            "SELECT attempt_id, name, kind, state, exit_code, started_at, finished_at
             FROM attempt_steps
             WHERE attempt_id IN (SELECT value FROM json_each(?1))
             ORDER BY attempt_id, position",
        )?;
        let mut rows = stmt.query(params![ids_json])?;
        while let Some(row) = rows.next()? {
            let aid = row
                .get_ref(0)?
                .as_str()
                .map_err(|e| LedgerError::Corrupt(format!("expected text attempt_id: {e}")))?;
            let Some(&(j_idx, a_idx)) = attempts_by_id.get(aid) else {
                continue;
            };
            views[j_idx].attempts[a_idx].steps.push(StepView {
                name: text(row, 1)?,
                kind: enumeration(row, 2)?,
                state: enumeration(row, 3)?,
                exit_code: row.get::<_, Option<i32>>(4)?,
                started_at: opt_time(row, 5)?,
                finished_at: opt_time(row, 6)?,
            });
        }
    }

    for (j_idx, a_idx) in quarantined_missing {
        let job_id = views[j_idx].id.clone();
        let attempt_str = views[j_idx].attempts[a_idx].id.as_str().to_string();
        views[j_idx].attempts[a_idx].quarantine_reason =
            quarantine_reason(c, &job_id, &attempt_str)?;
    }

    for view in views {
        // A retry can be queued with a completed attempt from the previous generation.
        if view.phase != JobPhase::Queued
            && let Some(usage) = view.current_attempt().and_then(|a| a.usage.as_ref())
        {
            let daemon = usage.coverage
                == Some(bella_core::measurement::MeasurementCoverage::ExternalDaemon);
            view.cache_status = crate::observation::mounted_status(usage).or(view.cache_status);
            if daemon {
                view.delegates_to_daemon = true;
                view.auto_size = false;
            }
        }
    }

    Ok(())
}

pub(crate) fn view(c: &Ctx<'_>, job: &JobId, with_spec: bool) -> Result<JobView> {
    let sql = if with_spec {
        format!(
            "SELECT {JOB_COLUMNS}, j.spec AS raw_spec, js.spec AS packed_spec {JOB_FROM}
            LEFT JOIN job_specs js ON js.digest = j.spec_digest WHERE j.id = ?1"
        )
    } else {
        format!("SELECT {JOB_COLUMNS} {JOB_FROM} WHERE j.id = ?1")
    };
    let mut view = opt_row(c.conn, &sql, params![job.as_str()], |row| {
        view_from(row, with_spec)
    })?
    .ok_or_else(|| LedgerError::NotFound(format!("job {job}")))?;
    attach_attempts_batch(c, std::slice::from_mut(&mut view))?;
    Ok(view)
}

/// Batch-load job views with their `JobSpec` (serving deduplicated specs from
/// `spec_cache` to skip repeated zstd decompression and JSON parsing) and
/// attach attempts/steps in a fixed number of queries. Preserves `ids` order.
pub(crate) fn views_with_specs(
    c: &Ctx<'_>,
    ids: &[JobId],
    spec_cache: &std::sync::Mutex<HashMap<Digest, Arc<JobSpec>>>,
) -> Result<Vec<JobView>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    const CHUNK: usize = 500;
    const MAX_SPEC_CACHE: usize = 512;

    let mut fetched: HashMap<JobId, (JobView, Option<Digest>, Option<String>)> =
        HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(CHUNK) {
        let chunk_strs: Vec<&str> = chunk.iter().map(JobId::as_str).collect();
        let ids_json = to_json(&chunk_strs)?;
        let mut stmt = c.conn.prepare_cached(&format!(
            "SELECT {JOB_COLUMNS}, j.spec_digest, j.spec AS raw_spec {JOB_FROM}
             WHERE j.id IN (SELECT value FROM json_each(?1))"
        ))?;
        let mut rows = stmt.query(params![ids_json])?;
        while let Some(row) = rows.next()? {
            let view = view_from(row, false)?;
            let spec_digest = match row.get_ref("spec_digest")? {
                rusqlite::types::ValueRef::Null => None,
                rusqlite::types::ValueRef::Text(b) => {
                    let s = std::str::from_utf8(b)
                        .map_err(|e| LedgerError::Corrupt(format!("invalid spec_digest: {e}")))?;
                    Some(Digest::parse(s).map_err(|e| LedgerError::Corrupt(e.to_string()))?)
                }
                _ => None,
            };
            let raw_spec = row
                .get_ref("raw_spec")?
                .as_str()
                .ok()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            fetched.insert(view.id.clone(), (view, spec_digest, raw_spec));
        }
    }

    let mut views: Vec<JobView> = Vec::with_capacity(ids.len());
    let mut digests: Vec<Option<Digest>> = Vec::with_capacity(ids.len());
    let mut raws: Vec<Option<String>> = Vec::with_capacity(ids.len());
    for job_id in ids {
        let (view, spec_digest, raw_spec) = fetched
            .remove(job_id)
            .ok_or_else(|| LedgerError::NotFound(format!("job {job_id}")))?;
        views.push(view);
        digests.push(spec_digest);
        raws.push(raw_spec);
    }

    let mut missing_digests: Vec<Digest> = Vec::new();
    let mut missing_seen: std::collections::HashSet<Digest> = std::collections::HashSet::new();
    {
        let cache = spec_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, digest_opt) in digests.iter().enumerate() {
            if let Some(d) = digest_opt {
                if let Some(spec) = cache.get(d) {
                    views[i].spec = Some((**spec).clone());
                } else if missing_seen.insert(d.clone()) {
                    missing_digests.push(d.clone());
                }
            }
        }
    }
    if !missing_digests.is_empty() {
        let mut loaded: HashMap<Digest, Arc<JobSpec>> =
            HashMap::with_capacity(missing_digests.len());
        for chunk in missing_digests.chunks(CHUNK) {
            let ids_json = to_json(&chunk.iter().map(Digest::as_str).collect::<Vec<_>>())?;
            let mut stmt = c.conn.prepare_cached(
                "SELECT digest, spec FROM job_specs
                 WHERE digest IN (SELECT value FROM json_each(?1))",
            )?;
            let mut rows = stmt.query(params![ids_json])?;
            while let Some(row) = rows.next()? {
                let d: Digest = crate::db::digest(row, 0)?;
                let blob = row
                    .get_ref(1)?
                    .as_blob()
                    .map_err(|e| LedgerError::Corrupt(format!("expected blob spec: {e}")))?;
                let spec = decode_spec_blob(None, Some(blob))?;
                loaded.insert(d, Arc::new(spec));
            }
        }
        {
            let mut cache = spec_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.len() + loaded.len() > MAX_SPEC_CACHE {
                let target = MAX_SPEC_CACHE / 2;
                while cache.len() > target {
                    if let Some(k) = cache.keys().next().cloned() {
                        cache.remove(&k);
                    } else {
                        break;
                    }
                }
            }
            for (d, spec) in &loaded {
                cache.insert(d.clone(), Arc::clone(spec));
            }
        }
        for (i, digest_opt) in digests.iter().enumerate() {
            if views[i].spec.is_none()
                && let Some(d) = digest_opt
                && let Some(spec) = loaded.get(d)
            {
                views[i].spec = Some((**spec).clone());
            }
        }
    }
    for (i, raw_opt) in raws.iter().enumerate() {
        if views[i].spec.is_none() {
            views[i].spec = Some(decode_spec_blob(raw_opt.as_deref(), None)?);
        }
    }

    attach_attempts_batch(c, &mut views)?;
    Ok(views)
}

const QUEUED: &str = "j.phase = 'queued'";
pub(crate) const ACTIVE_WORK: &str = "j.phase IN ('queued','offered','preparing','executing')";

/// A queue response includes only waiting entries. Its warnings also need
/// to know about a newer run that has already left the queue. Read both in
/// submission order without fetching any in-flight attempts or steps.
pub(crate) fn queued_views(
    c: &Ctx<'_>,
    mut summaries: Option<&mut Vec<JobWarningSummary>>,
) -> Result<Vec<(UnixMillis, JobView)>> {
    let mut times = Vec::new();
    let mut views = Vec::new();
    let phases = if summaries.is_some() {
        ACTIVE_WORK
    } else {
        QUEUED
    };
    let mut statement = c.conn.prepare_cached(&format!(
        "SELECT {JOB_COLUMNS}, j.queued_at, j.work_key, j.seq {JOB_FROM}
         WHERE {phases} ORDER BY j.seq"
    ))?;
    let mut rows = statement.query(params![])?;
    while let Some(row) = rows.next()? {
        if let Some(output) = &mut summaries
            && enumeration::<JobPhase, _>(row, "phase")? != JobPhase::Queued
        {
            output.push(warning_summary(row)?);
            continue;
        }
        let at = time(row, "queued_at")?;
        let view = view_from(row, false)?;
        if let Some(output) = &mut summaries {
            output.push(JobWarningSummary::from_view(
                &view,
                at,
                uint(row, "seq")?,
                opt_text(row, "work_key")?,
            ));
        }
        times.push(at);
        views.push(view);
    }
    attach_attempts_batch(c, &mut views)?;
    Ok(times.into_iter().zip(views).collect())
}

impl JobWarningSummary {
    pub fn from_view(
        job: &JobView,
        queued_at: UnixMillis,
        submit_seq: u64,
        work_key: Option<String>,
    ) -> Self {
        Self {
            phase: job.phase,
            submit_seq,
            queued_at,
            work_key,
            is_environment: job.is_environment || job.environment_id.is_some(),
            id: job.id.clone(),
            project_id: job.project_id.clone(),
            project_name: job.project_name.clone(),
            principal_id: job.principal_id.clone(),
            session: job.session.clone(),
            snapshot_id: job.snapshot_id.clone(),
            recipe: job.recipe.clone(),
            cancel_requested: job.cancel_requested,
            created_at: job.created_at,
            queue_reason: job.queue_reason.clone(),
        }
    }
}

pub(crate) const WARNING_COLUMNS: &str =
    "j.id, j.project_id, p.name AS project_name, j.principal_id, j.session, j.snapshot_id, j.recipe,
     j.phase, j.cancel_requested, j.created_at, j.queued_at, j.queue_reason, j.work_key, j.seq,
     (j.is_environment OR j.environment_id IS NOT NULL) AS is_environment";

pub(crate) fn warning_summary(row: &Row<'_>) -> Result<JobWarningSummary> {
    Ok(JobWarningSummary {
        phase: enumeration(row, "phase")?,
        id: id(row, "id")?,
        project_id: id(row, "project_id")?,
        project_name: text(row, "project_name")?,
        principal_id: id(row, "principal_id")?,
        session: opt_json(row, "session")?,
        snapshot_id: snapshot_id(row, "snapshot_id")?,
        recipe: text(row, "recipe")?,
        cancel_requested: flag(row, "cancel_requested")?,
        created_at: time(row, "created_at")?,
        queued_at: time(row, "queued_at")?,
        queue_reason: opt_json(row, "queue_reason")?,
        work_key: opt_text(row, "work_key")?,
        submit_seq: uint(row, "seq")?,
        is_environment: flag(row, "is_environment")?,
    })
}

fn warning_summaries(c: &Ctx<'_>, phases: &str) -> Result<Vec<JobWarningSummary>> {
    all_rows(
        c.conn,
        &format!("SELECT {WARNING_COLUMNS} {JOB_FROM} WHERE {phases} ORDER BY j.seq"),
        params![],
        warning_summary,
    )
}

fn bind_request_key(
    c: &Ctx<'_>,
    principal: &PrincipalId,
    idempotency_key: Option<&str>,
    request_digest: &Digest,
    job: &JobId,
) -> Result<()> {
    if let Some(key) = idempotency_key {
        exec(
            c.conn,
            "INSERT INTO idempotency_keys (principal_id, key, request_digest, job_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                principal.as_str(),
                key,
                request_digest.as_str(),
                job.as_str(),
                ms(c.now)
            ],
        )?;
    }
    Ok(())
}

fn submit(
    c: &Ctx<'_>,
    principal: &PrincipalId,
    idempotency_key: Option<&str>,
    request: &SubmitJobRequest,
    warnings: &[bella_core::job::MachineBlocker],
    initial_reason: Option<&QueueReason>,
) -> Result<(JobView, Option<(Digest, JobSpec)>)> {
    let submitter = load_principal(c, principal)?;
    if submitter.revoked_at.is_some() {
        return Err(LedgerError::Unauthorized(format!(
            "principal {principal} is revoked"
        )));
    }
    let receipt = |job: &JobId, kind| -> Result<(JobView, Option<(Digest, JobSpec)>)> {
        let mut value = view(c, job, false)?;
        value.submission = Some(kind);
        Ok((value, None))
    };
    let request_digest = {
        let mut dw = bella_core::ids::DigestWriter::new();
        if request.session.is_none() {
            serde_json::to_writer(&mut dw, request)
                .map_err(|e| LedgerError::Corrupt(format!("cannot encode request: {e}")))?;
        } else {
            let identity = SubmitJobRequest {
                session: None,
                ..request.clone()
            };
            serde_json::to_writer(&mut dw, &identity)
                .map_err(|e| LedgerError::Corrupt(format!("cannot encode request: {e}")))?;
        }
        dw.finish().0
    };
    if let Some(key) = idempotency_key {
        if key.is_empty() || key.len() > 255 {
            return Err(LedgerError::Invalid(
                "an idempotency key must have 1 to 255 bytes".into(),
            ));
        }
        let previous = opt_row(
            c.conn,
            "SELECT request_digest, job_id FROM idempotency_keys
             WHERE principal_id = ?1 AND key = ?2",
            params![principal.as_str(), key],
            |row| Ok((text(row, 0)?, id::<JobId, _>(row, 1)?)),
        )?;
        if let Some((digest, job)) = previous {
            if digest != request_digest.as_str() {
                let mut dw = bella_core::ids::DigestWriter::new();
                serde_json::to_writer(&mut dw, request)
                    .map_err(|e| LedgerError::Corrupt(format!("cannot encode request: {e}")))?;
                if digest != dw.finish().0.as_str() {
                    return Err(LedgerError::IdempotencyMismatch {
                        key: key.to_string(),
                    });
                }
            }
            return receipt(&job, SubmissionKind::ReplayedRequest);
        }
    }

    let spec = &request.spec;
    if spec.steps.is_empty() {
        return Err(LedgerError::Invalid("a job needs at least one step".into()));
    }
    if !spec.envelope.is_well_formed() {
        return Err(LedgerError::Invalid(
            "the resource envelope must satisfy initial <= peak <= maximum".into(),
        ));
    }
    let project = projects::get_or_create(c, &request.project)?;
    if spec.priority == Priority::Urgent && !project.policy.allow_urgent {
        return Err(LedgerError::PolicyDenied(format!(
            "project `{}` does not allow urgent jobs",
            project.name
        )));
    }
    projects::snapshot(c, &request.snapshot_id)?;

    if let Some(build) = &request.build {
        if !(8..=128).contains(&build.key.len())
            || !build
                .key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".:_-".contains(&b))
        {
            return Err(LedgerError::Invalid("invalid component build key".into()));
        }
        exec(
            c.conn,
            "INSERT INTO component_builds(principal_id,project_id,build_key,digest) VALUES(?1,?2,?3,?4) ON CONFLICT DO NOTHING",
            params![
                principal.as_str(),
                project.id.as_str(),
                build.key,
                build.digest.as_str()
            ],
        )?;
        let stored = opt_row(
            c.conn,
            "SELECT digest FROM component_builds WHERE principal_id=?1 AND project_id=?2 AND build_key=?3",
            params![principal.as_str(), project.id.as_str(), build.key],
            |r| text(r, 0),
        )?;
        if stored.as_deref() != Some(build.digest.as_str()) {
            return Err(LedgerError::IdempotencyMismatch {
                key: build.key.clone(),
            });
        }
    }
    let share = request.build.as_ref().filter(|b| b.share);
    if share.is_some() && (request.cache_context.is_none() || spec.retry_class != RetryClass::Pure)
    {
        return Err(LedgerError::Invalid(
            "sharing requires pure work and a pinned cache context".into(),
        ));
    }
    if request
        .build
        .as_ref()
        .is_some_and(|b| !b.imports.is_empty())
        && (request.cache_context.is_some() || !spec.source_lan_only || spec.environment.is_some())
    {
        return Err(LedgerError::Invalid(
            "artifact consumers must be fresh LAN-only tasks without a lease".into(),
        ));
    }
    let cache_key = match &request.cache_context {
        Some(context) => {
            if context.trim().is_empty()
                || context.len() > 256
                || context.chars().any(char::is_control)
            {
                return Err(LedgerError::Invalid("cache_context must be a nonblank toolchain or external-input identity of at most 256 bytes".into()));
            }
            if spec.environment.is_some()
                || spec
                    .steps
                    .iter()
                    .any(|s| s.kind == bella_core::job::StepKind::Service)
            {
                return Err(LedgerError::Invalid(
                    "service and environment jobs require fresh execution".into(),
                ));
            }
            let identity = to_json(&(
                &request.snapshot_id,
                spec,
                &request.origin_platform,
                context,
            ))?;
            let digest = Digest::of_bytes(identity.as_bytes());
            let previous = opt_row(
                c.conn,
                "SELECT j.id, j.outcome = ?4 AND j.cancel_requested = 0 AND j.cleanup = 'released'
                        AND EXISTS (SELECT 1 FROM attempts a JOIN machines m ON a.machine_id=m.id
                                    WHERE a.job_id=j.id AND a.generation=j.generation
                                    AND a.cache_inventory_digest=m.inventory_digest AND m.connected=1
                                    AND m.retired_at IS NULL)
                        AND NOT EXISTS (SELECT 1 FROM jobs later WHERE later.project_id=j.project_id
                            AND later.principal_id=j.principal_id AND later.snapshot_id=j.snapshot_id
                            AND later.recipe=j.recipe
                            AND COALESCE(later.spec_digest, later.spec)=COALESCE(j.spec_digest, j.spec)
                            AND later.origin_platform=j.origin_platform
                            AND later.phase='finished' AND later.finished_seq>j.finished_seq
                            AND later.outcome_type IS NOT NULL AND later.outcome_type != 'succeeded')
                 FROM jobs j WHERE j.project_id=?1 AND j.principal_id=?2 AND j.result_cache_key=?3
                   AND j.phase='finished' ORDER BY j.finished_seq DESC LIMIT 1",
                params![
                    project.id.as_str(),
                    principal.as_str(),
                    digest.as_str(),
                    to_json(&Outcome::Succeeded)?
                ],
                |row| Ok((id::<JobId, _>(row, 0)?, flag(row, 1)?)),
            )?;
            if let Some((job, true)) = previous {
                emit(
                    c,
                    EntityKind::Job,
                    job.as_str(),
                    Some(&job),
                    "job.result_reused",
                    json!({"principal_id":principal,"session_id":request.session.as_ref().map(|s| &s.id)}),
                )?;
                bind_request_key(c, principal, idempotency_key, &request_digest, &job)?;
                return receipt(&job, SubmissionKind::ReusedSuccess);
            }
            if let Some(build) = share
                && let Some(job) =
                    crate::distribution::join(c, &project.id, principal, &digest, &build.key)?
            {
                bind_request_key(c, principal, idempotency_key, &request_digest, &job)?;
                return receipt(&job, SubmissionKind::JoinedRunning);
            }
            Some(digest)
        }
        None => None,
    };

    let (spec_digest, work_key, pc_digest) = store_spec(c, spec)?;
    let has_caches = !spec.caches.is_empty();
    let delegates_to_daemon = spec.delegates_work_to_daemon();
    let auto_size = spec.auto_size && !delegates_to_daemon;
    let pinned_machine = match &spec.placement {
        PlacementChoice::Machine { machine } => Some(machine.clone()),
        _ => None,
    };
    let has_thread = request
        .session
        .as_ref()
        .is_some_and(|s| s.thread_ref.is_some());
    let reason_json = initial_reason.map(to_json).transpose()?;

    let job = JobId::generate();
    exec(
        c.conn,
        "INSERT INTO jobs
             (id, project_id, principal_id, session_id, session, snapshot_id, origin_platform,
              recipe, priority, spec, spec_digest, has_caches, pinned_machine, auto_size,
              work_key, placement_compat_digest, timeout_secs, has_thread, queue_reason,
              envelope, retry_class, max_attempts, max_log_bytes, phase,
              cleanup, created_at, queued_at, updated_at, dependency_warnings, result_cache_key,
              delegates_to_daemon, is_environment)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '', ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, 'queued', 'not_started', ?23, ?23, ?23, ?24, ?25, ?26, ?27)",
        params![
            job.as_str(),
            project.id.as_str(),
            principal.as_str(),
            request.session.as_ref().map(|s| s.id.as_str()),
            match &request.session {
                Some(session) => Some(to_json(session)?),
                None => None,
            },
            request.snapshot_id.digest().as_str(),
            to_json(&request.origin_platform)?,
            spec.recipe,
            enum_text(&spec.priority)?,
            spec_digest.as_str(),
            has_caches,
            pinned_machine.as_deref(),
            auto_size,
            work_key,
            pc_digest.as_str(),
            clamp_int(spec.timeout_secs),
            has_thread,
            reason_json.as_deref(),
            to_json(&spec.envelope)?,
            enum_text(&spec.retry_class)?,
            spec.max_attempts.max(1),
            clamp_int(spec.outputs.max_log_bytes),
            ms(c.now),
            to_json(&warnings)?,
            cache_key.as_ref().map(Digest::as_str),
            delegates_to_daemon,
            spec.environment.is_some(),
        ],
    )?;
    bind_request_key(c, principal, idempotency_key, &request_digest, &job)?;
    let last_event = emit(
        c,
        EntityKind::Job,
        job.as_str(),
        Some(&job),
        "job.queued",
        json!({
            "project_id": project.id,
            "principal_id": principal,
            "snapshot_id": request.snapshot_id,
            "recipe": spec.recipe,
            "priority": spec.priority,
        }),
    )?;
    if let Some(build) = &request.build {
        crate::distribution::attach(c, &job, build)?;
        let (v, _) = receipt(&job, SubmissionKind::Created)?;
        return Ok((v, Some((spec_digest, spec.clone()))));
    }
    Ok((
        JobView {
            submission: Some(SubmissionKind::Created),
            cache_status: initial_cache_status(cache_key.is_some(), has_caches),
            optimization_hints: Vec::new(),
            pinned_machine,
            auto_size,
            delegates_to_daemon,
            is_environment: spec.environment.is_some(),
            id: job,
            project_id: project.id,
            project_name: project.name,
            principal_id: principal.clone(),
            session: request.session.clone(),
            snapshot_id: request.snapshot_id.clone(),
            recipe: spec.recipe.clone(),
            priority: spec.priority,
            phase: JobPhase::Queued,
            outcome: None,
            failure_help: None,
            failure_errors: None,
            failure_history: None,
            cleanup: CleanupState::NotStarted,
            cancel_requested: false,
            queue_reason: initial_reason.cloned(),
            dependency_warnings: warnings.to_vec(),
            warnings: Vec::new(),
            envelope: spec.envelope.clone(),
            created_at: c.now,
            updated_at: c.now,
            attempts: Vec::new(),
            environment_id: None,
            last_event,
            spec: None,
        },
        Some((spec_digest, spec.clone())),
    ))
}

fn queued_from(row: &Row<'_>) -> Result<QueuedJob> {
    let raw = row.get_ref("spec")?.as_str().ok();
    let blob = row.get_ref("spec_blob")?.as_blob().ok();
    Ok(QueuedJob {
        job_id: id(row, "id")?,
        submit_seq: uint(row, "seq")?,
        project_id: id(row, "project_id")?,
        project_name: text(row, "project_name")?,
        principal_id: id(row, "principal_id")?,
        session: opt_json(row, "session")?,
        session_id: opt_id(row, "session_id")?,
        snapshot_id: snapshot_id(row, "snapshot_id")?,
        snapshot_meta: json(row, "snapshot_meta")?,
        origin_platform: json(row, "origin_platform")?,
        priority: enumeration(row, "priority")?,
        spec: decode_spec_blob(raw, blob)?,
        created_at: time(row, "created_at")?,
        queued_at: time(row, "queued_at")?,
        started_attempts: uint32(row, "started_attempts")?,
        last_machine: opt_id(row, "last_machine")?,
    })
}

/// Load queued jobs for the scheduler using content-addressed `spec_cache` and
/// `meta_cache` to skip reading, decompressing, and parsing immutable payloads.
pub(crate) fn queued_snapshots_in_tx(
    c: &Ctx<'_>,
    limit: u32,
    spec_cache: &std::sync::Mutex<HashMap<Digest, Arc<JobSpec>>>,
    meta_cache: &std::sync::Mutex<HashMap<SnapshotId, Arc<SnapshotMeta>>>,
) -> Result<Vec<QueuedJobSnapshot>> {
    struct Header {
        job_id: JobId,
        project_id: ProjectId,
        session_id: Option<SessionId>,
        snapshot_id: SnapshotId,
        origin_platform: Platform,
        queued_at: UnixMillis,
        started_attempts: u32,
        spec_digest: Option<Digest>,
        has_dependency_warnings: bool,
    }

    let headers = all_rows(
        c.conn,
        "SELECT j.id, j.project_id, j.session_id, j.snapshot_id,
                j.origin_platform, j.queued_at,
                CASE WHEN j.generation = 0 THEN 0
                     ELSE (SELECT COUNT(*) FROM attempts a
                            WHERE a.job_id = j.id AND a.start_committed_at IS NOT NULL)
                END AS started_attempts,
                j.spec_digest,
                (j.dependency_warnings <> '[]') AS has_dependency_warnings
         FROM jobs j
         WHERE j.phase = 'queued'
           AND NOT EXISTS (SELECT 1 FROM build_inputs b WHERE b.consumer = j.id AND b.resolved = 0)
         ORDER BY j.seq LIMIT ?1",
        params![i64::from(limit.max(1))],
        |row| {
            let sd = match row.get_ref(7)? {
                rusqlite::types::ValueRef::Null => None,
                rusqlite::types::ValueRef::Text(b) => {
                    let s = std::str::from_utf8(b)
                        .map_err(|e| LedgerError::Corrupt(format!("invalid spec_digest: {e}")))?;
                    Some(Digest::parse(s).map_err(|e| LedgerError::Corrupt(e.to_string()))?)
                }
                _ => None,
            };
            Ok(Header {
                job_id: id(row, 0)?,
                project_id: id(row, 1)?,
                session_id: opt_id(row, 2)?,
                snapshot_id: snapshot_id(row, 3)?,
                origin_platform: json(row, 4)?,
                queued_at: time(row, 5)?,
                started_attempts: uint32(row, 6)?,
                spec_digest: sd,
                has_dependency_warnings: row.get::<_, i64>(8)? != 0,
            })
        },
    )?;

    if headers.is_empty() {
        return Ok(Vec::new());
    }

    const MAX_SPEC_CACHE: usize = 512;
    const MAX_META_CACHE: usize = 2048;
    const CHUNK: usize = 500;

    let mut resolved_specs: Vec<Option<Arc<JobSpec>>> = Vec::with_capacity(headers.len());
    let mut missing_digests: Vec<Digest> = Vec::new();
    let mut missing_digest_seen: std::collections::HashSet<Digest> =
        std::collections::HashSet::new();
    let mut legacy_indices: Vec<usize> = Vec::new();
    {
        let cache = spec_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, h) in headers.iter().enumerate() {
            if let Some(sd) = &h.spec_digest {
                if let Some(s) = cache.get(sd) {
                    resolved_specs.push(Some(Arc::clone(s)));
                } else {
                    resolved_specs.push(None);
                    if missing_digest_seen.insert(sd.clone()) {
                        missing_digests.push(sd.clone());
                    }
                }
            } else {
                resolved_specs.push(None);
                legacy_indices.push(i);
            }
        }
    }
    if !missing_digests.is_empty() {
        let mut loaded: HashMap<Digest, Arc<JobSpec>> =
            HashMap::with_capacity(missing_digests.len());
        for chunk in missing_digests.chunks(CHUNK) {
            let ids_json = to_json(&chunk.iter().map(Digest::as_str).collect::<Vec<_>>())?;
            let mut stmt = c.conn.prepare_cached(
                "SELECT digest, spec FROM job_specs
                 WHERE digest IN (SELECT value FROM json_each(?1))",
            )?;
            let mut rows = stmt.query(params![ids_json])?;
            while let Some(row) = rows.next()? {
                let d: Digest = crate::db::digest(row, 0)?;
                let blob = row
                    .get_ref(1)?
                    .as_blob()
                    .map_err(|e| LedgerError::Corrupt(format!("expected blob spec: {e}")))?;
                let spec = decode_spec_blob(None, Some(blob))?;
                loaded.insert(d, Arc::new(spec));
            }
        }
        {
            let mut cache = spec_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.len() + loaded.len() > MAX_SPEC_CACHE {
                let target = MAX_SPEC_CACHE / 2;
                while cache.len() > target {
                    if let Some(k) = cache.keys().next().cloned() {
                        cache.remove(&k);
                    } else {
                        break;
                    }
                }
            }
            for (d, spec) in &loaded {
                cache.insert(d.clone(), Arc::clone(spec));
            }
        }
        for (i, slot) in resolved_specs.iter_mut().enumerate() {
            if slot.is_none()
                && let Some(sd) = &headers[i].spec_digest
                && let Some(spec) = loaded.get(sd)
            {
                *slot = Some(Arc::clone(spec));
            }
        }
    }
    for i in legacy_indices {
        let spec = load_spec(c, &headers[i].job_id)?;
        resolved_specs[i] = Some(Arc::new(spec));
    }

    // Resolve snapshot metadata from cache; batch-load only unique misses.
    let mut resolved_metas: Vec<Option<Arc<SnapshotMeta>>> = Vec::with_capacity(headers.len());
    let mut missing_meta_ids: Vec<SnapshotId> = Vec::new();
    let mut missing_meta_seen: std::collections::HashSet<SnapshotId> =
        std::collections::HashSet::new();
    {
        let cache = meta_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for h in &headers {
            if let Some(m) = cache.get(&h.snapshot_id) {
                resolved_metas.push(Some(Arc::clone(m)));
            } else {
                resolved_metas.push(None);
                if missing_meta_seen.insert(h.snapshot_id.clone()) {
                    missing_meta_ids.push(h.snapshot_id.clone());
                }
            }
        }
    }
    if !missing_meta_ids.is_empty() {
        let mut loaded: HashMap<SnapshotId, Arc<SnapshotMeta>> =
            HashMap::with_capacity(missing_meta_ids.len());
        for chunk in missing_meta_ids.chunks(CHUNK) {
            let ids_json = to_json(
                &chunk
                    .iter()
                    .map(|s| s.digest().as_str())
                    .collect::<Vec<_>>(),
            )?;
            let mut stmt = c.conn.prepare_cached(
                "SELECT id, meta FROM snapshots WHERE id IN (SELECT value FROM json_each(?1))",
            )?;
            let mut rows = stmt.query(params![ids_json])?;
            while let Some(row) = rows.next()? {
                let sid: SnapshotId = snapshot_id(row, 0)?;
                let meta: SnapshotMeta = json(row, 1)?;
                loaded.insert(sid, Arc::new(meta));
            }
        }
        {
            let mut cache = meta_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.len() + loaded.len() > MAX_META_CACHE {
                let target = MAX_META_CACHE / 2;
                while cache.len() > target {
                    if let Some(k) = cache.keys().next().cloned() {
                        cache.remove(&k);
                    } else {
                        break;
                    }
                }
            }
            for (sid, meta) in &loaded {
                cache.insert(sid.clone(), Arc::clone(meta));
            }
        }
        for (i, slot) in resolved_metas.iter_mut().enumerate() {
            if slot.is_none()
                && let Some(meta) = loaded.get(&headers[i].snapshot_id)
            {
                *slot = Some(Arc::clone(meta));
            }
        }
    }

    let mut out = Vec::with_capacity(headers.len());
    for ((h, spec), meta) in headers.into_iter().zip(resolved_specs).zip(resolved_metas) {
        let Some(spec) = spec else {
            return Err(LedgerError::Corrupt(format!(
                "missing spec for queued job {}",
                h.job_id
            )));
        };
        let Some(snapshot_meta) = meta else {
            return Err(LedgerError::Corrupt(format!(
                "missing snapshot metadata for {}",
                h.snapshot_id
            )));
        };
        out.push(QueuedJobSnapshot {
            job_id: h.job_id,
            project_id: h.project_id,
            session_id: h.session_id,
            snapshot_id: h.snapshot_id,
            snapshot_meta,
            origin_platform: h.origin_platform,
            spec,
            queued_at: h.queued_at,
            started_attempts: h.started_attempts,
            has_dependency_warnings: h.has_dependency_warnings,
        });
    }
    Ok(out)
}

impl Ledger {
    /// Submit a job. It starts `Queued` with a frozen copy of the
    /// specification.
    ///
    /// With an idempotency key, the same principal submitting the same
    /// request again gets the job created the first time and no new row;
    /// the same key with a different request is
    /// [`LedgerError::IdempotencyMismatch`]. Keys are scoped to the
    /// principal. Without a key every call creates a job.
    ///
    /// The project is created with the default policy if needed. The
    /// snapshot must be registered. An urgent job needs a project that
    /// allows urgent work.
    pub fn submit_job(
        &self,
        principal: &PrincipalId,
        idempotency_key: Option<&str>,
        request: &SubmitJobRequest,
    ) -> Result<JobView> {
        self.submit_with_warnings(principal, idempotency_key, request, &[])
    }

    /// Save the placement assessment with the receipt in the same transaction.
    pub fn submit_with_warnings(
        &self,
        principal: &PrincipalId,
        idempotency_key: Option<&str>,
        request: &SubmitJobRequest,
        warnings: &[bella_core::job::MachineBlocker],
    ) -> Result<JobView> {
        self.submit_with_warnings_and_reason(principal, idempotency_key, request, warnings, None)
    }

    /// Save the placement assessment and initial queue reason in one durable transaction.
    pub fn submit_with_warnings_and_reason(
        &self,
        principal: &PrincipalId,
        idempotency_key: Option<&str>,
        request: &SubmitJobRequest,
        warnings: &[bella_core::job::MachineBlocker],
        initial_reason: Option<&QueueReason>,
    ) -> Result<JobView> {
        let (view, cached) = self.write(|c| {
            submit(
                c,
                principal,
                idempotency_key,
                request,
                warnings,
                initial_reason,
            )
        })?;
        if let Some((digest, spec)) = cached {
            let mut cache = self
                .spec_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.len() < 512 {
                cache.entry(digest).or_insert_with(|| Arc::new(spec));
            }
        }
        Ok(view)
    }

    /// Fast O(1) check: is at least one job currently in `queued` phase?
    pub fn has_queued_jobs(&self) -> Result<bool> {
        self.read_single(|c| {
            Ok(opt_row(
                c.conn,
                "SELECT 1 FROM jobs WHERE phase = 'queued' LIMIT 1",
                params![],
                |_| Ok(()),
            )?
            .is_some())
        })
    }

    /// Fast lightweight projection of queued jobs for warning/backlog summaries.
    pub fn queued_warning_summaries(&self) -> Result<Vec<JobWarningSummary>> {
        self.read_single(|c| warning_summaries(c, QUEUED))
    }

    /// Active submissions for queue warnings and supersession. In-flight
    /// jobs are reference points only and never count as waiting.
    pub fn advisor_summaries(&self) -> Result<Vec<JobWarningSummary>> {
        self.read_single(|c| warning_summaries(c, ACTIVE_WORK))
    }

    /// Publish newly observed dependency changes while the original job is still in the queue.
    pub fn update_dependency_warnings(
        &self,
        updates: &[(JobId, Vec<bella_core::job::MachineBlocker>)],
    ) -> Result<bool> {
        self.write(|c| {
            let mut changed = false;
            for (job, warnings) in updates {
                let rows = exec(
                    c.conn,
                    "UPDATE jobs SET dependency_warnings=?2
                     WHERE id=?1 AND phase='queued' AND dependency_warnings<>?2",
                    params![job.as_str(), to_json(warnings)?],
                )?;
                if rows > 0 {
                    emit(
                        c,
                        EntityKind::Job,
                        job.as_str(),
                        Some(job),
                        "job.dependencies_changed",
                        json!({"count": warnings.len()}),
                    )?;
                    changed = true;
                }
            }
            Ok(changed)
        })
    }

    /// One job with its attempts, steps and specification.
    pub fn job(&self, job: &JobId) -> Result<JobView> {
        self.read(|c| {
            let mut result = view(c, job, true)?;
            crate::failures::annotate(c, &mut result);
            Ok(result)
        })
    }

    /// Jobs matching `query`, newest first, without specifications. The
    /// limit defaults to 100 and is capped at 1000. An unknown project
    /// name matches nothing.
    pub fn list_jobs(&self, query: &ListJobsQuery) -> Result<Vec<JobView>> {
        self.read(|c| {
            let project = match &query.project {
                Some(name) => match projects::by_name(c, name)? {
                    Some(project) => Some(project.id),
                    None => return Ok(Vec::new()),
                },
                None => None,
            };
            let limit = i64::from(query.limit.unwrap_or(100).clamp(1, 1000));
            let mut clauses: Vec<&'static str> = Vec::with_capacity(4);
            let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(5);
            if let Some(proj) = &project {
                clauses.push("j.project_id = ?");
                values.push(rusqlite::types::Value::Text(proj.as_str().to_string()));
            }
            if let Some(session) = &query.session {
                clauses.push("j.session_id = ?");
                values.push(rusqlite::types::Value::Text(session.as_str().to_string()));
            }
            if let Some(active) = query.active {
                if active {
                    clauses.push("j.phase != 'finished'");
                } else {
                    clauses.push("j.phase = 'finished'");
                }
            }
            if let Some(recipe) = &query.recipe {
                clauses.push("j.recipe = ?");
                values.push(rusqlite::types::Value::Text(recipe.clone()));
            }
            values.push(rusqlite::types::Value::Integer(limit));

            let mut sql = format!("SELECT {JOB_COLUMNS} {JOB_FROM}");
            if !clauses.is_empty() {
                sql.push_str(" WHERE ");
                sql.push_str(&clauses.join(" AND "));
            }
            sql.push_str(" ORDER BY j.seq DESC LIMIT ?");

            let mut stmt = c.conn.prepare_cached(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(values))?;
            let mut views = Vec::new();
            while let Some(row) = rows.next()? {
                views.push(view_from(row, false)?);
            }
            drop(rows);
            drop(stmt);
            attach_attempts_batch(c, &mut views)?;
            Ok(views)
        })
    }

    /// Queued jobs in submission order, with what a scheduler needs to
    /// place them. At most `limit` jobs.
    pub fn queued_jobs(&self, limit: u32) -> Result<Vec<QueuedJob>> {
        self.read_single(|c| {
            all_rows(
                c.conn,
                "SELECT j.seq, j.id, j.project_id, p.name AS project_name, j.principal_id,
                        j.session, j.session_id, j.snapshot_id, s.meta AS snapshot_meta,
                        j.origin_platform, j.priority, j.spec, js.spec AS spec_blob,
                        j.created_at, j.queued_at,
                        (SELECT COUNT(*) FROM attempts a
                          WHERE a.job_id = j.id AND a.start_committed_at IS NOT NULL)
                            AS started_attempts,
                        (SELECT a.machine_id FROM attempts a
                          WHERE a.job_id = j.id ORDER BY a.generation DESC LIMIT 1)
                            AS last_machine
                 FROM jobs j
                 JOIN projects p ON p.id = j.project_id
                 JOIN snapshots s ON s.id = j.snapshot_id
                 LEFT JOIN job_specs js ON js.digest = j.spec_digest
                 WHERE j.phase = 'queued'
                   AND NOT EXISTS (SELECT 1 FROM build_inputs b WHERE b.consumer=j.id AND b.resolved=0)
                 ORDER BY j.seq LIMIT ?1",
                params![i64::from(limit.max(1))],
                queued_from,
            )
        })
    }

    /// Number of jobs in each phase.
    pub fn job_counts(&self) -> Result<JobCounts> {
        self.read_single(counts)
    }

    /// Record why a queued job is waiting. Ignored, returning `false`, when
    /// the job is not queued. This is an explanation, not a transition: it
    /// writes no event.
    pub fn set_queue_reason(&self, job: &JobId, reason: &QueueReason) -> Result<bool> {
        self.write_relaxed(|c| set_queue_reason(c, job, reason))
    }

    /// [`Ledger::set_queue_reason`] for many jobs in one transaction.
    /// Returns how many were updated.
    pub fn set_queue_reasons(&self, reasons: &[(JobId, QueueReason)]) -> Result<u32> {
        if reasons.is_empty() {
            return Ok(0);
        }
        self.write_relaxed(|c| {
            let mut updated = 0;
            for (job, reason) in reasons {
                if set_queue_reason(c, job, reason)? {
                    updated += 1;
                }
            }
            Ok(updated)
        })
    }

    /// Like [`Ledger::set_queue_reasons`], serializing each unique shared
    /// `Arc<QueueReason>` JSON payload only once.
    pub fn set_queue_reasons_shared(&self, reasons: &[(JobId, Arc<QueueReason>)]) -> Result<u32> {
        if reasons.is_empty() {
            return Ok(0);
        }
        let mut encoded: HashMap<usize, String> = HashMap::new();
        for (_, reason) in reasons {
            let ptr = Arc::as_ptr(reason) as usize;
            if let std::collections::hash_map::Entry::Vacant(slot) = encoded.entry(ptr) {
                slot.insert(to_json(reason.as_ref())?);
            }
        }
        self.write_relaxed(|c| {
            let mut updated = 0;
            for (job, reason) in reasons {
                let ptr = Arc::as_ptr(reason) as usize;
                let json_str = &encoded[&ptr];
                let changed = exec(
                    c.conn,
                    "UPDATE jobs SET queue_reason = ?1 WHERE id = ?2 AND phase = 'queued'",
                    params![json_str, job.as_str()],
                )?;
                if changed == 1 {
                    updated += 1;
                }
            }
            Ok(updated)
        })
    }

    /// Queued jobs already recorded as `no_compatible_machine` in the ledger,
    /// mapped to their `queued_at` timestamp so auto-rejection survives restarts.
    pub fn queued_never_runnable_timestamps(&self) -> Result<HashMap<JobId, UnixMillis>> {
        self.read_single(|c| {
            let rows = all_rows(
                c.conn,
                "SELECT id, queued_at FROM jobs
                 WHERE phase = 'queued'
                   AND cancel_requested = 0
                   AND json_extract(queue_reason, '$.code') = 'no_compatible_machine'",
                params![],
                |row| Ok((id::<JobId, _>(row, 0)?, time(row, 1)?)),
            )?;
            Ok(rows.into_iter().collect())
        })
    }

    /// Automatically reject queued jobs that no enrolled machine can ever run.
    /// Jobs that already left `queued` or have a cancellation in progress are skipped.
    pub fn reject_never_runnable_jobs(&self, rejections: &[(JobId, String)]) -> Result<Vec<JobId>> {
        if rejections.is_empty() {
            return Ok(Vec::new());
        }
        self.write(|c| {
            let mut done = Vec::new();
            for (job_id, detail) in rejections {
                let job = match load_row(c, job_id) {
                    Ok(row) => row,
                    Err(LedgerError::NotFound(_)) => continue,
                    Err(error) => return Err(error),
                };
                if job.phase != JobPhase::Queued || job.cancel_requested {
                    continue;
                }
                finish(
                    c,
                    &job,
                    &Outcome::Rejected {
                        detail: detail.clone(),
                    },
                    job.cleanup,
                )?;
                done.push(job_id.clone());
            }
            Ok(done)
        })
    }

    /// Read the placement a pinned specification would get from the default
    /// unpin operation, without changing any job.
    pub fn default_unpinned_placement(&self, spec: &JobSpec) -> Result<Option<PlacementChoice>> {
        self.read(|c| default_unpinned_placement(c, spec))
    }

    /// Clear a queued job's `--machine` pin so the scheduler can place it on
    /// any compatible worker. Allowed for the submitting principal or a fleet
    /// administrator.
    pub fn unpin_job(
        &self,
        actor: &PrincipalId,
        job_id: &JobId,
        platform: Option<PlatformSelector>,
    ) -> Result<JobView> {
        self.write(|c| {
            let principal = load_principal(c, actor)?;
            let current = view(c, job_id, true)?;
            if principal.revoked_at.is_some()
                || principal.role < Role::Developer
                || (current.principal_id != *actor && principal.role != Role::Admin)
            {
                return Err(LedgerError::PolicyDenied(
                    "only the submitting principal or a fleet administrator can unpin this job"
                        .into(),
                ));
            }
            if current.phase != JobPhase::Queued {
                return Err(LedgerError::InvalidState(format!(
                    "job {job_id} is {}, not queued; only queued jobs can be unpinned",
                    enum_text(&current.phase)?
                )));
            }
            if current.cancel_requested {
                return Err(LedgerError::InvalidState(format!(
                    "job {job_id} is being cancelled"
                )));
            }
            let Some(mut spec) = current.spec else {
                return Err(LedgerError::NotFound(format!("job {job_id}")));
            };
            let _ = unpin_spec_in_tx(c, job_id, actor, &mut spec, platform)?;
            view(c, job_id, true)
        })
    }

    /// Clear every `--machine` pin on currently queued jobs so the fleet
    /// scheduler can distribute them across all compatible machines.
    /// Administrators only.
    pub fn unpin_queued_jobs(&self, actor: &PrincipalId) -> Result<Vec<JobView>> {
        self.write(|c| {
            require_role(c, actor, Role::Admin)?;
            let ids = all_rows(
                c.conn,
                "SELECT id FROM jobs
                 WHERE phase = 'queued' AND cancel_requested = 0 AND pinned_machine IS NOT NULL
                 ORDER BY seq",
                params![],
                |row| id::<JobId, _>(row, 0),
            )?;
            let mut changed = Vec::new();
            for job_id in ids {
                let mut spec = load_spec(c, &job_id)?;
                if !matches!(spec.placement, PlacementChoice::Machine { .. }) {
                    continue;
                }
                if unpin_spec_in_tx(c, &job_id, actor, &mut spec, None)? {
                    changed.push(view(c, &job_id, true)?);
                }
            }
            Ok(changed)
        })
    }
}

fn default_unpinned_placement(c: &Ctx<'_>, spec: &JobSpec) -> Result<Option<PlacementChoice>> {
    let PlacementChoice::Machine { machine } = &spec.placement else {
        return Ok(None);
    };
    if !spec.compatibility.build_hosts.is_empty() {
        return Ok(Some(PlacementChoice::Any));
    }
    Ok(Some(match resolve_machine_os(c, machine)? {
        Some(os) => PlacementChoice::Require {
            platform: PlatformSelector::os(os),
        },
        None => PlacementChoice::Any,
    }))
}

fn unpin_spec_in_tx(
    c: &Ctx<'_>,
    job_id: &JobId,
    actor: &PrincipalId,
    spec: &mut JobSpec,
    platform_override: Option<PlatformSelector>,
) -> Result<bool> {
    let previous = spec.placement.clone();
    let replacement = match platform_override {
        Some(platform) => {
            if platform == PlatformSelector::default() && !spec.compatibility.build_hosts.is_empty()
            {
                PlacementChoice::Any
            } else {
                PlacementChoice::Require { platform }
            }
        }
        None => {
            let Some(placement) = default_unpinned_placement(c, spec)? else {
                return Ok(false);
            };
            placement
        }
    };
    if replacement == previous {
        return Ok(false);
    }
    spec.placement = replacement.clone();
    let (spec_digest, work_key, pc_digest) = store_spec(c, spec)?;
    let pinned_machine = match &spec.placement {
        PlacementChoice::Machine { machine } => Some(machine.as_str()),
        _ => None,
    };
    let seq = emit(
        c,
        EntityKind::Job,
        job_id.as_str(),
        Some(job_id),
        "job.unpinned",
        json!({ "from": previous, "to": replacement, "by": actor }),
    )?;
    exec(
        c.conn,
        "UPDATE jobs SET spec = '', spec_digest = ?1, pinned_machine = ?2, work_key = ?3,
                placement_compat_digest = ?4, queue_reason = NULL, updated_at = ?5, last_event = ?6
         WHERE id = ?7",
        params![
            spec_digest.as_str(),
            pinned_machine,
            work_key,
            pc_digest.as_str(),
            ms(c.now),
            i64::try_from(seq).unwrap_or(i64::MAX),
            job_id.as_str()
        ],
    )?;
    Ok(true)
}

/// Row needed to run `bella_scheduler::evaluate` deterministically on any
/// active or recent job (not only queued ones).
#[derive(Clone, Debug)]
pub struct JobEvaluationRow {
    pub id: JobId,
    pub project_id: ProjectId,
    pub project_name: String,
    pub recipe: String,
    pub phase: JobPhase,
    pub running_on: Option<String>,
    pub snapshot_meta: SnapshotMeta,
    pub origin_platform: Platform,
    pub spec: JobSpec,
    pub queued_at: UnixMillis,
}

impl Ledger {
    /// Active jobs (queued or in progress), plus recent finished jobs up to
    /// `limit`, with their full specs and snapshot metadata so the controller
    /// can evaluate every job against every machine deterministically.
    pub fn job_evaluation_rows(&self, limit: u32) -> Result<Vec<JobEvaluationRow>> {
        self.read(|c| {
            let cap = i64::from(limit.clamp(1, 100));
            let map_row = |row: &Row<'_>| -> Result<JobEvaluationRow> {
                let phase: JobPhase = enumeration(row, 4)?;
                let running_on = if phase == JobPhase::Queued || phase == JobPhase::Finished {
                    None
                } else {
                    row.get::<_, Option<String>>(5)?
                };
                let raw_spec = row.get_ref(8)?.as_str().ok();
                let spec_blob = row.get_ref(9)?.as_blob().ok();
                Ok(JobEvaluationRow {
                    id: id(row, 0)?,
                    project_id: id(row, 1)?,
                    project_name: text(row, 2)?,
                    recipe: text(row, 3)?,
                    phase,
                    running_on,
                    snapshot_meta: json(row, 6)?,
                    origin_platform: json(row, 7)?,
                    spec: decode_spec_blob(raw_spec, spec_blob)?,
                    queued_at: time(row, 10)?,
                })
            };
            // Two indexed queries replace full-table `ORDER BY CASE`:
            // 1. Active jobs via `jobs_active_seq`
            let mut rows = all_rows(
                c.conn,
                "SELECT j.id, j.project_id, p.name AS project_name, j.recipe, j.phase,
                        CASE WHEN j.phase = 'queued' THEN NULL
                             ELSE (SELECT m.name FROM attempts a
                                   JOIN machines m ON m.id = a.machine_id
                                   WHERE a.job_id = j.id
                                   ORDER BY a.generation DESC LIMIT 1)
                        END AS running_on,
                        s.meta AS snapshot_meta, j.origin_platform, j.spec, js.spec, j.queued_at
                 FROM jobs j
                 JOIN projects p ON p.id = j.project_id
                 JOIN snapshots s ON s.id = j.snapshot_id
                 LEFT JOIN job_specs js ON js.digest = j.spec_digest
                 WHERE j.phase != 'finished' AND j.cancel_requested = 0
                 ORDER BY j.seq DESC
                 LIMIT ?1",
                params![cap],
                map_row,
            )?;
            let remaining = cap - i64::try_from(rows.len()).unwrap_or(cap);
            if remaining > 0 {
                // 2. Recent finished jobs via `jobs_by_phase (phase, seq)`
                let finished = all_rows(
                    c.conn,
                    "SELECT j.id, j.project_id, p.name AS project_name, j.recipe, j.phase,
                            NULL AS running_on,
                            s.meta AS snapshot_meta, j.origin_platform, j.spec, js.spec, j.queued_at
                     FROM jobs j
                     JOIN projects p ON p.id = j.project_id
                     JOIN snapshots s ON s.id = j.snapshot_id
                     LEFT JOIN job_specs js ON js.digest = j.spec_digest
                     WHERE j.phase = 'finished' AND j.cancel_requested = 0
                     ORDER BY j.seq DESC
                     LIMIT ?1",
                    params![remaining],
                    map_row,
                )?;
                rows.extend(finished);
            }
            Ok(rows)
        })
    }
}

pub(crate) fn queued_count(c: &Ctx<'_>) -> Result<u32> {
    let n = count(
        c.conn,
        "SELECT COUNT(*) FROM jobs WHERE phase IN ('capturing', 'queued')",
        params![],
    )?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

fn resolve_machine_os(c: &Ctx<'_>, wanted: &str) -> Result<Option<bella_core::platform::Os>> {
    let mut stmt = c.conn.prepare_cached(
        "SELECT inventory FROM machines
         WHERE id = ?1 OR name = ?1 OR LOWER(name) = LOWER(?1)
         ORDER BY CASE WHEN id = ?1 THEN 0 WHEN name = ?1 THEN 1 ELSE 2 END
         LIMIT 1",
    )?;
    let mut rows = stmt.query(params![wanted])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let inv: bella_core::machine::Inventory = json(row, 0)?;
    Ok(Some(inv.os.platform.os))
}

pub(crate) fn set_queue_reason(c: &Ctx<'_>, job: &JobId, reason: &QueueReason) -> Result<bool> {
    let changed = exec(
        c.conn,
        "UPDATE jobs SET queue_reason = ?1 WHERE id = ?2 AND phase = 'queued'",
        params![to_json(reason)?, job.as_str()],
    )?;
    Ok(changed == 1)
}

pub(crate) fn counts(c: &Ctx<'_>) -> Result<JobCounts> {
    let rows = all_rows(
        c.conn,
        "SELECT phase, COUNT(*) FROM jobs GROUP BY phase",
        params![],
        |row| Ok((enumeration::<JobPhase, _>(row, 0)?, uint32(row, 1)?)),
    )?;
    let mut counts = JobCounts::default();
    for (phase, n) in rows {
        match phase {
            JobPhase::Capturing | JobPhase::Queued => counts.queued += n,
            JobPhase::Offered => counts.offered += n,
            JobPhase::Preparing => counts.preparing += n,
            JobPhase::Executing => counts.executing += n,
            JobPhase::Collecting => counts.collecting += n,
            JobPhase::Cleaning => counts.cleaning += n,
            JobPhase::Quarantined => counts.quarantined += n,
            JobPhase::Finished => counts.finished += n,
        }
    }
    Ok(counts)
}

/// The reason in the attempt's latest `attempt.quarantined` event.
fn quarantine_reason(c: &Ctx<'_>, job: &JobId, attempt: &str) -> Result<Option<String>> {
    let data: Option<String> = opt_row(
        c.conn,
        "SELECT data FROM events
         WHERE job_id = ?1 AND entity = 'attempt' AND entity_id = ?2 AND kind = 'attempt.quarantined'
         ORDER BY seq DESC LIMIT 1",
        params![job.as_str(), attempt],
        |row| text(row, "data"),
    )?;
    Ok(data
        .and_then(|data| serde_json::from_str::<serde_json::Value>(&data).ok())
        .and_then(|data| {
            data.get("reason")
                .and_then(|r| r.as_str())
                .map(str::to_string)
        }))
}
