//! Warnings: what stops queued work from making progress, derived from the
//! views the controller already keeps. Nothing here is stored; a warning
//! goes away as soon as its cause does.
//!
//! Job warnings come from the job's queue reason, which the dispatcher
//! rewrites on every scheduling pass, and its age. Fleet warnings group the
//! queued jobs' warnings and add machines that have been out of contact.

use bella_core::UnixMillis;
use bella_core::api::{JobView, MachineView, Warning, WarningCode, WarningScope};
use bella_core::ids::JobId;
use bella_core::job::{JobPhase, QueueReason, QueueReasonCode as Code};
use bella_core::machine::{AvailabilityFlag, MachineLifecycle, MachineProfile};
use bella_core::platform::CapabilityState;
use bella_ledger::QueuedWarningSummary;
use std::time::Duration;

/// When waiting turns into a warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarningThresholds {
    /// A queued job that has waited this long is reported.
    pub queued: Duration,
    /// A machine out of contact this long is reported.
    pub offline: Duration,
}

impl Default for WarningThresholds {
    fn default() -> Self {
        Self {
            queued: Duration::from_secs(30 * 60),
            offline: Duration::from_secs(10 * 60),
        }
    }
}

/// Most jobs or machines a fleet warning names in its message; its `jobs`
/// and `machines` fields list them all.
const NAMED: usize = 5;

/// `45 s`, `14 min`, `2 h 5 min`, `3 d 4 h`.
pub(crate) fn duration(span: Duration) -> String {
    let secs = span.as_secs();
    let (mins, hours, days) = (secs / 60, secs / 3600, secs / 86_400);
    if secs < 60 {
        format!("{secs} s")
    } else if mins < 60 {
        format!("{mins} min")
    } else if hours < 24 {
        match mins % 60 {
            0 => format!("{hours} h"),
            rest => format!("{hours} h {rest} min"),
        }
    } else {
        match hours % 24 {
            0 => format!("{days} d"),
            rest => format!("{days} d {rest} h"),
        }
    }
}

fn job_warning(code: WarningCode, message: String, fix: String, since: UnixMillis) -> Warning {
    Warning {
        scope: WarningScope::Job,
        code,
        message,
        fix: Some(fix),
        jobs: Vec::new(),
        machines: Vec::new(),
        since: Some(since),
    }
}

/// What a job that can never run needs, read from the most telling machine
/// blocker: platform mismatches are what keeps most machines out of most
/// jobs, so another reason is preferred when there is one.
pub(crate) fn never_runnable_fix(reason: &QueueReason, job: &JobId) -> String {
    let telling = reason
        .blockers
        .iter()
        .find(|b| b.permanent && b.code != Code::WrongPlatform)
        .or_else(|| reason.blockers.first());
    let resubmit = format!("resubmit the corrected job, then cancel {job}");
    let Some(blocker) = telling else {
        return "enroll a machine that can run it; the job then starts by itself".into();
    };
    match blocker.code {
        Code::MissingCapability if blocker.message.contains("reports a capability named") => {
            format!(
                "correct the requirement's name in `requires` (the message names the closest \
                 one a machine reports), {resubmit}"
            )
        }
        Code::MissingCapability => format!(
            "install what {} lacks ({}) and restart its worker so it is probed again, or \
             relax the requirement and {resubmit}",
            blocker.machine, blocker.message
        ),
        Code::PlacementConstraint if blocker.message.contains("dedicated to") => format!(
            "{} is dedicated ({}); pass `--platform any --require` for portable work, or declare \
             the matching platform, target, capability or pool, and {resubmit}",
            blocker.machine, blocker.message
        ),
        Code::PlacementConstraint => format!(
            "choose a machine, pool or platform the fleet has (`bella fleet` or list_fleet \
             lists them), {resubmit}"
        ),
        Code::WrongPlatform => format!(
            "widen the recipe's `hosts` to a platform the fleet has, or enroll a machine for \
             it; {resubmit}"
        ),
        Code::MachineTooSmall => format!("lower the job's cpu or memory request, {resubmit}"),
        Code::SourceLanOnly => {
            "connect a machine on the local network that can run it; the job then starts by itself"
                .into()
        }
        Code::ProjectNotAllowed | Code::BuildsDisabled => {
            "ask an administrator to allow this project on a machine that can run it; the job \
             then starts by itself"
                .into()
        }
        _ => format!(
            "read every machine's blocker with `bella explain {job}` (explain_queue over MCP), \
             then {resubmit}"
        ),
    }
}

