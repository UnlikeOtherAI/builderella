//! Jobs: plan, submit, list, read, wait, cancel, logs, artifacts, explain.

use super::snapshots::ensure_complete;
use super::{ApiJson, ApiPath, ApiQuery, parse_id, validate_project_name};
use crate::auth::{Developer, Viewer};
use crate::checks::resolve_machine_pin;
use crate::error::{ApiResult, Failure};
use crate::fleet::{fleet_state, fleet_state_for_planning, machine_names, unborn_project};
use crate::optimize;
use crate::state::App;
use crate::sweeps::send_cancel;
use crate::warnings;
use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use bella_core::ErrorCode;
use bella_core::api::{
    ArtifactView, ExplainResponse, FailureEvidence, IDEMPOTENCY_HEADER, JobView, ListJobsQuery,
    ListMessagesQuery, LogPage, LogQuery, Notice, PlacementOption, PlanRequest, PlanResponse,
    ProjectPolicy, ProjectView, SESSION_HEADER, SubmissionKind, SubmitJobRequest, WaitQuery,
    WaitResponse,
};
use bella_core::ids::{JobId, SessionId};
use bella_core::job::{
    CloudMode, JobPhase, JobSpec, Priority, QueueReason, QueueReasonCode, StepKind,
};
use bella_core::platform::PlacementChoice;
use bella_core::protocol::ControllerCommand;
use bella_core::store::ObjectStore;
use bella_ledger::{CancelOutcome, LedgerError};
use bella_scheduler::QueuedJob;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tracing::{info, warn};

/// Most steps one job may have.
const MAX_STEPS: usize = 256;

fn valid_step_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Reject a specification the fleet could not run as written. Recipes are
/// resolved and validated on the client; this is the same structural check
/// on the side that has to live with the result.
pub(crate) fn validate_spec(spec: &JobSpec) -> ApiResult<()> {
    let bad = |message: String| Err(Failure::bad_request(message));
    if spec.steps.is_empty() {
        return bad("a job needs at least one step".into());
    }
    if spec.steps.len() > MAX_STEPS {
        return bad(format!("a job has at most {MAX_STEPS} steps"));
    }
    if !spec.envelope.is_well_formed() {
        return bad("the resource envelope must satisfy initial <= peak <= maximum".into());
    }
    if spec.max_attempts == 0 {
        return bad("max_attempts counts the first attempt and must be at least 1".into());
    }
    if spec.timeout_secs == 0 {
        return bad("timeout_secs must be at least 1".into());
    }
    let mut names = BTreeSet::new();
    for step in &spec.steps {
        if !valid_step_name(&step.name) {
            return bad(format!(
                "step name `{}` must be 1 to 64 characters of a-z, 0-9, `_` and `-`",
                step.name.escape_default()
            ));
        }
        if !names.insert(step.name.as_str()) {
            return bad(format!("step `{}` is declared twice", step.name));
        }
    }
    let mut dependants: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut waiting: BTreeMap<&str, usize> = BTreeMap::new();
    for step in &spec.steps {
        let mut seen = BTreeSet::new();
        for dependency in &step.depends_on {
            if !names.contains(dependency.as_str()) {
                return bad(format!(
                    "step `{}` depends on `{}`, which is not a step of this job",
                    step.name,
                    dependency.escape_default()
                ));
            }
            if seen.insert(dependency.as_str()) {
                dependants
                    .entry(dependency.as_str())
                    .or_default()
                    .push(step.name.as_str());
            }
        }
        waiting.insert(step.name.as_str(), seen.len());
        if step.kind == StepKind::Service && step.readiness.is_none() {
            return bad(format!(
                "service step `{}` must declare how it becomes ready",
                step.name
            ));
        }
    }
    // Every step must be reachable in dependency order: no cycles.
    let mut ready: Vec<&str> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(name, _)| *name)
        .collect();
    let mut ordered = 0;
    while let Some(name) = ready.pop() {
        ordered += 1;
        for dependant in dependants.get(name).map(Vec::as_slice).unwrap_or_default() {
            if let Some(count) = waiting.get_mut(dependant) {
                *count -= 1;
                if *count == 0 {
                    ready.push(*dependant);
                }
            }
        }
    }
    if ordered != spec.steps.len() {
        return bad("the steps' dependencies form a cycle".into());
    }
    Ok(())
}

