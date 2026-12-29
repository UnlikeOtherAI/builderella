//! Fleet overview, machines and the queue.

use super::{ApiJson, ApiPath, CONTROLLER_VERSION, parse_id};
use crate::auth::{Admin, Viewer};
use crate::error::{ApiResult, Failure};
use crate::optimize;
use crate::state::App;
use crate::warnings;
use axum::Json;
use axum::extract::State;
use bella_core::api::{
    CompatibilityCell, CompatibilityMachine, FleetCompatibility, FleetOverview, JobCompatibility,
    MachineView, QueueView, UpdateMachineRequest,
};
use bella_core::ids::MachineId;
use bella_core::machine::{AvailabilityFlag, MachinePolicy};
use bella_core::protocol::ControllerCommand;
use bella_ledger::PolicyEditOptions;
use tracing::info;

/// Current job diagnostics, without reading build logs or changing an attempt.
pub(crate) async fn reports(
    State(app): State<App>,
    _viewer: Viewer,
) -> ApiResult<Json<bella_core::api::FleetReports>> {
    Ok(Json(app.db(|ledger| ledger.reports()).await?))
}

/// `GET /fleet`.
pub(crate) async fn overview(
    State(app): State<App>,
    _viewer: Viewer,
) -> ApiResult<Json<FleetOverview>> {
    let reconciling = app.is_reconciling();
    let now = app.now();
    let thresholds = app.tuning.warnings;
    let mut overview = app
        .db(move |ledger| {
            let mut overview = ledger.fleet_overview(CONTROLLER_VERSION, reconciling)?;
            let queued = ledger.queued_warning_summaries()?;
            let (fleet_warnings, backlog_hints) =
                warnings::for_fleet_summaries(&queued, &overview.machines, None, now, &thresholds);
            overview.warnings = fleet_warnings;
            overview.optimization_hints = backlog_hints;
            Ok(overview)
        })
        .await?;
    for machine in &mut overview.machines {
        app.attach_adaptive(machine);
    }
    Ok(Json(overview))
}

/// `GET /machines/{id}`.
pub(crate) async fn machine(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
) -> ApiResult<Json<MachineView>> {
    let id: MachineId = parse_id(&id)?;
    let mut view = app.db(move |ledger| ledger.machine_view(&id)).await?;
    app.attach_adaptive(&mut view);
    Ok(Json(view))
}

fn validate_policy(policy: &MachinePolicy) -> ApiResult<()> {
    let percentages = [
        ("foreground_cpu_percent", policy.foreground_cpu_percent),
        (
            "foreground_memory_percent",
            policy.foreground_memory_percent,
        ),
        ("disk_free_floor_percent", policy.disk_free_floor_percent),
        (
            "min_battery_percent",
            policy.min_battery_percent.unwrap_or(0),
        ),
    ];
    for (field, value) in percentages {
        if value > 100 {
            return Err(Failure::bad_request(format!(
                "{field} is a percentage and cannot exceed 100"
            )));
        }
    }
    if policy.max_concurrent_attempts == Some(0) {
        return Err(Failure::bad_request(
            "max_concurrent_attempts of 0 would accept nothing; set accept_builds to false instead",
        ));
    }
    for rule in &policy.dedicated_to {
        if !rule.is_valid() {
            return Err(Failure::bad_request(format!(
                "invalid dedication rule `{rule}`"
            )));
        }
    }
    for (name, &count) in &policy.tokens {
        if !bella_core::resources::is_valid_token_name(name) {
            return Err(Failure::bad_request(format!(
                "invalid token name `{name}`: use lowercase letters, digits, `-`, `_`, `.` and `:`"
            )));
        }
        if count == 0 {
            return Err(Failure::bad_request(format!(
                "token `{name}` must have a count of at least 1"
            )));
        }
    }
    for rule in &policy.prefer_workloads {
        if let Err(msg) = rule.validate_preference() {
            return Err(Failure::bad_request(msg));
        }
    }
    Ok(())
}

