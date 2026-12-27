//! The dispatch loop: the only place offers are created.
//!
//! A pass rebuilds the scheduler's input from the ledger, asks
//! `bella-scheduler` what to offer, writes the reasons for everything that
//! stays queued, and turns each planned offer into a ledger reservation
//! followed by an `Offer` command. No transaction is open while a worker is
//! awaited: the reservation is committed, then the offer is sent, and the
//! worker's answer is handled by its connection.

use crate::fleet::fleet_state_with_stored_warnings;
use crate::state::App;
use crate::warnings;
use bella_core::UnixMillis;
use bella_core::ids::{Digest, JobId, MachineId, ProjectId};
use bella_core::job::{QueueReason, QueueReasonCode};
use bella_core::platform::Platform;
use bella_core::protocol::ControllerCommand;
use bella_ledger::profile::ad_hoc_command_signature;
use bella_ledger::{Ledger, LedgerError, OfferRecord, OfferRequest};
use bella_scheduler::{FleetState, OfferSetback, PlannedOffer, QueuedJob, RunHistory};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Distinct kinds of work whose history one pass looks up.
const MAX_PROFILES: usize = 64;

/// Start-up recovery, then dispatch passes until shutdown.
pub(crate) async fn run(app: App) {
    while let Err(error) = recover(&app).await {
        warn!(%error, "start-up recovery failed; retrying");
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
    app.reconciling.store(false, Ordering::SeqCst);
    app.changed();
    info!(epoch = app.epoch, "start-up recovery finished; dispatching");

    let mut tick = tokio::time::interval(app.tuning.scheduler_tick);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Reasons as last written, so an unchanged queue costs no write.
    let mut written: HashMap<JobId, Arc<QueueReason>> = HashMap::new();
    let mut reports = HashMap::new();
    // Jobs observed as permanently unrunnable (`no_compatible_machine`), seeded
    // from any already recorded in the ledger before restart so long-stuck jobs
    // are cleaned up promptly without waiting a fresh grace period.
    let mut never_runnable_since: HashMap<JobId, UnixMillis> = app
        .db(|ledger| ledger.queued_never_runnable_timestamps())
        .await
        .unwrap_or_default();
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            () = app.dispatch_kicked() => {}
            _ = tick.tick() => {}
        }
        if let Err(error) = pass(&app, &mut written, &mut reports, &mut never_runnable_since).await
        {
            warn!(%error, "dispatch pass failed");
        }
        // A burst of changes is served by the next pass, not one pass each.
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            () = tokio::time::sleep(app.tuning.dispatch_min_interval) => {}
        }
    }
}

/// Withdraw every offer a previous controller epoch left without a start
/// permit. Their workers were never told to start, so nothing can be
/// running; a worker that still holds such an offer is told to forget it
/// when it reconciles. Offers with a start permit are untouched: they stay
/// held until their worker accounts for them.
async fn recover(app: &App) -> Result<(), LedgerError> {
    let epoch = app.epoch;
    let withdrawn = app
        .db(move |ledger| {
            let mut withdrawn = 0u32;
            for machine in ledger.machine_views()? {
                for attempt in ledger.machine_attempts(&machine.id)? {
                    if attempt.may_be_withdrawn() && attempt.offer_epoch < epoch {
                        ledger.revoke_offer(
                            &attempt.reference(),
                            "the controller restarted before the offer was started",
                        )?;
                        withdrawn += 1;
                    }
                }
            }
            Ok(withdrawn)
        })
        .await?;
    if withdrawn > 0 {
        info!(withdrawn, "withdrew offers left by the previous controller");
    }
    Ok(())
}

#[derive(Hash, PartialEq, Eq)]
struct HistoryKey {
    project: ProjectId,
    recipe: String,
    commands: Option<Digest>,
    origin: Platform,
    memory_bytes: u64,
    cpu_milli: u64,
    timeout_secs: u64,
}