/// The machines whose being out of contact is all that holds the job back.
fn only_offline(reason: &QueueReason) -> Option<Vec<String>> {
    let mut offline = Vec::new();
    for blocker in reason.blockers.iter().filter(|b| !b.permanent) {
        if !matches!(
            blocker.code,
            Code::MachineUnreachable | Code::StaleTelemetry
        ) {
            return None;
        }
        offline.push(blocker.machine.clone());
    }
    (!offline.is_empty()).then_some(offline)
}

fn for_queued_fields(
    id: &JobId,
    is_queued: bool,
    cancel_requested: bool,
    created_at: UnixMillis,
    reason: Option<&QueueReason>,
    now: UnixMillis,
    thresholds: &WarningThresholds,
) -> Vec<Warning> {
    if !is_queued || cancel_requested {
        return Vec::new();
    }
    if let Some(reason) = reason {
        if reason.code == Code::NoCompatibleMachine {
            // The scheduler's reason opens with "none of the N enrolled
            // machines can run this job as specified: "; keep only the
            // per-machine part after it.
            let detail = reason
                .message
                .split_once(" as specified: ")
                .map_or(reason.message.as_str(), |(_, detail)| detail);
            return vec![job_warning(
                WarningCode::NeverRunnable,
                format!("no machine can ever run this job as submitted: {detail}"),
                never_runnable_fix(reason, id),
                created_at,
            )];
        }
        if let Some(offline) = only_offline(reason) {
            let mut warning = job_warning(
                WarningCode::NoMachineOnline,
                format!(
                    "every machine that could run this job is out of contact: {}",
                    offline.join(", ")
                ),
                format!(
                    "start the worker on {}, or resubmit the job so another machine may take it",
                    offline.join(" or ")
                ),
                created_at,
            );
            warning.machines = offline;
            return vec![warning];
        }
    }
    let waited = now.since(created_at);
    if waited < thresholds.queued {
        return Vec::new();
    }
    let why = reason.map_or("it has not been through a scheduling pass yet", |reason| {
        reason.message.as_str()
    });
    vec![job_warning(
        WarningCode::QueuedTooLong,
        format!("queued for {}: {why}", duration(waited)),
        format!(
            "read every machine's blocker with `bella explain {id}` (explain_queue over MCP); \
             free or add capacity, or lower the job's request",
        ),
        created_at,
    )]
}

/// Warnings about one job. `reason` overrides the job's stored queue
/// reason, for a receipt written before the first scheduling pass.
pub(crate) fn for_job(
    job: &JobView,
    reason: Option<&QueueReason>,
    now: UnixMillis,
    thresholds: &WarningThresholds,
) -> Vec<Warning> {
    for_queued_fields(
        &job.id,
        job.phase == JobPhase::Queued,
        job.cancel_requested,
        job.created_at,
        reason.or(job.queue_reason.as_ref()),
        now,
        thresholds,
    )
}

/// Warnings about one lightweight queued-job summary.
pub(crate) fn for_summary(
    job: &QueuedWarningSummary,
    now: UnixMillis,
    thresholds: &WarningThresholds,
) -> Vec<Warning> {
    for_queued_fields(
        &job.id,
        true,
        job.cancel_requested,
        job.created_at,
        job.queue_reason.as_ref(),
        now,
        thresholds,
    )
}