/// `PATCH /machines/{id}`: rename, replace the policy, drain or retire.
/// Administrators only. The fields are applied in that order, each in its
/// own ledger transaction; an error stops at the field that failed and
/// leaves the earlier ones applied.
pub(crate) async fn update_machine(
    State(app): State<App>,
    Admin(admin): Admin,
    ApiPath(id): ApiPath,
    ApiJson(request): ApiJson<UpdateMachineRequest>,
) -> ApiResult<Json<MachineView>> {
    let id: MachineId = parse_id(&id)?;
    let UpdateMachineRequest {
        change_physical_host,
        change_dedicated_to,
        change_prefer_workloads,
        name,
        policy,
        drain,
        retire,
    } = request;
    if let Some(name) = &name
        && (name.trim().is_empty()
            || name.chars().count() > 128
            || name.chars().any(char::is_control))
    {
        return Err(Failure::bad_request(
            "a machine's name has 1 to 128 characters and no control characters",
        ));
    }
    if let Some(policy) = &policy {
        validate_policy(policy)?;
    }
    let retire = retire == Some(true);

    let (machine, actor) = (id.clone(), admin.id.clone());
    let (view, new_policy) = app
        .db(move |ledger| {
            // Refuse an unknown machine before changing anything.
            ledger.machine_view(&machine)?;
            if let Some(name) = name {
                ledger.rename_machine(&machine, name.trim())?;
            }
            let new_policy = match policy {
                Some(policy) => Some(ledger.update_machine_policy_with_options(
                    &actor,
                    &machine,
                    &policy,
                    PolicyEditOptions {
                        change_physical_host: change_physical_host == Some(true),
                        change_dedicated_to: change_dedicated_to == Some(true),
                        change_prefer_workloads: change_prefer_workloads == Some(true),
                    },
                )?),
                None => None,
            };
            if let Some(drain) = drain {
                ledger.set_machine_condition(&machine, AvailabilityFlag::Draining, drain)?;
            }
            if retire {
                ledger.retire_machine(&machine)?;
            }
            Ok((ledger.machine_view(&machine)?, new_policy))
        })
        .await?;

    // The ledger is what scheduling obeys; the commands only let the worker
    // follow sooner than its next reconnect.
    let now = app.now();
    if let Some(policy) = new_policy {
        let _ = app.hub.send(
            &id,
            ControllerCommand::UpdatePolicy { policy },
            app.epoch,
            now,
        );
    }
    if let Some(draining) = drain {
        let _ = app.hub.send(
            &id,
            ControllerCommand::SetDrain { draining },
            app.epoch,
            now,
        );
    }
    if retire {
        app.hub
            .close(&id, "the machine was retired by an administrator");
    }
    app.changed();
    info!(
        machine_id = %id,
        changed_by = %admin.id,
        policy_revision = view.policy.revision,
        drain = ?drain,
        retire,
        "machine updated"
    );
    let mut view = view;
    app.attach_adaptive(&mut view);
    Ok(Json(view))
}

/// `GET /queue`.
pub(crate) async fn queue(State(app): State<App>, _viewer: Viewer) -> ApiResult<Json<QueueView>> {
    let (mut view, summaries) = app
        .db(|ledger| ledger.queue_view_with_warning_summaries())
        .await?;
    let now = app.now();
    for entry in &mut view.entries {
        warnings::annotate(&mut entry.job, now, &app.tuning.warnings);
        optimize::annotate_job(&mut entry.job, now);
    }
    let (backlog_hints, _) = optimize::queue_backlog_items(&summaries, now);
    view.optimization_hints = backlog_hints;
    Ok(Json(view))
}

/// `GET /fleet/compatibility`: deterministic scheduler evaluation of active
/// and recent jobs across every enrolled machine.
pub(crate) async fn compatibility(
    State(app): State<App>,
    _viewer: Viewer,
) -> ApiResult<Json<FleetCompatibility>> {
    let shared = app.clone();
    let matrix = app
        .db(move |ledger| {
            let state = crate::fleet::fleet_state_for_planning(&shared, ledger)?;
            let rows = ledger.job_evaluation_rows(30)?;
            let mut machines: Vec<CompatibilityMachine> = state
                .machines
                .iter()
                .map(|m| CompatibilityMachine {
                    id: m.id.clone(),
                    name: m.name.clone(),
                    platform: m.platform,
                    os_version: m.os_version.clone(),
                    connected: m.connected,
                    managed_ceiling: m.managed_ceiling.clone(),
                    dedicated_to: m.policy.dedicated_to.clone(),
                    prefer_workloads: m.policy.prefer_workloads.clone(),
                })
                .collect();
            machines.sort_by(|a, b| a.id.cmp(&b.id));

            let mut queued_jobs = Vec::with_capacity(rows.len());
            let mut row_meta = Vec::with_capacity(rows.len());
            for row in rows {
                let mut spec = row.spec;
                spec.compatibility.canonicalize();
                let placement = spec.placement.clone();
                let peak = spec.envelope.peak.clone();
                queued_jobs.push(bella_scheduler::QueuedJob {
                    id: row.id.clone(),
                    project: row.project_id,
                    session: None,
                    origin_platform: row.origin_platform,
                    snapshot_windows_incompatible: row.snapshot_meta.windows_incompatible,
                    snapshot_case_sensitive_only: row.snapshot_meta.case_sensitive_only,
                    snapshot_has_symlinks: row.snapshot_meta.has_symlinks,
                    spec: std::sync::Arc::new(spec),
                    queued_at: row.queued_at,
                    attempts_made: 0,
                    service_ms: Default::default(),
                    history: Default::default(),
                    has_unresolved_attempt: false,
                    recently_rejected_by: Vec::new(),
                });
                row_meta.push((
                    row.id,
                    row.project_name,
                    row.recipe,
                    row.phase,
                    row.running_on,
                    placement,
                    peak,
                ));
            }
            let evaluations = bella_scheduler::evaluate_batch(&state, &queued_jobs);
            let jobs = row_meta
                .into_iter()
                .zip(evaluations)
                .map(
                    |((job_id, project, recipe, phase, running_on, placement, peak), verdicts)| {
                        let cells = verdicts
                            .into_iter()
                            .map(|(machine_id, verdict)| match verdict {
                                Ok(()) => CompatibilityCell {
                                    machine_id,
                                    eligible_now: true,
                                    blocker: None,
                                },
                                Err(blocker) => CompatibilityCell {
                                    machine_id,
                                    eligible_now: false,
                                    blocker: Some(blocker),
                                },
                            })
                            .collect();
                        JobCompatibility {
                            job_id,
                            project,
                            recipe,
                            phase,
                            running_on,
                            placement,
                            peak,
                            cells,
                        }
                    },
                )
                .collect();
            Ok(FleetCompatibility { machines, jobs })
        })
        .await?;
    Ok(Json(matrix))
}
