//! Pure scheduling: eligibility, fairness, backfill, placement and explanations.
//!
//! [`schedule`] takes a [`FleetState`] and returns which queued jobs to
//! offer to which machines, plus a reason for every job it does not offer.
//! It reads no clock, performs no I/O and uses no randomness: `now` and all
//! state are inputs, and equal inputs give equal outputs regardless of the
//! order of the input vectors. The controller rebuilds the state from its
//! ledger on every tick and turns each [`PlannedOffer`] into a
//! transactional offer; the ledger repeats the capacity check, so a stale
//! state can cost a rejected offer but never an over-commitment.
//!
//! # Eligibility
//!
//! For each job and machine there is at most one [`MachineBlocker`], the
//! most fundamental one. Blockers that waiting cannot remove are
//! `permanent` and are reported before temporary ones:
//!
//! * platform: the recipe's build hosts (or the submitting platform when it
//!   declares none) and its test runtime (`WrongPlatform`);
//! * the submission's own `Require`, `Machine` or `Pool` placement choice
//!   (`PlacementConstraint`);
//! * the snapshot against the machine's filesystem (`WrongPlatform`);
//! * isolation and capability requirements (`MissingCapability`; a
//!   capability that is installed but occupied, unhealthy or unverified is
//!   temporary);
//! * machine and project policy (`BuildsDisabled`, `ProjectNotAllowed`,
//!   `SourceLanOnly`);
//! * a peak larger than the machine's managed ceiling (`MachineTooSmall`).
//!
//! Temporary blockers, in the order they are checked: connection, telemetry
//! freshness, reconciliation, availability flags, the worker's own
//! admission answer, a recent rejection of this job, the machine's
//! concurrency limit, capacity, and a machine kept free for another job.
//! Each availability flag has its own code: an `Overheated` machine is
//! reported as `Overheated` and one whose worker is being replaced as
//! `MachineUpgrading`, distinct from foreground protection and from a
//! drain its owner asked for.
//!
//! Capacity is `reserved + peak <= min(managed ceiling, effective budget)`
//! in every dimension; see [`effective_capacity`]. The peak is the job's
//! whole simultaneous envelope, so a job is never placed where only part of
//! it fits.
//!
//! Named tokens follow the same rule as CPU and memory, and it is the rule
//! `bella-protect` applies on the worker: a machine grants a token up to
//! the count its policy declares, minus what is reserved. The worker's
//! budget always carries every declared token at its declared count, so a
//! token the budget does not name is one the worker would refuse, and the
//! scheduler grants none of it. `tests/scheduler/tokens.rs` runs one
//! scenario through both crates and fails if their answers differ.
//!
//! # Order of service
//!
//! Jobs are considered one at a time. After each planned offer the working
//! copy of the state is charged (machine, project, band, session) before
//! the next job is chosen, so two offers in one call never double-book and
//! the order adapts as capacity is handed out.
//!
//! 1. **Bands.** Each job is served in a band: its priority, lowered from
//!    `Urgent` to `Interactive` when its project may not use `Urgent`, and
//!    raised by exactly one band once it has waited `aging_after_ms` (never
//!    above `aging_ceiling`, never to `Urgent`). The next job comes from
//!    the band with work waiting whose held resources, as a dominant share
//!    of the fleet divided by the band's weight (16:8:4:2:1 by default),
//!    are lowest; ties go to the higher band. A band that holds nothing is
//!    therefore served before a band that already holds something, however
//!    many jobs the busier band has queued, and under sustained contention
//!    each band's share converges on its weight. Held resources per band
//!    come from [`FleetState::held`].
//! 2. **Projects.** Within the band, the project with the lowest dominant
//!    share of reserved resources divided by its `weight` goes first. Only
//!    projects carry weight: more sessions or more queued jobs do not buy a
//!    larger share.
//! 3. **Sessions.** Within the project, the session holding the fewest
//!    attempts goes first, then the one whose next job is oldest.
//! 4. **Age.** Within a session, oldest first.
//!
//! Shares are computed from what is held when the call is made; there is
//! no usage history. When nothing is held (for example a fleet that runs a
//! single attempt at a time, at the moment its slot frees) bands and
//! projects tie, and the order falls back to the higher band and then the
//! oldest job. The starvation threshold below bounds the wait in that case.
//!
//! # Backfill and starvation
//!
//! A job that does not fit is skipped, and later jobs that do fit are
//! offered: small work passes large work. To bound how long that can go
//! on, jobs that have waited `starvation_threshold_ms` are considered
//! before all others (in the same fair order among themselves), and one
//! that still cannot start because of capacity alone claims a machine:
//! among those whose current capacity could hold it, the one where the
//! smallest part of its request is still missing. For the rest of the call
//! no other job is placed there (`ReservedForOlderJob`), except urgent
//! ones if the claiming job is not urgent, workloads preferred on that
//! machine over an overflow hold, or a starving job in a strictly higher
//! priority band that has already waited longer than the claiming job. The claim is recomputed from
//! scratch each call, and since nothing new lands on the claimed machine,
//! its reservations only drain until the job fits. Each
//! machine is claimed by at most one job, and a machine whose protection
//! budget is currently below the request is never claimed. Neither is one
//! that lacks the room because of attempts that will not end soon.
//!
//! A claimed machine runs less than it could, so claims are rationed: a job
//! claims one only while fewer than a third of the hosts it could use (but
//! at least one) are claimed. The job that has waited longest is exempt,
//! which keeps every wait bounded while there is no endless urgent work:
//! each job is the longest waiting one in the end. Without the ration a
//! queue that is ten minutes behind would stop every machine at once and
//! fall further behind.
//!
//! # Placement
//!
//! Among machines that can take the job now: one satisfying a `Prefer`
//! choice. In the urgent band, prefer the most available CPU, then RAM.
//! For remaining ties and all other bands, prefer a dedicated builder,
//! then the machine fewest other queued jobs need exclusively. Finally
//! prefer the most headroom and break ties by machine id.

