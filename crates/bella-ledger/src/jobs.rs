//! Jobs: idempotent submission, queries, and the job-level phase changes
//! the attempt transitions drive.

use crate::db::{
    Ctx, all_rows, clamp_int, count, enum_text, enumeration, exec, flag, id, json, ms, opt_id,
    opt_json, opt_row, opt_time, snapshot_id, text, time, to_json, uint, uint32,
};
use crate::events::emit;
use crate::identity::load_principal;
use crate::{JobCounts, Ledger, LedgerError, QueuedJob, Result, phase, projects};
use bella_core::api::{
    AttemptView, EntityKind, JobView, ListJobsQuery, StepView, SubmissionKind, SubmitJobRequest,
};
use bella_core::ids::{Digest, JobId, PrincipalId, ProjectId, SnapshotId};
use bella_core::job::{
    CleanupState, JobPhase, JobSpec, Outcome, Priority, QueueReason, RetryClass,
};
use rusqlite::{Row, params};
use serde_json::json;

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
    pub max_log_bytes: u64,
}

pub(crate) fn load_row(c: &Ctx<'_>, job: &JobId) -> Result<JobRow> {
    opt_row(
        c.conn,
        "SELECT id, project_id, snapshot_id, phase, outcome, cleanup, cancel_requested,
                generation, retry_class, max_attempts, max_log_bytes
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
                max_log_bytes: uint(row, "max_log_bytes")?,
            })
        },
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("job {job}")))
}