/// The more restrictive of what a job asks for and what its project allows.
/// `Hybrid` permits both manual and automatic cloud capacity; a mode a
/// project does not permit is dropped from the job.
pub(crate) fn cap_cloud(requested: CloudMode, allowed: CloudMode) -> CloudMode {
    let parts = |mode: CloudMode| match mode {
        CloudMode::ExistingOnly => (false, false),
        CloudMode::Manual => (true, false),
        CloudMode::AutoOverflow => (false, true),
        CloudMode::Hybrid => (true, true),
    };
    let ((manual_a, auto_a), (manual_b, auto_b)) = (parts(requested), parts(allowed));
    match (manual_a && manual_b, auto_a && auto_b) {
        (false, false) => CloudMode::ExistingOnly,
        (true, false) => CloudMode::Manual,
        (false, true) => CloudMode::AutoOverflow,
        (true, true) => CloudMode::Hybrid,
    }
}

/// Apply a project's limits to a submitted specification. A job can ask for
/// less than its project allows, never for more.
pub(crate) fn apply_project_policy(
    spec: &mut JobSpec,
    policy: &ProjectPolicy,
    project: &str,
) -> ApiResult<()> {
    if spec.priority == Priority::Urgent && !policy.allow_urgent {
        return Err(Failure::new(
            ErrorCode::PolicyDenied,
            format!("project `{project}` does not allow urgent jobs"),
        ));
    }
    if policy.source_lan_only {
        spec.source_lan_only = true;
    }
    spec.cloud = cap_cloud(spec.cloud, policy.cloud);
    Ok(())
}