/// Replace a job view's warnings with the current ones.
pub(crate) fn annotate(job: &mut JobView, now: UnixMillis, thresholds: &WarningThresholds) {
    job.warnings = for_job(job, None, now, thresholds);
}

/// A machine that should be connected and has not been heard from for at
/// least `threshold`. Laptops and cloud machines come and go by design.
pub(crate) fn offline_for(
    machine: &MachineView,
    now: UnixMillis,
    threshold: Duration,
) -> Option<Duration> {
    let expected = matches!(
        machine.lifecycle,
        MachineLifecycle::Ready | MachineLifecycle::Probing
    ) && !machine.policy.standby
        && !matches!(
            machine.policy.profile,
            MachineProfile::PortableBuilder | MachineProfile::EphemeralCloud
        );
    let silent = !machine.connected
        || machine.flags.iter().any(|flag| {
            matches!(
                flag,
                AvailabilityFlag::Stale | AvailabilityFlag::Unreachable
            )
        });
    if !expected || !silent {
        return None;
    }
    let gone = now.since(machine.last_seen_at?);
    (gone >= threshold).then_some(gone)
}

fn listed(names: &[String]) -> String {
    let mut text = names
        .iter()
        .take(NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > NAMED {
        text.push_str(&format!(" and {} more", names.len() - NAMED));
    }
    text
}

/// Fleet warnings: queued jobs grouped by what holds them, then machines
/// out of contact. `skip` leaves one job out, for a receipt that already
/// carries that job's own warnings.
#[cfg(test)]
pub(crate) fn for_fleet(
    queued: &[JobView],
    machines: &[MachineView],
    skip: Option<&JobId>,
    now: UnixMillis,
    thresholds: &WarningThresholds,
) -> Vec<Warning> {
    let (warnings, _) = for_fleet_inner(queued, machines, skip, now, thresholds, |job| {
        for_job(job, None, now, thresholds)
    });
    warnings
}

/// Fleet warnings plus queue-backlog optimization hints computed from
/// lightweight `QueuedWarningSummary` rows in one pass.
pub(crate) fn for_fleet_summaries(
    queued: &[QueuedWarningSummary],
    machines: &[MachineView],
    skip: Option<&JobId>,
    now: UnixMillis,
    thresholds: &WarningThresholds,
) -> (Vec<Warning>, Vec<bella_core::api::OptimizationHint>) {
    for_fleet_inner(queued, machines, skip, now, thresholds, |job| {
        for_summary(job, now, thresholds)
    })
}

fn for_fleet_inner<T: crate::optimize::QueuedSummary>(
    queued: &[T],
    machines: &[MachineView],
    skip: Option<&JobId>,
    now: UnixMillis,
    thresholds: &WarningThresholds,
    job_warnings: impl Fn(&T) -> Vec<Warning>,
) -> (Vec<Warning>, Vec<bella_core::api::OptimizationHint>) {
    let mut groups: Vec<(WarningCode, Vec<&T>, UnixMillis)> = Vec::new();
    for job in queued.iter().filter(|job| Some(job.job_id()) != skip) {
        for warning in job_warnings(job) {
            let since = warning.since.unwrap_or(job.created_at());
            match groups.iter_mut().find(|(code, ..)| *code == warning.code) {
                Some((_, jobs, oldest)) => {
                    jobs.push(job);
                    *oldest = (*oldest).min(since);
                }
                None => groups.push((warning.code, vec![job], since)),
            }
        }
    }
    groups.sort_by_key(|(code, ..)| *code);
    let mut warnings = Vec::new();
    for (code, jobs, since) in groups {
        let named: Vec<String> = jobs
            .iter()
            .map(|job| {
                format!(
                    "{} ({}, {})",
                    job.job_id(),
                    job.project_name(),
                    duration(now.since(job.created_at()))
                )
            })
            .collect();
        let count = jobs.len();
        let one = count == 1;
        let noun = if one { "queued job" } else { "queued jobs" };
        let verb = match code {
            WarningCode::NeverRunnable => "can never run as submitted",
            WarningCode::NoMachineOnline if one => "waits only for machines out of contact",
            WarningCode::NoMachineOnline => "wait only for machines out of contact",
            _ if one => "has waited longer than expected",
            _ => "have waited longer than expected",
        };
        warnings.push(Warning {
            scope: WarningScope::Fleet,
            code,
            message: format!("{count} {noun} {verb}: {}", listed(&named)),
            fix: Some(
                "each job's own warning (`bella job <id>` or get_job) says what to change".into(),
            ),
            jobs: jobs.iter().map(|job| job.job_id().clone()).collect(),
            machines: Vec::new(),
            since: Some(since),
        });
    }

    let mut offline: Vec<(&MachineView, Duration)> = machines
        .iter()
        .filter_map(|machine| {
            offline_for(machine, now, thresholds.offline).map(|gone| (machine, gone))
        })
        .collect();
    offline.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.name.cmp(&b.0.name)));
    if !offline.is_empty() {
        let named: Vec<String> = offline
            .iter()
            .map(|(machine, gone)| format!("{} ({})", machine.name, duration(*gone)))
            .collect();
        let count = offline.len();
        let (noun, verb) = if count == 1 {
            ("machine", "has")
        } else {
            ("machines", "have")
        };
        warnings.push(Warning {
            scope: WarningScope::Fleet,
            code: WarningCode::MachineOffline,
            message: format!(
                "{count} {noun} {verb} been out of contact for over {}: {}",
                duration(thresholds.offline),
                listed(&named)
            ),
            fix: Some(
                "start the worker service on each, mark an intentionally powered-off host as \
                 standby (`bella machine policy <name> --standby true`), or retire a machine \
                 that is gone for good (`bella machine retire <name>`)"
                    .into(),
            ),
            jobs: Vec::new(),
            machines: offline.iter().map(|(m, _)| m.name.clone()).collect(),
            since: offline.iter().filter_map(|(m, _)| m.last_seen_at).min(),
        });
    }
    let (backlog_hints, backlog_warnings) = crate::optimize::queue_backlog_items(queued, now);
    warnings.extend(backlog_warnings);

    if let Some(drift) = version_drift_warning(machines, crate::http::CONTROLLER_VERSION) {
        warnings.push(drift);
    }
    if let Some(unhealthy) = unhealthy_capabilities_warning(machines) {
        warnings.push(unhealthy);
    }
    (warnings, backlog_hints)
}