/// Give each queued job what earlier runs of the same work show: how long
/// it takes, where it runs out of time and how much it really uses. The
/// reads are bounded, and a job without history is placed as before.
pub(crate) fn apply_history(ledger: &Ledger, state: &mut FleetState) {
    let mut queue = std::mem::take(&mut state.queue);
    let mut profiles: HashMap<HistoryKey, bella_ledger::Profile> = HashMap::new();
    let mut to_grow: Vec<(usize, u64)> = Vec::new();
    for (idx, job) in queue.iter_mut().enumerate() {
        // Every bare command carries the same recipe name, so its steps tell
        // it apart.
        let commands = job
            .spec
            .is_ad_hoc()
            .then(|| ad_hoc_command_signature(&job.spec));
        let key = HistoryKey {
            project: job.project.clone(),
            recipe: job.spec.recipe.clone(),
            commands,
            origin: job.origin_platform,
            memory_bytes: job.spec.envelope.peak.memory_bytes,
            cpu_milli: job.spec.envelope.peak.cpu_milli,
            timeout_secs: job.spec.timeout_secs,
        };
        if profiles.len() >= MAX_PROFILES && !profiles.contains_key(&key) {
            continue;
        }
        let profile = profiles.entry(key).or_insert_with(|| {
            ledger
                .execution_profile(&job.project, &job.spec, job.origin_platform)
                .unwrap_or_default()
        });
        job.service_ms = profile.service_ms.clone();
        job.history = RunHistory {
            timed_out_on: profile.timed_out_on.clone(),
            passed_on: profile.passed_on.clone(),
        };
        let declared = job.spec.envelope.peak.memory_bytes;
        if let Some(seen) = profile.suggested_memory_bytes
            && seen > declared
        {
            to_grow.push((idx, seen));
            continue;
        }
        // Apply historical downward memory and CPU right-sizing only on first
        // attempts when the recipe permits automatic sizing; retries,
        // `auto_size = false` recipes and jobs whose work runs in a daemon
        // (`docker`) always receive the full declared reservation.
        if job.attempts_made > 0 || !job.spec.sizes_automatically() {
            continue;
        }
        if let Some(sized_mem) = profile.suggested_memory_bytes
            && sized_mem < job.spec.envelope.peak.memory_bytes
        {
            let spec = Arc::make_mut(&mut job.spec);
            spec.envelope.peak.memory_bytes = sized_mem;
            spec.envelope.initial.memory_bytes = spec.envelope.initial.memory_bytes.min(sized_mem);
        }
        if let Some(sized_cpu) = profile.suggested_cpu_milli
            && sized_cpu < job.spec.envelope.peak.cpu_milli
        {
            let spec = Arc::make_mut(&mut job.spec);
            spec.envelope.peak.cpu_milli = sized_cpu;
            spec.envelope.initial.cpu_milli = spec.envelope.initial.cpu_milli.min(sized_cpu);
        }
    }
    if !to_grow.is_empty() {
        let grow_jobs: Vec<QueuedJob> = to_grow.iter().map(|&(i, _)| queue[i].clone()).collect();
        let verdicts = bella_scheduler::evaluate_batch(state, &grow_jobs);
        for ((idx, seen), eval) in to_grow.into_iter().zip(verdicts) {
            let job = &mut queue[idx];
            let declared = job.spec.envelope.peak.memory_bytes;
            let possible: HashSet<MachineId> = eval
                .into_iter()
                .filter(|(_, verdict)| !matches!(verdict, Err(blocker) if blocker.permanent))
                .map(|(id, _)| id)
                .collect();
            let grown = state
                .machines
                .iter()
                .filter(|machine| possible.contains(&machine.id))
                .map(|machine| {
                    most_for_one(
                        machine.managed_ceiling.memory_bytes,
                        machine.effective_budget.as_ref().map(|b| b.memory_bytes),
                        declared,
                    )
                })
                .min()
                .map_or(0, |smallest| seen.min(smallest));
            if grown > declared {
                let spec = Arc::make_mut(&mut job.spec);
                spec.envelope.peak.memory_bytes = grown;
                spec.envelope.maximum.memory_bytes = spec.envelope.maximum.memory_bytes.max(grown);
            }
            if job.attempts_made == 0 && job.spec.sizes_automatically() {
                // CPU right-sizing still applies even when memory grew.
                let commands = job
                    .spec
                    .is_ad_hoc()
                    .then(|| ad_hoc_command_signature(&job.spec));
                let key = HistoryKey {
                    project: job.project.clone(),
                    recipe: job.spec.recipe.clone(),
                    commands,
                    origin: job.origin_platform,
                    memory_bytes: declared,
                    cpu_milli: job.spec.envelope.peak.cpu_milli,
                    timeout_secs: job.spec.timeout_secs,
                };
                if let Some(profile) = profiles.get(&key)
                    && let Some(sized_cpu) = profile.suggested_cpu_milli
                    && sized_cpu < job.spec.envelope.peak.cpu_milli
                {
                    let spec = Arc::make_mut(&mut job.spec);
                    spec.envelope.peak.cpu_milli = sized_cpu;
                    spec.envelope.initial.cpu_milli =
                        spec.envelope.initial.cpu_milli.min(sized_cpu);
                }
            }
        }
    }
    state.queue = queue;
}