fn existing_project(app: &App, name: &str) -> ApiResult<Option<ProjectView>> {
    match app.ledger.project_by_name(name) {
        Ok(project) => Ok(Some(project)),
        // The first job creates the project with the default policy.
        Err(LedgerError::NotFound(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// `POST /jobs`. With an `idempotency-key` header the same request returns
/// the same job.
pub(crate) async fn submit(
    State(app): State<App>,
    Developer(principal): Developer,
    headers: HeaderMap,
    ApiJson(mut request): ApiJson<SubmitJobRequest>,
) -> ApiResult<Json<JobView>> {
    let key = match headers.get(IDEMPOTENCY_HEADER) {
        None => None,
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| {
                    Failure::bad_request("the idempotency-key header must be visible ASCII")
                })?
                .to_string(),
        ),
    };
    validate_project_name(&request.project)?;
    validate_spec(&request.spec)?;
    // Held only while verifying snapshot completeness and committing the job,
    // so post-submit warning/hint queries never block garbage collection.
    let no_collection = app.gc_gate.read().await;
    let has_build_imports = request
        .build
        .as_ref()
        .is_some_and(|b| !b.imports.is_empty());
    let submitter = principal.id.clone();
    let thresholds = app.tuning.warnings;
    let (mut view, reason, spec) = app
        .blocking(move |app| {
            let existing = existing_project(app, &request.project)?;
            let policy = existing
                .as_ref()
                .map(|project| project.policy.clone())
                .unwrap_or_default();
            apply_project_policy(&mut request.spec, &policy, &request.project)?;
            ensure_complete(app, &request.snapshot_id)?;
            request.spec.compatibility.canonicalize();
            let mut state = fleet_state_for_planning(app, &app.ledger)?;
            resolve_machine_pin(&mut request.spec, &state.machines)?;
            let project = planned_project(&mut state, existing.as_ref(), &request.project);
            let mut job = planning_job(
                project.id,
                request.spec.clone(),
                request.origin_platform,
                state.now,
            );
            let meta = app.ledger.snapshot(&request.snapshot_id)?.meta;
            job.snapshot_windows_incompatible = meta.windows_incompatible;
            job.snapshot_case_sensitive_only = meta.case_sensitive_only;
            job.snapshot_has_symlinks = meta.has_symlinks;
            state.queue.push(job);
            crate::dispatch::apply_history(&app.ledger, &mut state);
            let job = state
                .queue
                .pop()
                .expect("planning job pushed before apply_history");
            let (dependencies, reason) = if request.spec.compatibility.requires.is_empty() {
                (Vec::new(), bella_scheduler::placement_reason(&state, &job))
            } else {
                bella_scheduler::dependency_warnings_and_placement_reason(&state, &job)
            };
            // Persist the initial queue reason in the same durable transaction
            // so `POST /jobs` pays 1 fsync instead of 2.
            let initial_reason = if has_build_imports {
                None
            } else {
                reason.as_ref()
            };
            let view = app.ledger.submit_with_warnings_and_reason(
                &submitter,
                key.as_deref(),
                &request,
                &dependencies,
                initial_reason,
            )?;
            Ok((view, reason, request.spec))
        })
        .await?;
    drop(no_collection);
    if has_build_imports {
        app.note_pending_build();
    }
    let view = app
        .blocking(move |app| {
            let now = app.now();
            view.warnings = warnings::for_job(&view, reason.as_ref(), now, &thresholds);
            if view.submission == Some(SubmissionKind::Created) {
                view.warnings.extend(app.ledger.repeated_failure(&view.id)?);
            }
            let queued = app.ledger.queued_warning_summaries()?;
            let machines = app.ledger.machine_views()?;
            let (fleet_warnings, _) =
                warnings::for_fleet_summaries(&queued, &machines, Some(&view.id), now, &thresholds);
            view.warnings.extend(fleet_warnings);
            optimize::annotate_job(&mut view, now);
            if spec.sizes_automatically()
                && view.current_attempt().is_none()
                && !matches!(
                    view.submission,
                    Some(
                        bella_core::api::SubmissionKind::ReusedSuccess
                            | bella_core::api::SubmissionKind::JoinedRunning
                    )
                )
                && let Ok(history) = app.ledger.utilization_history(&view.project_id, &spec)
            {
                optimize::annotate_submit_history(&mut view, &history);
            }
            let backlog_hints = optimize::queue_backlog_for_job(&queued, &view, now);
            view.optimization_hints.extend(backlog_hints);
            Ok(view)
        })
        .await?;
    match view.submission {
        Some(SubmissionKind::ReplayedRequest) => {}
        Some(SubmissionKind::ReusedSuccess) => app.events.touch(),
        _ => app.changed(),
    }
    info!(
        job_id = %view.id,
        project_id = %view.project_id,
        snapshot_id = %view.snapshot_id,
        principal_id = %principal.id,
        "job submitted"
    );
    Ok(Json(view))
}

/// `GET /jobs`.
pub(crate) async fn list(
    State(app): State<App>,
    _viewer: Viewer,
    ApiQuery(query): ApiQuery<ListJobsQuery>,
) -> ApiResult<Json<Vec<JobView>>> {
    let mut jobs = app.db(move |ledger| ledger.list_jobs(&query)).await?;
    let now = app.now();
    for job in &mut jobs {
        warnings::annotate(job, now, &app.tuning.warnings);
        optimize::annotate_job(job, now);
    }
    Ok(Json(jobs))
}

fn session_header(headers: &HeaderMap) -> Option<SessionId> {
    headers
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn mark_seen_sync(ledger: &bella_ledger::Ledger, session: Option<&SessionId>, job: &JobId) {
    let Some(session) = session else { return };
    if let Err(error) = ledger.result_seen(job, session) {
        warn!(%error, job_id = %job, "not recorded that the result was read");
    }
}

/// The session a request names was given the job's result, if it has one:
/// there is no need to send it a message about it.
async fn seen(app: &App, headers: &HeaderMap, job: &JobId) {
    let Some(session) = session_header(headers) else {
        return;
    };
    let id = job.clone();
    if let Err(error) = app
        .db(move |ledger| ledger.result_seen(&id, &session))
        .await
    {
        warn!(%error, job_id = %job, "not recorded that the result was read");
    }
}

/// `GET /jobs/{id}`, with the frozen specification.
pub(crate) async fn show(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
    headers: HeaderMap,
) -> ApiResult<Json<JobView>> {
    let id: JobId = parse_id(&id)?;
    let session = session_header(&headers);
    let mut job = app
        .db(move |ledger| {
            let job = ledger.job(&id)?;
            if job.outcome.is_some() {
                mark_seen_sync(ledger, session.as_ref(), &job.id);
            }
            Ok(job)
        })
        .await?;
    let now = app.now();
    warnings::annotate(&mut job, now, &app.tuning.warnings);
    optimize::annotate_job(&mut job, now);
    Ok(Json(job))
}

fn event_can_settle_job(kind: &str) -> bool {
    matches!(
        kind,
        "job.finished"
            | "job.quarantined"
            | "job.cancel_requested"
            | "attempt.exited"
            | "attempt.released"
            | "attempt.quarantined"
    )
}

/// `GET /jobs/{id}/wait`: hold the request until the job has an event newer
/// than `after_event`, or, without it, until its outcome is known. Held for
/// at most the configured maximum (60 s). A timeout cancels nothing.
pub(crate) async fn wait(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<WaitQuery>,
) -> ApiResult<Json<WaitResponse>> {
    let id: JobId = parse_id(&id)?;
    let limit = query
        .timeout_ms
        .map_or(app.tuning.max_wait, Duration::from_millis)
        .min(app.tuning.max_wait);
    let deadline = tokio::time::Instant::now() + limit;
    // Subscribed before the job is read, so no event falls between the two.
    let mut events = app.subscribe_events();
    loop {
        let wanted = id.clone();
        let mut job = app.db(move |ledger| ledger.job(&wanted)).await?;
        let now = app.now();
        warnings::annotate(&mut job, now, &app.tuning.warnings);
        optimize::annotate_job(&mut job, now);
        let done = match query.after_event {
            Some(after) => job.last_event > after,
            None => job.outcome.is_some() || job.phase.is_terminal(),
        };
        if done {
            if job.outcome.is_some() {
                seen(&app, &headers, &id).await;
            }
            return Ok(Json(WaitResponse {
                job,
                timed_out: false,
            }));
        }
        let wait_for_any_event = query.after_event.is_some();
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    return Ok(Json(WaitResponse { job, timed_out: true }));
                }
                () = app.shutdown.cancelled() => {
                    return Ok(Json(WaitResponse { job, timed_out: true }));
                }
                received = events.recv() => match received {
                    Ok(event)
                        if event.record.job_id.as_ref() == Some(&id)
                            && (wait_for_any_event || event_can_settle_job(&event.record.kind)) =>
                    {
                        break;
                    }
                    Ok(_) => {}
                    // Too far behind to know what was missed: look again.
                    Err(RecvError::Lagged(_)) => break,
                    Err(RecvError::Closed) => {
                        return Ok(Json(WaitResponse { job, timed_out: true }));
                    }
                },
            }
        }
    }
}