/// True when a connected worker reports a different release/build version than
/// the controller. Test harnesses that use synthetic `-test` versions or plain
/// dev versions on both sides are ignored.
pub(crate) fn version_drifted(worker: &str, controller: &str) -> bool {
    if worker.is_empty() || controller.is_empty() || worker == controller {
        return false;
    }
    if worker.contains("test") || controller.contains("test") {
        return false;
    }
    worker.contains('+') || controller.contains('+') || worker != controller
}

pub(crate) fn version_drift_warning(
    machines: &[MachineView],
    controller_version: &str,
) -> Option<Warning> {
    let mut drifted: Vec<(&MachineView, &str)> = machines
        .iter()
        .filter(|m| {
            m.connected
                && m.lifecycle == MachineLifecycle::Ready
                && version_drifted(&m.inventory.worker_version, controller_version)
        })
        .map(|m| (m, m.inventory.worker_version.as_str()))
        .collect();
    if drifted.is_empty() {
        return None;
    }
    drifted.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let named: Vec<String> = drifted
        .iter()
        .map(|(m, ver)| format!("{} ({ver})", m.name))
        .collect();
    let count = drifted.len();
    let (noun, verb) = if count == 1 {
        ("worker", "runs")
    } else {
        ("workers", "run")
    };
    Some(Warning {
        scope: WarningScope::Fleet,
        code: WarningCode::WorkerVersionDrift,
        message: format!(
            "{count} connected {noun} {verb} a different build than controller \
             {controller_version}: {}",
            listed(&named)
        ),
        fix: Some(
            "upgrade and restart the drifted worker service(s) so all hosts share the same \
             release and probe fixes"
                .into(),
        ),
        jobs: Vec::new(),
        machines: drifted.iter().map(|(m, _)| m.name.clone()).collect(),
        since: None,
    })
}