/// The memory one job can have on a machine: what is granted at the moment,
/// unless that would not do for the job as it was declared either.
fn most_for_one(ceiling: u64, budget: Option<u64>, declared: u64) -> u64 {
    budget
        .map(|granted| granted.min(ceiling))
        .filter(|granted| *granted >= declared)
        .unwrap_or(ceiling)
}

async fn pass(
    app: &App,
    written: &mut HashMap<JobId, Arc<QueueReason>>,
    reports: &mut HashMap<JobId, Arc<[bella_core::job::MachineBlocker]>>,
    never_runnable_since: &mut HashMap<JobId, UnixMillis>,
) -> Result<(), LedgerError> {
    crate::http::snapshots::advance_builds(app).await?;
    // O(1) index probe avoids loading fleet/machines/projects when idle.
    if !app.db(Ledger::has_queued_jobs).await? {
        written.clear();
        reports.clear();
        never_runnable_since.clear();
        return Ok(());
    }
    let shared = app.clone();
    let (state, stored_warnings) = app
        .db(move |ledger| {
            let (mut state, stored_warnings) = fleet_state_with_stored_warnings(&shared, ledger)?;
            if state.queue.is_empty() {
                return Ok((state, stored_warnings));
            }
            apply_history(ledger, &mut state);
            Ok((state, stored_warnings))
        })
        .await?;
    if state.queue.is_empty() {
        written.clear();
        reports.clear();
        never_runnable_since.clear();
        return Ok(());
    }

    let has_enrolled_machines = !state.machines.is_empty();
    let pass_now = state.now;
    // Run CPU scheduling outside the SQLite reader pool so DB readers stay free.
    let (schedule, current_reports_bt) =
        tokio::task::spawn_blocking(move || bella_scheduler::schedule_and_warnings_shared(&state))
            .await
            .map_err(|join| {
                LedgerError::Io(std::io::Error::other(format!(
                    "scheduler pass did not finish: {join}"
                )))
            })?;

    let mut updates = Vec::new();
    for (id, warnings) in &current_reports_bt {
        let changed = match reports.get(id) {
            Some(prev) => !Arc::ptr_eq(prev, warnings) && prev.as_ref() != warnings.as_ref(),
            // Avoid a spurious startup write for queued jobs whose warnings are
            // already empty in the ledger, while still clearing stale warnings
            // persisted at submission time or before a controller restart.
            None => !warnings.is_empty() || stored_warnings.contains(id),
        };
        if changed {
            updates.push((id.clone(), warnings.to_vec()));
        }
    }
    if !updates.is_empty()
        && app
            .db(move |ledger| ledger.update_dependency_warnings(&updates))
            .await?
    {
        app.events.touch();
    }
    reports.clear();
    reports.extend(current_reports_bt);

    let changed: Vec<(JobId, Arc<QueueReason>)> = schedule
        .reasons
        .iter()
        .filter(|(job, reason)| {
            written
                .get(*job)
                .is_none_or(|prev| !Arc::ptr_eq(prev, reason) && prev.as_ref() != reason.as_ref())
        })
        .map(|(job, reason)| (job.clone(), Arc::clone(reason)))
        .collect();
    if !changed.is_empty() {
        let updated = app
            .db(move |ledger| {
                ledger.set_queue_reasons_shared(&changed)?;
                Ok(changed)
            })
            .await?;
        written.extend(updated);
    }
    // A job that left the queue gets its reason written afresh if it returns.
    written.retain(|job, _| schedule.reasons.contains_key(job));

    // Automatically reject queued jobs that every enrolled machine permanently
    // blocks (`no_compatible_machine`) once they outlive `never_runnable_ttl`.
    let ttl = app.tuning.never_runnable_ttl;
    if has_enrolled_machines && !ttl.is_zero() {
        let mut to_reject: Vec<(JobId, String)> = Vec::new();
        for (job_id, reason) in &schedule.reasons {
            let permanently_unrunnable = reason.code == QueueReasonCode::NoCompatibleMachine
                && !reason.blockers.is_empty()
                && reason.blockers.iter().all(|b| b.permanent);
            if permanently_unrunnable {
                let since = *never_runnable_since
                    .entry(job_id.clone())
                    .or_insert(pass_now);
                let waited = pass_now.since(since);
                if waited >= ttl {
                    let fix = warnings::never_runnable_fix(reason, job_id);
                    let detail = format!(
                        "automatically rejected after {} because no enrolled machine can ever run \
                         this job: {} (fix: {})",
                        warnings::duration(waited),
                        reason.message,
                        fix
                    );
                    to_reject.push((job_id.clone(), detail));
                }
            } else {
                never_runnable_since.remove(job_id);
            }
        }
        never_runnable_since.retain(|job_id, _| {
            schedule
                .reasons
                .get(job_id)
                .is_some_and(|r| r.code == QueueReasonCode::NoCompatibleMachine)
        });
        if !to_reject.is_empty() {
            let rejected = app
                .db(move |ledger| ledger.reject_never_runnable_jobs(&to_reject))
                .await?;
            if !rejected.is_empty() {
                for job_id in &rejected {
                    written.remove(job_id);
                    reports.remove(job_id);
                    never_runnable_since.remove(job_id);
                    info!(
                        %job_id,
                        ttl_secs = ttl.as_secs(),
                        "automatically rejected permanently unrunnable job"
                    );
                }
                app.events.touch();
            }
        }
    } else {
        never_runnable_since.clear();
    }

    let offered = offer_batch(app, schedule.offers).await;
    if offered {
        app.events.touch();
    }
    Ok(())
}