/// `POST /jobs/{id}/cancel`. A queued or merely offered job ends at once; a
/// job that may be running is asked to stop and ends when its worker proves
/// the cleanup.
pub(crate) async fn cancel(
    State(app): State<App>,
    Developer(principal): Developer,
    ApiPath(id): ApiPath,
) -> ApiResult<Json<JobView>> {
    cancel_checked(app, principal, parse_id(&id)?, None).await
}

pub(crate) async fn cancel_session(
    State(app): State<App>,
    Developer(principal): Developer,
    ApiPath(id): ApiPath,
    ApiJson(guard): ApiJson<bella_core::api::SessionCancellation>,
) -> ApiResult<Json<JobView>> {
    cancel_checked(app, principal, parse_id(&id)?, Some(guard)).await
}

/// `POST /jobs/{id}/unpin`: clear a queued job's `--machine` pin so the
/// scheduler can place it on any compatible worker.
pub(crate) async fn unpin(
    State(app): State<App>,
    Developer(principal): Developer,
    ApiPath(id): ApiPath,
    body: axum::body::Bytes,
) -> ApiResult<Json<JobView>> {
    let id: JobId = parse_id(&id)?;
    let request: bella_core::api::UnpinJobRequest = if body.is_empty() {
        Default::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| Failure::bad_request(format!("invalid json body: {error}")))?
    };
    let actor = principal.id.clone();
    let wanted = id.clone();
    let platform = request.platform;
    let mut job = app
        .db(move |ledger| ledger.unpin_job(&actor, &wanted, platform))
        .await?;
    app.changed();
    warnings::annotate(&mut job, app.now(), &app.tuning.warnings);
    info!(job_id = %id, changed_by = %principal.id, "job unpinned");
    Ok(Json(job))
}

/// `POST /queue/unpin`: clear every `--machine` pin on queued jobs
/// (administrators only).
pub(crate) async fn unpin_queue(
    State(app): State<App>,
    crate::auth::Admin(admin): crate::auth::Admin,
) -> ApiResult<Json<bella_core::api::UnpinQueueResponse>> {
    let actor = admin.id.clone();
    let mut unpinned = app
        .db(move |ledger| ledger.unpin_queued_jobs(&actor))
        .await?;
    if !unpinned.is_empty() {
        app.changed();
    }
    let now = app.now();
    for job in &mut unpinned {
        warnings::annotate(job, now, &app.tuning.warnings);
    }
    info!(count = unpinned.len(), changed_by = %admin.id, "queue unpinned");
    Ok(Json(bella_core::api::UnpinQueueResponse { unpinned }))
}

async fn cancel_checked(
    app: App,
    principal: bella_ledger::Principal,
    id: JobId,
    guard: Option<bella_core::api::SessionCancellation>,
) -> ApiResult<Json<JobView>> {
    let wanted = id.clone();
    let actor = principal.id.clone();
    let outcome = app
        .db(move |ledger| ledger.cancel_for_principal(&wanted, &actor, guard.as_ref()))
        .await?;
    let reason = "the job was cancelled";
    match &outcome {
        CancelOutcome::Cancelled {
            revoked: Some(target),
        } => {
            let revoke = ControllerCommand::Revoke {
                attempt: target.attempt.clone(),
                reason: reason.into(),
            };
            // A worker that is away drops the offer when it reconciles.
            let _ = app
                .hub
                .send(&target.machine_id, revoke, app.epoch, app.now());
        }
        CancelOutcome::Requested { target } => send_cancel(&app, target, reason).await,
        CancelOutcome::Cancelled { revoked: None }
        | CancelOutcome::AlreadyFinished
        | CancelOutcome::Detached => {}
    }
    app.changed();
    info!(job_id = %id, principal_id = %principal.id, ?outcome, "cancel requested");
    Ok(Json(app.db(move |ledger| ledger.job(&id)).await?))
}