pub(crate) fn unhealthy_capabilities_warning(machines: &[MachineView]) -> Option<Warning> {
    let mut affected: Vec<(&MachineView, Vec<&str>)> = machines
        .iter()
        .filter(|m| m.connected && m.lifecycle == MachineLifecycle::Ready)
        .filter_map(|m| {
            let mut caps: Vec<&str> = m
                .inventory
                .capabilities
                .iter()
                .filter(|cap| cap.state == CapabilityState::Unhealthy)
                .map(|cap| cap.name.as_str())
                .collect();
            caps.sort_unstable();
            caps.dedup();
            (!caps.is_empty()).then_some((m, caps))
        })
        .collect();
    if affected.is_empty() {
        return None;
    }
    affected.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let named: Vec<String> = affected
        .iter()
        .map(|(m, caps)| format!("{} ({})", m.name, caps.join(", ")))
        .collect();
    let count = affected.len();
    let (noun, verb) = if count == 1 {
        ("machine", "reports")
    } else {
        ("machines", "report")
    };
    Some(Warning {
        scope: WarningScope::Fleet,
        code: WarningCode::UnhealthyCapabilities,
        message: format!(
            "{count} connected {noun} {verb} unhealthy capabilities: {}",
            listed(&named)
        ),
        fix: Some(
            "inspect each host's probe error with `bella machine show <name>` (or `bella --json fleet`) \
             and repair or restart the affected service/toolchain"
                .into(),
        ),
        jobs: Vec::new(),
        machines: affected.iter().map(|(m, _)| m.name.clone()).collect(),
        since: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::api::JobView;
    use bella_core::job::MachineBlocker;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;
    const MINUTE: u64 = 60_000;

    fn job(name: &str, age_ms: u64, reason: Option<QueueReason>) -> JobView {
        let mut view: JobView = serde_json::from_value(json!({
            "id": JobId::derive(name.as_bytes()),
            "project_id": bella_core::ProjectId::derive(b"project"),
            "project_name": "nessie",
            "principal_id": bella_core::PrincipalId::derive(b"principal"),
            "snapshot_id": "aa".repeat(32),
            "recipe": name,
            "priority": "normal",
            "phase": "queued",
            "cleanup": "not_started",
            "cancel_requested": false,
            "envelope": bella_core::resources::ResourceEnvelope::default(),
            "created_at": NOW - age_ms,
            "updated_at": NOW - age_ms,
            "last_event": 1,
        }))
        .expect("a job view");
        view.queue_reason = reason;
        view
    }

    fn blocker(machine: &str, code: Code, permanent: bool, message: &str) -> MachineBlocker {
        MachineBlocker {
            machine: machine.into(),
            code,
            message: message.into(),
            permanent,
        }
    }

    fn reason(code: Code, blockers: Vec<MachineBlocker>) -> QueueReason {
        QueueReason {
            code,
            message: format!("{code:?}"),
            blockers,
        }
    }

    fn limits() -> WarningThresholds {
        WarningThresholds::default()
    }

    #[test]
    fn a_job_no_machine_can_run_says_what_to_change() {
        let python = reason(
            Code::NoCompatibleMachine,
            vec![
                blocker(
                    "maxis",
                    Code::WrongPlatform,
                    true,
                    "the recipe builds on linux",
                ),
                blocker(
                    "server1",
                    Code::MissingCapability,
                    true,
                    "no machine in this fleet reports a capability named `pyhton`; did you \
                     mean `python`?",
                ),
            ],
        );
        let found = for_job(
            &job("gates", MINUTE, None),
            Some(&python),
            UnixMillis(NOW),
            &limits(),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].code, WarningCode::NeverRunnable);
        assert_eq!(found[0].scope, WarningScope::Job);
        let worded = QueueReason {
            message: "none of the 1 enrolled machine can run this job as specified: box: \
                      `gti`"
                .into(),
            ..python.clone()
        };
        assert_eq!(
            for_job(
                &job("gates", MINUTE, None),
                Some(&worded),
                UnixMillis(NOW),
                &limits()
            )[0]
            .message,
            "no machine can ever run this job as submitted: box: `gti`"
        );
        let fix = found[0].fix.as_deref().unwrap();
        assert!(fix.starts_with("correct the requirement's name"), "{fix}");
        assert!(fix.contains("then cancel job_"), "{fix}");

        let pinned = reason(
            Code::NoCompatibleMachine,
            vec![blocker(
                "maxis",
                Code::PlacementConstraint,
                true,
                "the submission requires machine `Maxis`",
            )],
        );
        let found = for_job(
            &job("pinned", 0, Some(pinned)),
            None,
            UnixMillis(NOW),
            &limits(),
        );
        assert!(
            found[0]
                .fix
                .as_deref()
                .unwrap()
                .starts_with("choose a machine")
        );

        let missing = reason(
            Code::NoCompatibleMachine,
            vec![blocker(
                "server1",
                Code::MissingCapability,
                true,
                "`node` is not installed",
            )],
        );
        let found = for_job(
            &job("node", 0, Some(missing)),
            None,
            UnixMillis(NOW),
            &limits(),
        );
        assert!(
            found[0]
                .fix
                .as_deref()
                .unwrap()
                .starts_with("install what server1 lacks")
        );
    }

    #[test]
    fn a_job_waiting_only_for_offline_machines_names_them() {
        let offline = reason(
            Code::MachineUnreachable,
            vec![
                blocker("maxis", Code::WrongPlatform, true, "windows"),
                blocker("umac", Code::MachineUnreachable, false, "not connected"),
            ],
        );
        let found = for_job(
            &job("mac", 0, Some(offline)),
            None,
            UnixMillis(NOW),
            &limits(),
        );
        assert_eq!(found[0].code, WarningCode::NoMachineOnline);
        assert_eq!(found[0].machines, vec!["umac".to_string()]);

        // Capacity elsewhere means the job is only waiting its turn.
        let busy = reason(
            Code::WaitingForCapacity,
            vec![
                blocker("umac", Code::MachineUnreachable, false, "not connected"),
                blocker("server1", Code::WaitingForCapacity, false, "busy"),
            ],
        );
        assert!(
            for_job(
                &job("busy", 0, Some(busy.clone())),
                None,
                UnixMillis(NOW),
                &limits()
            )
            .is_empty()
        );

        let old = for_job(
            &job("busy", 95 * MINUTE, Some(busy)),
            None,
            UnixMillis(NOW),
            &limits(),
        );
        assert_eq!(old[0].code, WarningCode::QueuedTooLong);
        assert!(
            old[0].message.starts_with("queued for 1 h 35 min: "),
            "{}",
            old[0].message
        );
    }

    #[test]
    fn running_and_cancelled_jobs_have_no_warnings() {
        let never = reason(Code::NoCompatibleMachine, Vec::new());
        let mut running = job("run", 999 * MINUTE, Some(never.clone()));
        running.phase = JobPhase::Executing;
        assert!(for_job(&running, None, UnixMillis(NOW), &limits()).is_empty());
        let mut cancelled = job("stop", 999 * MINUTE, Some(never));
        cancelled.cancel_requested = true;
        assert!(for_job(&cancelled, None, UnixMillis(NOW), &limits()).is_empty());
    }

    #[test]
    fn fleet_warnings_group_jobs_and_skip_the_receipts_own() {
        let never = || reason(Code::NoCompatibleMachine, Vec::new());
        let jobs = vec![
            job("a", 4 * 1440 * MINUTE, Some(never())),
            job("b", 3 * 1440 * MINUTE, Some(never())),
            job(
                "c",
                40 * MINUTE,
                Some(reason(Code::WaitingForCapacity, Vec::new())),
            ),
            job(
                "d",
                MINUTE,
                Some(reason(Code::WaitingForCapacity, Vec::new())),
            ),
        ];
        let found = for_fleet(&jobs, &[], Some(&jobs[1].id), UnixMillis(NOW), &limits());
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].code, WarningCode::NeverRunnable);
        assert_eq!(found[0].scope, WarningScope::Fleet);
        assert_eq!(found[0].jobs, vec![jobs[0].id.clone()]);
        assert!(
            found[0]
                .message
                .starts_with("1 queued job can never run as submitted: job_"),
            "{}",
            found[0].message
        );
        assert!(
            found[0].message.ends_with("(nessie, 4 d)"),
            "{}",
            found[0].message
        );
        assert_eq!(found[1].code, WarningCode::QueuedTooLong);
        assert_eq!(found[1].jobs, vec![jobs[2].id.clone()]);
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration(Duration::from_secs(45)), "45 s");
        assert_eq!(duration(Duration::from_secs(14 * 60)), "14 min");
        assert_eq!(duration(Duration::from_secs(2 * 3600)), "2 h");
        assert_eq!(
            duration(Duration::from_secs(3 * 86_400 + 4 * 3600)),
            "3 d 4 h"
        );
    }

    #[test]
    fn standby_machine_suppresses_offline_warning() {
        let mut machine: MachineView = serde_json::from_value(json!({
            "id": bella_core::MachineId::derive(b"server2"),
            "name": "server2",
            "lifecycle": "ready",
            "connected": false,
            "flags": ["stale", "unreachable"],
            "policy": bella_core::machine::MachinePolicy::defaults_for(MachineProfile::DedicatedBuilder),
            "inventory": {
                "revision": 1,
                "hardware": { "logical_cpus": 12, "memory_bytes": 16_000_000_000u64, "disks": [], "gpus": [] },
                "os": { "platform": { "os": "linux", "arch": "x86_64" }, "os_version": "26.04", "kernel": "6.8", "hostname": "server2" },
                "capabilities": [],
                "executors": [],
                "worker_version": "0.1.0"
            },
            "last_seen_at": NOW - 60 * MINUTE,
            "local_control": { "paused": false, "draining": false },
            "managed_ceiling": { "cpu_milli": 12000, "memory_bytes": 12_000_000_000u64, "disk_bytes": 0 },
            "reserved": { "cpu_milli": 0, "memory_bytes": 0, "disk_bytes": 0 },
            "enforcement": { "cpu": "hard", "memory": "hard", "process_tree": "hard", "process_count": "hard", "disk": "advisory", "verified": true, "notes": [] },
            "attempts": []
        }))
        .expect("machine view");
        assert!(offline_for(&machine, UnixMillis(NOW), Duration::from_secs(600)).is_some());
        machine.policy.standby = true;
        assert!(offline_for(&machine, UnixMillis(NOW), Duration::from_secs(600)).is_none());
    }

    #[test]
    fn worker_version_drift_flags_mismatched_connected_workers() {
        assert!(version_drifted("0.1.0", "0.1.0+abc1234"));
        assert!(version_drifted("0.1.0+1111111", "0.1.0+2222222"));
        assert!(!version_drifted("0.1.0+abc1234", "0.1.0+abc1234"));
        assert!(!version_drifted("0.1.0", "0.1.0"));
        assert!(!version_drifted("0.0.0-test", "0.1.0+abc1234"));

        let make_machine = |name: &str, connected: bool, version: &str| -> MachineView {
            serde_json::from_value(json!({
                "id": bella_core::MachineId::derive(name.as_bytes()),
                "name": name,
                "lifecycle": "ready",
                "connected": connected,
                "flags": [],
                "policy": bella_core::machine::MachinePolicy::defaults_for(MachineProfile::DedicatedBuilder),
                "inventory": {
                    "revision": 1,
                    "hardware": { "logical_cpus": 8, "memory_bytes": 16_000_000_000u64, "disks": [], "gpus": [] },
                    "os": { "platform": { "os": "linux", "arch": "x86_64" }, "os_version": "26.04", "kernel": "6.8", "hostname": name },
                    "capabilities": [],
                    "executors": [],
                    "worker_version": version
                },
                "last_seen_at": NOW,
                "local_control": { "paused": false, "draining": false },
                "managed_ceiling": { "cpu_milli": 8000, "memory_bytes": 12_000_000_000u64, "disk_bytes": 0 },
                "reserved": { "cpu_milli": 0, "memory_bytes": 0, "disk_bytes": 0 },
                "enforcement": { "cpu": "hard", "memory": "hard", "process_tree": "hard", "process_count": "hard", "disk": "advisory", "verified": true, "notes": [] },
                "attempts": []
            }))
            .expect("machine view")
        };
        let machines = vec![
            make_machine("dictator", true, "0.1.0"),
            make_machine("maxis", true, "0.1.0+abc1234"),
            make_machine("server2", false, "0.1.0"),
        ];
        let warning = version_drift_warning(&machines, "0.1.0+abc1234")
            .expect("connected drifted worker should warn");
        assert_eq!(warning.code, WarningCode::WorkerVersionDrift);
        assert_eq!(warning.machines, vec!["dictator".to_string()]);
        assert!(
            warning.message.contains("dictator (0.1.0)"),
            "{}",
            warning.message
        );
    }

    #[test]
    fn unhealthy_capabilities_warning_flags_connected_ready_machines() {
        let mut minis: MachineView = serde_json::from_value(json!({
            "id": bella_core::MachineId::derive(b"minis"),
            "name": "minis",
            "lifecycle": "ready",
            "connected": true,
            "flags": [],
            "policy": bella_core::machine::MachinePolicy::defaults_for(MachineProfile::DedicatedBuilder),
            "inventory": {
                "revision": 1,
                "hardware": { "logical_cpus": 8, "memory_bytes": 16_000_000_000u64, "disks": [], "gpus": [] },
                "os": { "platform": { "os": "windows", "arch": "x86_64" }, "os_version": "10", "kernel": "10", "hostname": "minis" },
                "capabilities": [
                    { "name": "docker", "state": "unhealthy", "attributes": { "error": "daemon stopped" } },
                    { "name": "pnpm", "version": "11.8.0", "state": "installed", "attributes": {} }
                ],
                "executors": [],
                "worker_version": "0.1.0+abc1234"
            },
            "last_seen_at": NOW,
            "local_control": { "paused": false, "draining": false },
            "managed_ceiling": { "cpu_milli": 8000, "memory_bytes": 12_000_000_000u64, "disk_bytes": 0 },
            "reserved": { "cpu_milli": 0, "memory_bytes": 0, "disk_bytes": 0 },
            "enforcement": { "cpu": "hard", "memory": "hard", "process_tree": "hard", "process_count": "hard", "disk": "advisory", "verified": true, "notes": [] },
            "attempts": []
        }))
        .expect("machine view");
        let mut offline = minis.clone();
        offline.name = "offline-box".into();
        offline.connected = false;

        let warning = unhealthy_capabilities_warning(&[minis.clone(), offline])
            .expect("connected machine with unhealthy capability should warn");
        assert_eq!(warning.code, WarningCode::UnhealthyCapabilities);
        assert_eq!(warning.machines, vec!["minis".to_string()]);
        assert!(
            warning.message.contains("minis (docker)"),
            "{}",
            warning.message
        );

        minis.inventory.capabilities.retain(|c| c.name != "docker");
        assert!(unhealthy_capabilities_warning(&[minis]).is_none());
    }
}