pub(crate) fn load_spec(c: &Ctx<'_>, job: &JobId) -> Result<JobSpec> {
    opt_row(
        c.conn,
        "SELECT spec FROM jobs WHERE id = ?1",
        params![job.as_str()],
        |row| json(row, 0),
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
    exec(
        c.conn,
        "UPDATE jobs SET phase = 'finished', outcome = ?1, cleanup = ?2, queue_reason = NULL
         WHERE id = ?3",
        params![to_json(outcome)?, enum_text(&cleanup)?, job.id.as_str()],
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
        "UPDATE jobs SET phase = 'queued', outcome = NULL, cleanup = 'not_started',
                queue_reason = ?1, environment_id = NULL,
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

const JOB_VIEW: &str = "SELECT j.id, j.project_id, p.name AS project_name, j.principal_id, \
     j.session, j.snapshot_id, j.recipe, j.priority, j.phase, j.outcome, j.cleanup, \
     j.cancel_requested, j.queue_reason, j.envelope, j.created_at, j.updated_at, \
     j.environment_id, j.last_event, j.spec, j.dependency_warnings \
     FROM jobs j JOIN projects p ON p.id = j.project_id";

fn view_from(row: &Row<'_>, with_spec: bool) -> Result<JobView> {
    let phase: JobPhase = enumeration(row, "phase")?;
    Ok(JobView {
        failure_help: None,
        submission: None,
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
        dependency_warnings: json(row, "dependency_warnings")?,
        envelope: json(row, "envelope")?,
        created_at: time(row, "created_at")?,
        updated_at: time(row, "updated_at")?,
        attempts: Vec::new(),
        environment_id: opt_id(row, "environment_id")?,
        last_event: uint(row, "last_event")?,
        spec: if with_spec {
            Some(json(row, "spec")?)
        } else {
            None
        },
    })
}

fn steps(c: &Ctx<'_>, attempt: &str) -> Result<Vec<StepView>> {
    all_rows(
        c.conn,
        "SELECT name, kind, state, exit_code, started_at, finished_at FROM attempt_steps
         WHERE attempt_id = ?1 ORDER BY position",
        params![attempt],
        |row| {
            Ok(StepView {
                name: text(row, "name")?,
                kind: enumeration(row, "kind")?,
                state: enumeration(row, "state")?,
                exit_code: row.get::<_, Option<i32>>("exit_code")?,
                started_at: opt_time(row, "started_at")?,
                finished_at: opt_time(row, "finished_at")?,
            })
        },
    )
}

fn attempt_views(c: &Ctx<'_>, job: &JobId) -> Result<Vec<AttemptView>> {
    let mut views = all_rows(
        c.conn,
        "SELECT a.id, a.generation, a.machine_id, m.name AS machine_name, a.phase, a.outcome,
                a.cleanup, a.uncertain, a.start_committed_at, a.reserved, a.usage, a.offered_at,
                a.started_at, a.exited_at, a.released_at
         FROM attempts a JOIN machines m ON m.id = a.machine_id
         WHERE a.job_id = ?1 ORDER BY a.generation",
        params![job.as_str()],
        |row| {
            Ok(AttemptView {
                id: id(row, "id")?,
                generation: uint32(row, "generation")?,
                machine_id: id(row, "machine_id")?,
                machine_name: text(row, "machine_name")?,
                phase: enumeration(row, "phase")?,
                outcome: opt_json(row, "outcome")?,
                cleanup: enumeration(row, "cleanup")?,
                uncertain: flag(row, "uncertain")?,
                start_committed: opt_time(row, "start_committed_at")?.is_some(),
                reserved: json(row, "reserved")?,
                usage: opt_json(row, "usage")?,
                offered_at: time(row, "offered_at")?,
                started_at: opt_time(row, "started_at")?,
                exited_at: opt_time(row, "exited_at")?,
                released_at: opt_time(row, "released_at")?,
                quarantine_reason: None,
                steps: Vec::new(),
            })
        },
    )?;
    for view in &mut views {
        view.steps = steps(c, view.id.as_str())?;
        if view.cleanup == CleanupState::Quarantined || view.phase == JobPhase::Quarantined {
            view.quarantine_reason = quarantine_reason(c, job, view.id.as_str())?;
        }
    }
    Ok(views)
}

pub(crate) fn view(c: &Ctx<'_>, job: &JobId, with_spec: bool) -> Result<JobView> {
    let mut view = opt_row(
        c.conn,
        &format!("{JOB_VIEW} WHERE j.id = ?1"),
        params![job.as_str()],
        |row| view_from(row, with_spec),
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("job {job}")))?;
    view.attempts = attempt_views(c, job)?;
    Ok(view)
}

/// Views of the jobs selected by a `WHERE ... ORDER BY ... LIMIT` tail.
pub(crate) fn views_where(
    c: &Ctx<'_>,
    tail: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<JobView>> {
    let mut views = all_rows(c.conn, &format!("{JOB_VIEW} {tail}"), params, |row| {
        view_from(row, false)
    })?;
    for view in &mut views {
        view.attempts = attempt_views(c, &view.id)?;
    }
    Ok(views)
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
) -> Result<JobView> {
    let submitter = load_principal(c, principal)?;
    if submitter.revoked_at.is_some() {
        return Err(LedgerError::Unauthorized(format!(
            "principal {principal} is revoked"
        )));
    }
    let receipt = |job: &JobId, kind| -> Result<JobView> {
        let mut value = view(c, job, false)?;
        value.submission = Some(kind);
        Ok(value)
    };
    // Reconnecting an MCP client changes its session label, not its build intent.
    // The original job retains the session that actually submitted it.
    let digest_request;
    let identity = if request.build.is_some() {
        digest_request = SubmitJobRequest {
            session: None,
            ..request.clone()
        };
        &digest_request
    } else {
        request
    };
    let request_digest = Digest::of_bytes(to_json(identity)?.as_bytes());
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
                return Err(LedgerError::IdempotencyMismatch {
                    key: key.to_string(),
                });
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
                                    AND a.cache_inventory=m.inventory AND m.connected=1
                                    AND m.retired_at IS NULL)
                        AND NOT EXISTS (SELECT 1 FROM jobs later WHERE later.project_id=j.project_id
                            AND later.principal_id=j.principal_id AND later.snapshot_id=j.snapshot_id
                            AND later.spec=j.spec AND later.origin_platform=j.origin_platform
                            AND later.phase='finished' AND later.finished_seq>j.finished_seq
                            AND later.outcome!=?4)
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

    let job = JobId::generate();
    exec(
        c.conn,
        "INSERT INTO jobs
             (id, project_id, principal_id, session_id, session, snapshot_id, origin_platform,
              recipe, priority, spec, envelope, retry_class, max_attempts, max_log_bytes, phase,
              cleanup, created_at, queued_at, updated_at, dependency_warnings, result_cache_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'queued',
                 'not_started', ?15, ?15, ?15, ?16, ?17)",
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
            to_json(spec)?,
            to_json(&spec.envelope)?,
            enum_text(&spec.retry_class)?,
            spec.max_attempts.max(1),
            clamp_int(spec.outputs.max_log_bytes),
            ms(c.now),
            to_json(&warnings)?,
            cache_key.as_ref().map(Digest::as_str),
        ],
    )?;
    bind_request_key(c, principal, idempotency_key, &request_digest, &job)?;
    emit(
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
    }
    receipt(&job, SubmissionKind::Created)
}

fn queued_from(row: &Row<'_>) -> Result<QueuedJob> {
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
        spec: json(row, "spec")?,
        created_at: time(row, "created_at")?,
        queued_at: time(row, "queued_at")?,
        started_attempts: uint32(row, "started_attempts")?,
        last_machine: opt_id(row, "last_machine")?,
    })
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
        self.write(|c| submit(c, principal, idempotency_key, request, warnings))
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
            result.failure_help = crate::logs::failure_help(c, &result);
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
            views_where(
                c,
                "WHERE (?1 IS NULL OR j.project_id = ?1)
                   AND (?2 IS NULL OR j.session_id = ?2)
                   AND (?3 IS NULL OR (j.phase != 'finished') = ?3)
                 AND (?5 IS NULL OR j.recipe = ?5)
                 ORDER BY j.seq DESC LIMIT ?4",
                params![
                    project.as_ref().map(ProjectId::as_str),
                    query.session.as_ref().map(|s| s.as_str()),
                    query.active,
                    limit,
                    query.recipe.as_deref()
                ],
            )
        })
    }

    /// Queued jobs in submission order, with what a scheduler needs to
    /// place them. At most `limit` jobs.
    pub fn queued_jobs(&self, limit: u32) -> Result<Vec<QueuedJob>> {
        self.read(|c| {
            all_rows(
                c.conn,
                "SELECT j.seq, j.id, j.project_id, p.name AS project_name, j.principal_id,
                        j.session, j.session_id, j.snapshot_id, s.meta AS snapshot_meta,
                        j.origin_platform, j.priority, j.spec, j.created_at, j.queued_at,
                        (SELECT COUNT(*) FROM attempts a
                          WHERE a.job_id = j.id AND a.start_committed_at IS NOT NULL)
                            AS started_attempts,
                        (SELECT a.machine_id FROM attempts a
                          WHERE a.job_id = j.id ORDER BY a.generation DESC LIMIT 1)
                            AS last_machine
                 FROM jobs j
                 JOIN projects p ON p.id = j.project_id
                 JOIN snapshots s ON s.id = j.snapshot_id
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
        self.read(counts)
    }

    /// Record why a queued job is waiting. Ignored, returning `false`, when
    /// the job is not queued. This is an explanation, not a transition: it
    /// writes no event.
    pub fn set_queue_reason(&self, job: &JobId, reason: &QueueReason) -> Result<bool> {
        self.write(|c| set_queue_reason(c, job, reason))
    }

    /// [`Ledger::set_queue_reason`] for many jobs in one transaction.
    /// Returns how many were updated.
    pub fn set_queue_reasons(&self, reasons: &[(JobId, QueueReason)]) -> Result<u32> {
        self.write(|c| {
            let mut updated = 0;
            for (job, reason) in reasons {
                if set_queue_reason(c, job, reason)? {
                    updated += 1;
                }
            }
            Ok(updated)
        })
    }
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