/// `GET /jobs/{id}/logs`: one bounded page. The text is build output and is
/// passed through as data; nothing in it is interpreted.
pub(crate) async fn logs(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<LogQuery>,
) -> ApiResult<Json<LogPage>> {
    let id: JobId = parse_id(&id)?;
    let session = session_header(&headers);
    Ok(Json(
        app.db(move |ledger| {
            mark_seen_sync(ledger, session.as_ref(), &id);
            ledger.read_logs(&id, &query)
        })
        .await?,
    ))
}

/// `GET /jobs/{id}/evidence`: the lines of a failed job's output that look
/// like errors. Build output too, and passed through as data.
pub(crate) async fn evidence(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
    headers: HeaderMap,
) -> ApiResult<Json<FailureEvidence>> {
    let id: JobId = parse_id(&id)?;
    let session = session_header(&headers);
    Ok(Json(
        app.db(move |ledger| {
            mark_seen_sync(ledger, session.as_ref(), &id);
            ledger.failure_evidence(&id)
        })
        .await?,
    ))
}

/// `GET /messages`: what threads were or will be told about their jobs, and
/// what was noted for the owner (administrators only: it covers every
/// project).
pub(crate) async fn messages(
    State(app): State<App>,
    _admin: crate::auth::Admin,
    ApiQuery(query): ApiQuery<ListMessagesQuery>,
) -> ApiResult<Json<Vec<Notice>>> {
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    Ok(Json(app.db(move |ledger| ledger.notices(limit)).await?))
}

/// `GET /jobs/{id}/artifacts`: the current attempt's outputs whose objects
/// are actually stored. An artifact that was announced but whose object
/// never arrived is not listed, so a listed artifact can always be fetched.
pub(crate) async fn artifacts(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
) -> ApiResult<Json<Vec<ArtifactView>>> {
    let id: JobId = parse_id(&id)?;
    let published = app
        .blocking(move |app| {
            let mut published = Vec::new();
            for mut artifact in app.ledger.job_artifacts(&id)? {
                if let Some(size) = app.store.size(&artifact.digest)? {
                    artifact.size = size;
                    published.push(artifact);
                }
            }
            Ok(published)
        })
        .await?;
    Ok(Json(published))
}

fn suggestions(code: QueueReasonCode) -> Vec<String> {
    use QueueReasonCode as Code;
    let texts: &[&str] = match code {
        Code::Schedulable | Code::ControllerReconciling | Code::OfferRejected => &[],
        Code::WaitingForCapacity
        | Code::FairShare
        | Code::ReservedForOlderJob
        | Code::MachineConcurrencyLimit => &[
            "wait: compatible machines are busy and the job keeps its place",
            "lower the job's resource request or parallelism so it fits beside other work",
            "finish an environment that is holding capacity",
        ],
        Code::MachineTooSmall => &[
            "lower the job's resource request or parallelism",
            "ask an administrator to enroll or authorise a larger machine",
        ],
        Code::NoCompatibleMachine
        | Code::WrongPlatform
        | Code::MissingCapability
        | Code::PlacementConstraint => &[
            "enroll a machine with the required platform and tools",
            "relax the job's platform, pool or capability requirements",
        ],
        Code::ProjectConcurrencyLimit | Code::EnvironmentQuota => &[
            "wait for the project's running work, or finish one of its environments",
            "ask an administrator to raise the project's limit",
        ],
        Code::ProjectNotAllowed | Code::BuildsDisabled | Code::SourceLanOnly => {
            &["ask an administrator to allow this project on a suitable machine"]
        }
        Code::CloudManualOnly => &["ask an administrator to authorise cloud capacity for this job"],
        Code::ForegroundProtection
        | Code::MemoryPressure
        | Code::DiskLow
        | Code::StaleTelemetry
        | Code::MachineUnreachable
        | Code::MachinePaused
        | Code::MachineDraining
        | Code::OnBattery
        | Code::Overheated
        | Code::MachineUpgrading => &[
            "wait: the condition holding the machine back is temporary",
            "enroll or free another compatible machine",
        ],
        Code::ExternalReservation => &[
            "wait for the external reservation to expire or be released (`bella reserve list`)",
            "use another compatible machine, or release the external reservation when done",
        ],
        Code::PreviousAttemptUnresolved | Code::CleanupPending | Code::Quarantined => &[
            "wait for the earlier attempt's cleanup to be confirmed",
            "ask an administrator to resolve a quarantined attempt",
        ],
        Code::SnapshotUnavailable => &["upload and register the snapshot again"],
    };
    texts.iter().map(|text| (*text).to_string()).collect()
}

