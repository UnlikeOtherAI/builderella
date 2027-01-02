//! Building the scheduler's input from the ledger and the hub.

use crate::state::{Shared, lock};
use bella_core::UnixMillis;
use bella_core::api::{ActiveAttemptView, ProjectPolicy};
use bella_core::ids::{JobId, MachineId, ProjectId};
use bella_core::job::{JobPhase, JobSpec};
use bella_core::machine::{Inventory, MachineProfile};
use bella_core::platform::{CapabilityRequirement, CapabilityState, Os};
use bella_core::resources::ResourceVector;
use bella_ledger::{Ledger, LedgerError, MachineStatus};
use bella_scheduler::{FleetState, HeldAttempt, MachineState, ProjectState, QueuedJob};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// A capability a worker reports when its work volume tells names apart
/// that differ only by case. Without it the operating system's usual
/// default is assumed.
pub const CAP_CASE_SENSITIVE_FS: &str = "fs-case-sensitive";
/// A capability a worker reports when it can create symbolic links on its
/// work volume.
pub const CAP_SYMLINKS: &str = "fs-symlinks";

fn declared(inventory: &Inventory, name: &str) -> Option<bool> {
    inventory
        .capabilities
        .iter()
        .find(|capability| capability.name == name)
        .map(|capability| capability.state == CapabilityState::Installed)
}

/// Whether the machine's work volume is case sensitive. The inventory has
/// no field for it, so a declared capability decides and otherwise the
/// operating system's default does: only Linux is assumed case sensitive.
pub(crate) fn case_sensitive_fs(inventory: &Inventory) -> bool {
    declared(inventory, CAP_CASE_SENSITIVE_FS).unwrap_or(inventory.os.platform.os == Os::Linux)
}

/// Whether the worker can create symbolic links: declared, or assumed on
/// everything but Windows, where it depends on a privilege.
pub(crate) fn supports_symlinks(inventory: &Inventory) -> bool {
    declared(inventory, CAP_SYMLINKS).unwrap_or(inventory.os.platform.os != Os::Windows)
}

/// Of the attempts on a live fleet, 19 in 20 ended before this. What still
/// runs then may be a test server that is kept up for hours.
const LONG_RUNNING: Duration = Duration::from_secs(45 * 60);

/// Whether an attempt is likely to hold its reservation for much longer.
fn stays(attempt: &ActiveAttemptView, now: UnixMillis) -> bool {
    match attempt.phase {
        JobPhase::Quarantined => true,
        JobPhase::Executing => attempt
            .started_at
            .is_some_and(|started| now.since(started) >= LONG_RUNNING),
        _ => false,
    }
}

fn reservation_summary(
    reservations: &[bella_core::api::ExternalReservationView],
) -> Option<String> {
    if reservations.is_empty() {
        return None;
    }
    let parts: Vec<String> = reservations
        .iter()
        .take(2)
        .map(|r| {
            let share = r.share.summary();
            if r.reason.trim().is_empty() {
                format!("{share} by {}", r.owner_name)
            } else {
                format!("{share} — {}", r.reason.trim())
            }
        })
        .collect();
    let extra = reservations.len().saturating_sub(2);
    if extra > 0 {
        Some(format!("{}; +{extra} more", parts.join("; ")))
    } else {
        Some(parts.join("; "))
    }
}

/// The scheduler's view of one machine. A machine counts as connected and
/// reconciled only while the hub holds a connection for it that is past
/// `Welcome` and `Reconcile`.
fn machine_state(
    shared: &Shared,
    now: UnixMillis,
    adaptive: &crate::adaptive::AdaptiveTracker,
    status: MachineStatus,
    apply_cooldowns: bool,
) -> MachineState {
    let conn = shared.hub.ready(&status.view.id);
    let view = status.view;
    let on_lan = view.policy.profile != MachineProfile::EphemeralCloud
        && conn.as_ref().is_some_and(|conn| conn.peer_is_local());
    let logical_cpus = view.inventory.hardware.logical_cpus;
    let fallback_cpu = view.telemetry.as_ref().map(|t| t.cpu_used_milli);
    let live_cpu_used_milli = adaptive.live_cpu_used_milli(&view.id, fallback_cpu);
    let adaptive_cpu_scale_bps = adaptive.cpu_scale_bps(&view.id);
    let adaptive_memory_scale_bps = adaptive.memory_scale_bps(&view.id);
    let mut staying = ResourceVector::ZERO;
    for attempt in &view.attempts {
        if stays(attempt, now) {
            staying.add_assign_saturating(&attempt.reserved);
        }
    }
    let external_reservation_summary = reservation_summary(&view.external_reservations);
    let in_cooldown = apply_cooldowns && shared.is_machine_in_capacity_cooldown(&view.id, now);
    MachineState {
        platform: view.inventory.os.platform,
        os_version: view.inventory.os.os_version.clone(),
        case_sensitive_fs: case_sensitive_fs(&view.inventory),
        supports_symlinks: supports_symlinks(&view.inventory),
        capabilities: view.inventory.capabilities,
        managed_ceiling: view.managed_ceiling,
        effective_budget: view.effective_budget,
        allow_idle_entry: status.allow_idle_entry,
        reserved: view.reserved,
        staying,
        held_attempts: u32::try_from(view.attempts.len()).unwrap_or(u32::MAX),
        connected: view.connected && conn.is_some(),
        admitting: status.admitting && !in_cooldown,
        flags: view.flags,
        // Age since the controller last heard from the machine, on the
        // controller's clock: the two machines' clocks are never compared.
        telemetry_age_ms: view
            .telemetry
            .as_ref()
            .and(view.last_seen_at)
            .map(|seen| u64::try_from(now.since(seen).as_millis()).unwrap_or(u64::MAX)),
        reconciled: status.reconciled && conn.is_some(),
        on_lan,
        enforcement: view.enforcement,
        policy: view.policy,
        name: view.name,
        id: view.id,
        logical_cpus,
        live_cpu_used_milli,
        adaptive_cpu_scale_bps,
        adaptive_memory_scale_bps,
        external_reserved: view.external_reserved,
        external_exclusive: view.external_exclusive,
        external_reservation_summary,
    }
}