#![forbid(unsafe_code)]

mod eligibility;
mod engine;
mod model;
mod share;
mod units;

pub use eligibility::{effective_capacity, effective_capacity_with_external};
pub use model::{
    BandWeights, FleetState, HeldAttempt, MachineState, OfferSetback, PlannedOffer, ProjectState,
    QueuedJob, RunHistory, Schedule, SchedulerConfig, SharedSchedule,
};

use bella_core::job::{MachineBlocker, QueueReason, QueueReasonCode};
use bella_core::{JobId, MachineId};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Decide which queued jobs to offer to which machines.
///
/// Guarantees:
///
/// * every queued job is in exactly one of `offers` and `reasons`;
/// * on every machine, `reserved` plus all reservations offered there fits
///   `min(managed ceiling, effective budget)`, and held attempts plus
///   offers stay within the machine's `max_concurrent_attempts`;
/// * no project exceeds its `max_concurrent_attempts` or
///   `max_environments`;
/// * no offer goes to a machine with a blocker for that job;
/// * the result depends only on the content of `state`, not on the order
///   of its vectors.
pub fn schedule(state: &FleetState) -> Schedule {
    engine::schedule(state)
}

/// Run [`schedule`] and collect [`dependency_warnings`] for every queued job
/// with capability requirements while building the fleet index only once.
pub fn schedule_and_warnings(
    state: &FleetState,
) -> (Schedule, BTreeMap<JobId, Vec<MachineBlocker>>) {
    engine::schedule_and_warnings(state)
}

/// Like [`schedule_and_warnings`], returning shared [`Arc`] reasons and
/// dependency warning slices to avoid deep cloning across identical job shapes.
pub fn schedule_and_warnings_shared(
    state: &FleetState,
) -> (SharedSchedule, BTreeMap<JobId, Arc<[MachineBlocker]>>) {
    engine::schedule_and_warnings_shared(state)
}

/// Declared dependencies that prevent otherwise compatible workers from taking this job.
pub fn dependency_warnings(state: &FleetState, job: &QueuedJob) -> Vec<MachineBlocker> {
    eligibility::Fleet::new_single(state).dependency_warnings(job)
}