/// Why a job that is not waiting in the queue is where it is.
fn not_queued(job: &JobView) -> QueueReason {
    let place = job.current_attempt().map_or_else(String::new, |attempt| {
        format!(
            " (attempt {} on {})",
            attempt.generation, attempt.machine_name
        )
    });
    match job.phase {
        JobPhase::Finished => QueueReason::new(
            QueueReasonCode::Schedulable,
            "the job has finished and is not waiting for anything",
        ),
        JobPhase::Cleaning => QueueReason::new(
            QueueReasonCode::CleanupPending,
            format!("the job's processes are being stopped and cleaned up{place}"),
        ),
        JobPhase::Quarantined => QueueReason::new(
            QueueReasonCode::Quarantined,
            format!("cleanup could not be verified, so the capacity stays held{place}"),
        ),
        JobPhase::Offered => QueueReason::new(
            QueueReasonCode::Schedulable,
            format!("the job has been offered to a machine and is about to start{place}"),
        ),
        _ => QueueReason::new(
            QueueReasonCode::Schedulable,
            format!("the job is not queued: it is running{place}"),
        ),
    }
}

/// `GET /jobs/{id}/explain`: why the job is waiting, from a fresh
/// scheduling pass, with its position and what would help.
pub(crate) async fn explain(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
) -> ApiResult<Json<ExplainResponse>> {
    let id: JobId = parse_id(&id)?;
    let response = app
        .blocking(move |app| {
            let job = app.ledger.job(&id)?;
            if job.phase != JobPhase::Queued {
                return Ok(ExplainResponse {
                    reason: not_queued(&job),
                    job_id: job.id,
                    phase: job.phase,
                    position: None,
                    suggestions: Vec::new(),
                });
            }
            let mut state = fleet_state(app, &app.ledger)?;
            crate::dispatch::apply_history(&app.ledger, &mut state);
            let position = bella_scheduler::queue_position(&state, &id);
            let queued = app.ledger.queued_warning_summaries()?;
            let backlog_hints = optimize::queue_backlog_for_job(&queued, &job, app.now());
            let reason = bella_scheduler::explain(&state, &id)
                .or(job.queue_reason)
                .unwrap_or_else(|| {
                    QueueReason::new(
                        QueueReasonCode::WaitingForCapacity,
                        "the job is queued behind more jobs than one scheduling pass considers",
                    )
                });
            let mut sug = suggestions(reason.code);
            sug.extend(unpin_suggestion(&app.ledger, &state, &id)?);
            for hint in backlog_hints {
                sug.push(hint.line());
            }
            Ok(ExplainResponse {
                suggestions: sug,
                reason,
                job_id: job.id,
                phase: job.phase,
                position,
            })
        })
        .await?;
    Ok(Json(response))
}

fn unpin_suggestion(
    ledger: &bella_ledger::Ledger,
    state: &bella_scheduler::FleetState,
    id: &JobId,
) -> Result<Option<String>, LedgerError> {
    let Some(queued) = state.queue.iter().find(|job| job.id == *id) else {
        return Ok(None);
    };
    let PlacementChoice::Machine { machine } = &queued.spec.placement else {
        return Ok(None);
    };
    let Some(placement) = ledger.default_unpinned_placement(&queued.spec)? else {
        return Ok(None);
    };
    let mut unpinned = queued.clone();
    Arc::make_mut(&mut unpinned.spec).placement = placement;
    let pinned = state
        .machines
        .iter()
        .find(|candidate| candidate.id.as_str() == machine)
        .or_else(|| {
            state
                .machines
                .iter()
                .find(|candidate| candidate.name == *machine)
        })
        .map(|candidate| &candidate.id);
    let mut temporarily_blocked = false;
    for (machine_id, verdict) in bella_scheduler::evaluate(state, &unpinned) {
        if pinned == Some(&machine_id) {
            continue;
        }
        match verdict {
            Ok(()) => {
                return Ok(Some(
                    "Another worker can fit this job. Consider removing the pin if the work can run on another host.".into(),
                ));
            }
            Err(blocker) => temporarily_blocked |= !blocker.permanent,
        }
    }
    Ok(Some(if temporarily_blocked {
        "Removing the pin would add workers that are temporarily unavailable.".into()
    } else {
        "Removing the pin would leave this job without another compatible worker.".into()
    }))
}