/// Reserve and send planned offers in one durable ledger transaction (1 fsync
/// instead of one per offer), isolating individual capacity/state races behind
/// SQLite savepoints.
async fn offer_batch(app: &App, planned: Vec<PlannedOffer>) -> bool {
    if planned.is_empty() {
        return false;
    }
    let expires_at = app.now().plus(app.tuning.offer_expiry);
    let requests: Vec<OfferRequest> = planned
        .into_iter()
        .map(|p| OfferRequest {
            job_id: p.job_id,
            machine_id: p.machine_id,
            reservation: p.reservation,
            capacity: p.capacity,
            max_concurrent: p.max_concurrent,
            expires_at,
        })
        .collect();
    let req_meta: Vec<(JobId, MachineId)> = requests
        .iter()
        .map(|r| (r.job_id.clone(), r.machine_id.clone()))
        .collect();
    let results = match app
        .db(move |ledger| ledger.create_offers_batch(&requests))
        .await
    {
        Ok(results) => results,
        Err(error) => {
            warn!(%error, "offer batch transaction failed");
            return false;
        }
    };
    let mut any_reserved = false;
    for ((job_id, machine_id), res) in req_meta.into_iter().zip(results) {
        match res {
            Ok(record) => {
                any_reserved = true;
                deliver_offer(app, record).await;
            }
            Err(error) => {
                debug!(%job_id, %machine_id, %error, "offer not reserved; the job stays queued");
            }
        }
    }
    any_reserved
}

async fn deliver_offer(app: &App, record: OfferRecord) {
    info!(
        job_id = %record.job_id,
        attempt_id = %record.attempt.attempt_id,
        generation = record.attempt.generation,
        machine_id = %record.machine_id,
        snapshot_id = %record.snapshot_id,
        expires_at = record.expires_at.0,
        "reserved; sending Offer"
    );
    let command = ControllerCommand::Offer {
        offer: Box::new(record.to_offer()),
    };
    if let Err(error) = app
        .hub
        .send(&record.machine_id, command, app.epoch, app.now())
    {
        // The machine's connection went away between the scheduling pass
        // and now. Nobody can answer the offer, so it is withdrawn at once.
        info!(
            job_id = %record.job_id,
            attempt_id = %record.attempt.attempt_id,
            generation = record.attempt.generation,
            machine_id = %record.machine_id,
            %error,
            "offer could not be sent; revoking"
        );
        let attempt = record.attempt.clone();
        let reason = format!("the offer could not be sent: {error}");
        if let Err(error) = app
            .db(move |ledger| ledger.revoke_offer(&attempt, &reason))
            .await
        {
            warn!(%error, attempt_id = %record.attempt.attempt_id, "could not revoke an unsent offer");
        }
        app.note_rejection(&record.job_id, &record.machine_id, OfferSetback::NotSent);
        app.kick_dispatch();
    }
}

#[cfg(test)]
mod tests {
    use super::most_for_one;

    #[test]
    fn a_reservation_grows_to_what_a_machine_grants_now() {
        assert_eq!(most_for_one(115, Some(107), 100), 107);
        assert_eq!(most_for_one(115, Some(120), 100), 115);
        // The declared job has to wait there too, for all of the machine.
        assert_eq!(most_for_one(115, Some(60), 100), 115);
        assert_eq!(most_for_one(115, None, 100), 115);
    }
}