/// Everything one scheduling decision depends on, read from the ledger in a
/// single consistent snapshot.
#[allow(dead_code)]
pub(crate) fn fleet_state(shared: &Shared, ledger: &Ledger) -> Result<FleetState, LedgerError> {
    Ok(build_fleet_state(shared, ledger, Some(shared.tuning.max_queue_scan))?.0)
}

/// Everything one scheduling decision depends on, together with the set of
/// queued jobs that currently carry non-empty `dependency_warnings` in the
/// ledger so the dispatch loop clears stale warnings even on its first pass.
pub(crate) fn fleet_state_with_stored_warnings(
    shared: &Shared,
    ledger: &Ledger,
) -> Result<(FleetState, HashSet<JobId>), LedgerError> {
    build_fleet_state(shared, ledger, Some(shared.tuning.max_queue_scan))
}

/// Fleet state without loading the queue — for `POST /plan` and submission-time
/// dependency warnings, neither of which inspects queued jobs.
pub(crate) fn fleet_state_for_planning(
    shared: &Shared,
    ledger: &Ledger,
) -> Result<FleetState, LedgerError> {
    Ok(build_fleet_state(shared, ledger, None)?.0)
}

fn build_fleet_state(
    shared: &Shared,
    ledger: &Ledger,
    queue_limit: Option<u32>,
) -> Result<(FleetState, HashSet<JobId>), LedgerError> {
    let now = shared.now();
    let snapshot = ledger.scheduler_snapshot(queue_limit)?;

    let mut held = Vec::with_capacity(snapshot.held_attempts.len());
    let mut per_project: HashMap<ProjectId, (u32, ResourceVector)> = HashMap::new();
    for attempt in snapshot.held_attempts {
        let entry = per_project
            .entry(attempt.project_id.clone())
            .or_insert((0, ResourceVector::ZERO));
        entry.0 += 1;
        entry.1.add_assign_saturating(&attempt.reserved);
        held.push(HeldAttempt {
            project: attempt.project_id,
            session: attempt.session_id,
            priority: attempt.priority,
            reserved: attempt.reserved,
        });
    }

    let environments = snapshot.live_environments;
    let projects = snapshot
        .projects
        .into_iter()
        .map(|project| {
            let (held_attempts, reserved) = per_project
                .remove(&project.id)
                .unwrap_or((0, ResourceVector::ZERO));
            ProjectState {
                environments: environments.get(&project.id).copied().unwrap_or(0),
                held_attempts,
                reserved,
                id: project.id,
                name: project.name,
                policy: project.policy,
            }
        })
        .collect();

    let apply_cooldowns = queue_limit.is_some();
    let machines = {
        let adaptive = lock(&shared.adaptive);
        snapshot
            .machines
            .into_iter()
            .map(|status| machine_state(shared, now, &adaptive, status, apply_cooldowns))
            .collect()
    };

    let mut stored_warnings = HashSet::new();
    let queue = if snapshot.queued.is_empty() {
        Vec::new()
    } else {
        // Expire old setbacks and look up only the queued jobs without cloning the whole map.
        let mut per_job_rejections: HashMap<JobId, Vec<crate::state::Setback>> = HashMap::new();
        {
            let mut rejections = lock(&shared.rejections);
            rejections.retain(|_, machines| {
                machines.retain(|(_, until, _)| *until > now);
                !machines.is_empty()
            });
            if !rejections.is_empty() {
                for job in &snapshot.queued {
                    if let Some(list) = rejections.get(&job.job_id) {
                        per_job_rejections.insert(job.job_id.clone(), list.clone());
                    }
                }
            }
        }
        let queue: Vec<QueuedJob> = snapshot
            .queued
            .into_iter()
            .map(|job| {
                if job.has_dependency_warnings {
                    stored_warnings.insert(job.job_id.clone());
                }
                let recently_rejected_by =
                    per_job_rejections.remove(&job.job_id).unwrap_or_default();
                QueuedJob {
                    service_ms: Default::default(),
                    history: Default::default(),
                    recently_rejected_by,
                    id: job.job_id,
                    project: job.project_id,
                    session: job.session_id,
                    spec: canonical_spec(job.spec),
                    origin_platform: job.origin_platform,
                    queued_at: job.queued_at,
                    attempts_made: job.started_attempts,
                    snapshot_windows_incompatible: job.snapshot_meta.windows_incompatible.clone(),
                    snapshot_case_sensitive_only: job.snapshot_meta.case_sensitive_only,
                    snapshot_has_symlinks: job.snapshot_meta.has_symlinks,
                    has_unresolved_attempt: false,
                }
            })
            .collect();
        queue
    };

    Ok((
        FleetState {
            now,
            reconciling: shared.is_reconciling(),
            machines,
            queue,
            projects,
            held,
            config: shared.tuning.scheduler.clone(),
        },
        stored_warnings,
    ))
}