fn planned_project(
    state: &mut bella_scheduler::FleetState,
    existing: Option<&ProjectView>,
    project: &str,
) -> bella_scheduler::ProjectState {
    let known = existing
        .and_then(|resolved| {
            state
                .projects
                .iter()
                .find(|candidate| candidate.id == resolved.id)
        })
        .or_else(|| {
            state
                .projects
                .iter()
                .find(|candidate| candidate.name == project)
        })
        .or_else(|| {
            state
                .projects
                .iter()
                .find(|candidate| candidate.name.eq_ignore_ascii_case(project))
        })
        .cloned();
    match known {
        Some(project) => project,
        None => {
            let project = unborn_project(project);
            state.projects.push(project.clone());
            project
        }
    }
}

fn planning_job(
    project: bella_core::ProjectId,
    spec: JobSpec,
    origin_platform: bella_core::platform::Platform,
    now: bella_core::UnixMillis,
) -> QueuedJob {
    QueuedJob {
        service_ms: Default::default(),
        history: Default::default(),
        id: JobId::generate(),
        project,
        session: None,
        spec: Arc::new(spec),
        origin_platform,
        queued_at: now,
        attempts_made: 0,
        snapshot_windows_incompatible: None,
        snapshot_case_sensitive_only: false,
        snapshot_has_symlinks: false,
        has_unresolved_attempt: false,
        recently_rejected_by: Vec::new(),
    }
}