/// Compute both [`dependency_warnings`] and [`placement_reason`] for one job
/// while indexing the fleet only once.
pub fn dependency_warnings_and_placement_reason(
    state: &FleetState,
    job: &QueuedJob,
) -> (Vec<MachineBlocker>, Option<QueueReason>) {
    eligibility::dependency_warnings_and_placement_reason(state, job)
}

/// Evaluate a batch of jobs against the same [`FleetState`], building the
/// indexed fleet and machine loads only once.
pub fn evaluate_batch(
    state: &FleetState,
    jobs: &[QueuedJob],
) -> Vec<Vec<(MachineId, Result<(), MachineBlocker>)>> {
    eligibility::evaluate_batch(state, jobs)
}

/// Compute [`dependency_warnings`] for every queued job that declares
/// capability requirements, sharing a single indexed fleet view.
pub fn dependency_warnings_all(state: &FleetState) -> BTreeMap<JobId, Vec<MachineBlocker>> {
    engine::dependency_warnings_all(state)
}

/// Where `job` stands in the order jobs are served: higher priority bands
/// first (after aging), then by queue time. `None` when it is not queued.
pub fn queue_position(state: &FleetState, job: &JobId) -> Option<u32> {
    engine::queue_position(state, job)
}

/// Queue positions for every queued job in `state`, computed in one pass.
pub fn queue_positions(state: &FleetState) -> HashMap<JobId, u32> {
    engine::queue_positions(state)
}

/// Why `job` is still queued, or `Schedulable` when the next [`schedule`]
/// call would offer it. `None` when the job is not in the queue.
///
/// This runs a full scheduling pass, so the answer accounts for the jobs
/// ahead of this one.
pub fn explain(state: &FleetState, job: &JobId) -> Option<QueueReason> {
    if !state.queue.iter().any(|queued| queued.id == *job) {
        return None;
    }
    let plan = schedule(state);
    if let Some(reason) = plan.reasons.get(job) {
        return Some(reason.clone());
    }
    let offer = plan.offers.iter().find(|offer| offer.job_id == *job)?;
    let machine = state
        .machines
        .iter()
        .find(|machine| machine.id == offer.machine_id)
        .map_or_else(|| offer.machine_id.to_string(), eligibility::label);
    Some(QueueReason::new(
        QueueReasonCode::Schedulable,
        format!("nothing is blocking this job; it is about to be offered to {machine}"),
    ))
}

/// Every machine in id order, with `Ok(())` when it could take `job` right
/// now and otherwise the single most fundamental reason it cannot.
///
/// `job` does not have to be in the queue, which is what planning a
/// submission needs. Only the machine side is evaluated: other queued jobs,
/// machines kept free for a starved job and the job-level checks of
/// [`job_blocker`] are not considered.
pub fn evaluate(
    state: &FleetState,
    job: &QueuedJob,
) -> Vec<(MachineId, Result<(), MachineBlocker>)> {
    eligibility::evaluate(state, job)
}

/// Why no machine could take `job` right now, judged on the machines alone
/// as [`evaluate`] judges them, summarised as the queue would explain it:
/// `NoCompatibleMachine` when every machine has a permanent blocker.
/// `None` when some machine could take it now.
///
/// This is what a submission can be told before the next scheduling pass.
pub fn placement_reason(state: &FleetState, job: &QueuedJob) -> Option<QueueReason> {
    let mut blockers = Vec::with_capacity(state.machines.len());
    for (_, verdict) in evaluate(state, job) {
        match verdict {
            Ok(()) => return None,
            Err(blocker) => blockers.push(blocker),
        }
    }
    Some(engine::summarize(blockers))
}

/// The reason `job` cannot be offered to any machine at the moment,
/// whatever the machines look like: the controller is reconciling, an
/// earlier attempt is unresolved, its project is unknown, or its project
/// is at its attempt or environment limit.
pub fn job_blocker(state: &FleetState, job: &QueuedJob) -> Option<QueueReason> {
    if state.reconciling {
        return Some(QueueReason::new(
            QueueReasonCode::ControllerReconciling,
            engine::RECONCILING,
        ));
    }
    let project = state
        .projects
        .iter()
        .find(|project| project.id == job.project)
        .map(|project| (project, project.held_attempts, project.environments));
    engine::job_gate(job, project)
}