/// The job as the scheduler should see it: requirements under the names the
/// probe reports. Jobs stored before an alias was known (`python3`, say)
/// become placeable without being resubmitted.
fn canonical_spec(spec: Arc<JobSpec>) -> Arc<JobSpec> {
    if spec
        .compatibility
        .requires
        .iter()
        .all(CapabilityRequirement::is_canonical)
    {
        return spec;
    }
    let mut owned = JobSpec::clone(&spec);
    owned.compatibility.canonicalize();
    Arc::new(owned)
}

/// Machine display names by id, for views that name machines.
pub(crate) fn machine_names(state: &FleetState) -> BTreeMap<MachineId, String> {
    state
        .machines
        .iter()
        .map(|machine| (machine.id.clone(), machine.name.clone()))
        .collect()
}

/// A project that does not exist yet, as it will be when the first
/// snapshot or job creates it.
pub(crate) fn unborn_project(name: &str) -> ProjectState {
    ProjectState {
        id: ProjectId::derive(format!("unborn project {name}").as_bytes()),
        name: name.to_string(),
        policy: ProjectPolicy::default(),
        held_attempts: 0,
        reserved: ResourceVector::ZERO,
        environments: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::ids::AttemptId;
    use bella_core::machine::{Hardware, OsInfo};
    use bella_core::platform::{Arch, Capability, Platform};

    fn inventory(os: Os, capabilities: Vec<Capability>) -> Inventory {
        Inventory {
            revision: 1,
            hardware: Hardware {
                logical_cpus: 8,
                physical_cpus: None,
                cpu_model: String::new(),
                memory_bytes: 16 << 30,
                disks: Vec::new(),
                gpus: Vec::new(),
            },
            os: OsInfo {
                platform: Platform {
                    os,
                    arch: Arch::X86_64,
                },
                os_version: "1".into(),
                kernel: String::new(),
                hostname: "host".into(),
            },
            capabilities,
            executors: Vec::new(),
            worker_version: "0.1.0".into(),
        }
    }

    fn capability(name: &str, state: CapabilityState) -> Capability {
        Capability {
            name: name.into(),
            version: None,
            state,
            attributes: Default::default(),
        }
    }

    #[test]
    fn long_running_and_quarantined_attempts_stay() {
        let attempt = |phase, started_at| ActiveAttemptView {
            attempt_id: AttemptId::generate(),
            job_id: JobId::generate(),
            project_name: "app".into(),
            recipe: "serve".into(),
            phase,
            reserved: ResourceVector::ZERO,
            uncertain: false,
            started_at,
        };
        let started = Some(UnixMillis(1_000));
        let early = UnixMillis(1_000 + 44 * 60_000);
        let late = UnixMillis(1_000 + 45 * 60_000);
        assert!(!stays(&attempt(JobPhase::Executing, started), early));
        assert!(stays(&attempt(JobPhase::Executing, started), late));
        assert!(!stays(&attempt(JobPhase::Offered, None), late));
        // It ended and only its workspace is left to remove.
        assert!(!stays(&attempt(JobPhase::Cleaning, started), late));
        assert!(stays(&attempt(JobPhase::Quarantined, started), early));
    }

    #[test]
    fn filesystem_facts_default_by_operating_system() {
        assert!(case_sensitive_fs(&inventory(Os::Linux, vec![])));
        assert!(!case_sensitive_fs(&inventory(Os::Macos, vec![])));
        assert!(!case_sensitive_fs(&inventory(Os::Windows, vec![])));
        assert!(supports_symlinks(&inventory(Os::Macos, vec![])));
        assert!(!supports_symlinks(&inventory(Os::Windows, vec![])));
    }

    #[test]
    fn a_declared_capability_overrides_the_default() {
        let mac = inventory(
            Os::Macos,
            vec![capability(
                CAP_CASE_SENSITIVE_FS,
                CapabilityState::Installed,
            )],
        );
        assert!(case_sensitive_fs(&mac));
        let windows = inventory(
            Os::Windows,
            vec![capability(CAP_SYMLINKS, CapabilityState::Installed)],
        );
        assert!(supports_symlinks(&windows));
        let linux = inventory(
            Os::Linux,
            vec![capability(CAP_CASE_SENSITIVE_FS, CapabilityState::Missing)],
        );
        assert!(!case_sensitive_fs(&linux));
    }
}