/// `POST /plan`: where a job could run, without submitting it.
pub(crate) async fn plan(
    State(app): State<App>,
    _viewer: Viewer,
    ApiJson(request): ApiJson<PlanRequest>,
) -> ApiResult<Json<PlanResponse>> {
    validate_project_name(&request.project)?;
    let response = app
        .blocking(move |app| {
            let PlanRequest {
                project,
                mut spec,
                origin_platform,
            } = request;
            let mut issues = Vec::new();
            if let Err(invalid) = validate_spec(&spec) {
                issues.push(invalid.message().to_string());
            }
            spec.compatibility.canonicalize();
            let mut state = fleet_state_for_planning(app, &app.ledger)?;
            if let Err(unknown) = resolve_machine_pin(&mut spec, &state.machines) {
                issues.push(unknown.message().to_string());
            }
            let existing = existing_project(app, &project)?;
            let project = planned_project(&mut state, existing.as_ref(), &project);
            if let Err(denied) = apply_project_policy(&mut spec, &project.policy, &project.name) {
                issues.push(denied.message().to_string());
            }
            let job = planning_job(project.id, spec, origin_platform, state.now);
            let names = machine_names(&state);
            let placements: Vec<PlacementOption> = bella_scheduler::evaluate(&state, &job)
                .into_iter()
                .map(|(machine_id, verdict)| PlacementOption {
                    machine_name: names.get(&machine_id).cloned().unwrap_or_default(),
                    machine_id,
                    eligible_now: verdict.is_ok(),
                    blocker: verdict.err(),
                })
                .collect();
            let feasible = placements.iter().any(|placement| {
                placement.eligible_now
                    || placement
                        .blocker
                        .as_ref()
                        .is_some_and(|blocker| !blocker.permanent)
            });
            if placements.is_empty() {
                issues.push("no machine is enrolled in this fleet".to_string());
            }
            if let Some(reason) = bella_scheduler::job_blocker(&state, &job) {
                issues.push(reason.message);
            }
            let profile=app.ledger.execution_profile(&job.project,&job.spec,origin_platform).unwrap_or_default();
            let mut advice=profile.advice;
            if job.spec.sizes_automatically()
                && let Ok(history) = app.ledger.utilization_history(&job.project, &job.spec)
            {
                for hint in optimize::submit_history_hints(
                    &job.spec.recipe,
                    &job.spec.envelope.peak,
                    &history,
                ) {
                    advice.push(hint.line());
                }
            }
            for option in placements.iter().filter(|p|p.eligible_now) {
                if let Some(ms)=profile.service_ms.get(&option.machine_id){
                    advice.push(format!("{} estimated {} ms from offer through cleanup, including setup and transfer.",option.machine_name,ms));
                }
            }
            Ok(PlanResponse {
                advice,
                feasible,
                placements,
                issues,
            })
        })
        .await?;
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::Digest;
    use bella_core::job::{CommandSpec, Readiness, ReadinessProbe, StepSpec};
    use bella_core::resources::{ResourceEnvelope, ResourceVector};

    fn step(name: &str, depends_on: &[&str]) -> StepSpec {
        StepSpec {
            name: name.into(),
            kind: StepKind::Task,
            command: CommandSpec::Argv {
                argv: vec!["true".into()],
            },
            cwd: None,
            env: Default::default(),
            depends_on: depends_on.iter().map(|s| (*s).to_string()).collect(),
            readiness: None,
            timeout_secs: None,
            no_output_timeout_secs: None,
            resources: None,
            ports: Vec::new(),
        }
    }

    fn spec(steps: Vec<StepSpec>) -> JobSpec {
        JobSpec {
            recipe: "build".into(),
            recipe_digest: Digest::of_bytes(b"recipe"),
            steps,
            envelope: ResourceEnvelope::fixed(ResourceVector::new(1000, 1 << 30, 0)),
            compatibility: Default::default(),
            placement: Default::default(),
            priority: Default::default(),
            retry_class: Default::default(),
            max_attempts: 1,
            timeout_secs: 60,
            cleanup_timeout_secs: 60,
            no_output_timeout_secs: None,
            cloud: Default::default(),
            source_lan_only: false,
            outputs: Default::default(),
            environment: None,
            env: Default::default(),
            caches: Vec::new(),
            auto_size: true,
            disconnected_continuation_secs: 0,
            parallelism: None,
        }
    }

    #[test]
    fn well_formed_specs_pass() {
        let ok = spec(vec![
            step("build", &[]),
            step("test", &["build"]),
            step("lint", &["build", "build"]),
        ]);
        assert!(validate_spec(&ok).is_ok());
    }

    #[test]
    fn malformed_specs_are_rejected() {
        let mut envelope = spec(vec![step("build", &[])]);
        envelope.envelope.initial = ResourceVector::new(9000, 1 << 30, 0);
        let mut service = step("db", &[]);
        service.kind = StepKind::Service;
        let mut ready_service = service.clone();
        ready_service.readiness = Some(Readiness {
            probe: ReadinessProbe::Tcp { port: 5432 },
            timeout_secs: 5,
            interval_ms: 100,
        });
        assert!(validate_spec(&spec(vec![ready_service])).is_ok());
        let mut zero_timeout = spec(vec![step("build", &[])]);
        zero_timeout.timeout_secs = 0;
        let cases = [
            spec(vec![]),
            envelope,
            spec(vec![step("Build", &[])]),
            spec(vec![step("a", &[]), step("a", &[])]),
            spec(vec![step("a", &["missing"])]),
            spec(vec![step("a", &["b"]), step("b", &["a"])]),
            spec(vec![step("a", &["a"])]),
            spec(vec![service]),
            zero_timeout,
        ];
        for (index, case) in cases.iter().enumerate() {
            let failure = validate_spec(case).expect_err(&format!("case {index}"));
            assert_eq!(failure.code(), ErrorCode::BadRequest, "case {index}");
        }
    }

    #[test]
    fn cloud_mode_is_capped_by_the_project() {
        use CloudMode::*;
        assert_eq!(cap_cloud(Hybrid, ExistingOnly), ExistingOnly);
        assert_eq!(cap_cloud(Hybrid, Manual), Manual);
        assert_eq!(cap_cloud(Hybrid, AutoOverflow), AutoOverflow);
        assert_eq!(cap_cloud(Hybrid, Hybrid), Hybrid);
        assert_eq!(cap_cloud(AutoOverflow, Manual), ExistingOnly);
        assert_eq!(cap_cloud(Manual, Hybrid), Manual);
        assert_eq!(cap_cloud(ExistingOnly, Hybrid), ExistingOnly);
    }

    #[test]
    fn project_policy_limits_a_submitted_spec() {
        let policy = ProjectPolicy {
            source_lan_only: true,
            cloud: CloudMode::Manual,
            ..ProjectPolicy::default()
        };
        let mut job = spec(vec![step("build", &[])]);
        job.cloud = CloudMode::Hybrid;
        apply_project_policy(&mut job, &policy, "app").unwrap();
        assert!(job.source_lan_only);
        assert_eq!(job.cloud, CloudMode::Manual);

        job.priority = Priority::Urgent;
        let denied = apply_project_policy(&mut job, &policy, "app").unwrap_err();
        assert_eq!(denied.code(), ErrorCode::PolicyDenied);
        let urgent = ProjectPolicy {
            allow_urgent: true,
            ..policy
        };
        assert!(apply_project_policy(&mut job, &urgent, "app").is_ok());
    }
}
