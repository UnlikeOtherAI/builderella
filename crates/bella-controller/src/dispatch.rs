//! The dispatch loop: the only place offers are created.
//!
//! A pass rebuilds the scheduler's input from the ledger, asks
//! `bella-scheduler` what to offer, writes the reasons for everything that
//! stays queued, and turns each planned offer into a ledger reservation
//! followed by an `Offer` command. No transaction is open while a worker is
//! awaited: the reservation is committed, then the offer is sent, and the
//! worker's answer is handled by its connection.

use crate::fleet::{fleet_state_if_queued, prune_expired_rejections};
use crate::state::{App, Shared, lock};
use crate::warnings;
use bella_core::UnixMillis;
use bella_core::ids::{JobId, MachineId};
use bella_core::job::{QueueReason, QueueReasonCode};
use bella_core::protocol::ControllerCommand;
use bella_ledger::profile::ad_hoc_command_signature;
use bella_ledger::{Ledger, LedgerError};
use bella_scheduler::{FleetState, OfferSetback, PlannedOffer, QueuedJob, RunHistory};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Distinct kinds of work whose history one pass looks up.
const MAX_PROFILES: usize = 64;
/// Maximum entries kept in the shared execution-profile cache.
const MAX_PROFILE_CACHE: usize = 256;
/// TTL for cached execution profiles (also invalidated on job completion and
/// machine inventory updates).
const PROFILE_CACHE_TTL: Duration = Duration::from_secs(300);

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
    let mut written: HashMap<JobId, QueueReason> = HashMap::new();
    let mut reports = HashMap::new();
    // Jobs observed as permanently unrunnable (`no_compatible_machine`), seeded
    // from any already recorded in the ledger before restart so long-stuck jobs
    // are cleaned up promptly without waiting a fresh grace period.
    let mut never_runnable_since: HashMap<JobId, UnixMillis> = app
        .db(|ledger| ledger.queued_never_runnable_timestamps())
        .await
        .unwrap_or_default();
    let mut idle_ticks: u32 = 0;
    let skip_idle_ticks = app.tuning.scheduler_tick >= Duration::from_secs(1);
    loop {
        let kicked = tokio::select! {
            () = app.shutdown.cancelled() => return,
            () = app.dispatch_kicked() => true,
            _ = tick.tick() => false,
        };
        if !kicked
            && skip_idle_ticks
            && !app.has_queued_jobs.load(Ordering::Acquire)
            && !app.has_pending_builds.load(Ordering::Acquire)
        {
            idle_ticks = idle_ticks.wrapping_add(1);
            if !idle_ticks.is_multiple_of(10) {
                continue;
            }
        } else {
            idle_ticks = 0;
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

/// Give each queued job what earlier runs of the same work show: how long
/// it takes, where it runs out of time and how much it really uses. The
/// reads are bounded and cached across passes until a job completes or
/// machine inventory changes; a job without history is placed as before.
pub(crate) fn apply_history(shared: &Shared, ledger: &Ledger, state: &mut FleetState) {
    let now = Instant::now();
    let mut queue = std::mem::take(&mut state.queue);
    let mut profiles = HashMap::new();
    for job in &mut queue {
        // Every bare command carries the same recipe name, so its steps tell
        // it apart.
        let commands = job
            .spec
            .is_ad_hoc()
            .then(|| ad_hoc_command_signature(&job.spec));
        let Ok(bytes) = serde_json::to_vec(&(
            &job.project,
            &job.spec.recipe,
            commands,
            job.origin_platform,
            job.spec.envelope.peak.memory_bytes,
            job.spec.envelope.peak.cpu_milli,
            job.spec.timeout_secs,
        )) else {
            continue;
        };
        let key = bella_core::Digest::of_bytes(&bytes);
        if profiles.len() >= MAX_PROFILES && !profiles.contains_key(&key) {
            continue;
        }
        let profile = profiles.entry(key.clone()).or_insert_with(|| {
            if let Some((cached_at, cached)) = lock(&shared.profile_cache).get(&key)
                && now.duration_since(*cached_at) < PROFILE_CACHE_TTL
            {
                return cached.clone();
            }
            let fresh = ledger
                .execution_profile(&job.project, &job.spec, job.origin_platform)
                .unwrap_or_default();
            let mut cache = lock(&shared.profile_cache);
            if cache.len() >= MAX_PROFILE_CACHE {
                cache.retain(|_, (ts, _)| now.duration_since(*ts) < PROFILE_CACHE_TTL);
                if cache.len() >= MAX_PROFILE_CACHE {
                    cache.clear();
                }
            }
            cache.insert(key, (now, fresh.clone()));
            fresh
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
            let grown = within_every_machine(state, job, seen);
            if grown > declared {
                let spec = std::sync::Arc::make_mut(&mut job.spec);
                spec.envelope.peak.memory_bytes = grown;
                spec.envelope.maximum.memory_bytes = spec.envelope.maximum.memory_bytes.max(grown);
            }
        }
        // Apply historical memory and CPU right-sizing only on first
        // attempts; retries always receive the full declared reservation.
        if job.attempts_made > 0 {
            continue;
        }
        if let Some(sized_mem) = profile.suggested_memory_bytes
            && sized_mem < job.spec.envelope.peak.memory_bytes
        {
            let spec = std::sync::Arc::make_mut(&mut job.spec);
            spec.envelope.peak.memory_bytes = sized_mem;
            spec.envelope.initial.memory_bytes = spec.envelope.initial.memory_bytes.min(sized_mem);
        }
        if let Some(sized_cpu) = profile.suggested_cpu_milli
            && sized_cpu < job.spec.envelope.peak.cpu_milli
        {
            let spec = std::sync::Arc::make_mut(&mut job.spec);
            spec.envelope.peak.cpu_milli = sized_cpu;
            spec.envelope.initial.cpu_milli = spec.envelope.initial.cpu_milli.min(sized_cpu);
        }
    }
    state.queue = queue;
}

/// As much of `wanted` memory as every machine has that could take the job
/// as it was declared: reserving more must not take a machine away from it.
fn within_every_machine(state: &FleetState, job: &QueuedJob, wanted: u64) -> u64 {
    let possible: HashSet<MachineId> = bella_scheduler::evaluate(state, job)
        .into_iter()
        .filter(|(_, verdict)| !matches!(verdict, Err(blocker) if blocker.permanent))
        .map(|(id, _)| id)
        .collect();
    state
        .machines
        .iter()
        .filter(|machine| possible.contains(&machine.id))
        .map(|machine| {
            most_for_one(
                machine.managed_ceiling.memory_bytes,
                machine.effective_budget.as_ref().map(|b| b.memory_bytes),
                job.spec.envelope.peak.memory_bytes,
            )
        })
        .min()
        .map_or(0, |smallest| wanted.min(smallest))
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
    written: &mut HashMap<JobId, QueueReason>,
    reports: &mut HashMap<JobId, Vec<bella_core::job::MachineBlocker>>,
    never_runnable_since: &mut HashMap<JobId, UnixMillis>,
) -> Result<(), LedgerError> {
    if app.has_pending_builds.load(Ordering::Acquire) {
        crate::http::snapshots::advance_builds(app).await?;
    }
    let shared = app.clone();
    let state = app
        .db(move |ledger| {
            let Some(mut state) = fleet_state_if_queued(&shared, ledger)? else {
                return Ok(None);
            };
            apply_history(&shared, ledger, &mut state);
            Ok(Some(state))
        })
        .await?;
    let Some(state) = state else {
        written.clear();
        reports.clear();
        never_runnable_since.clear();
        app.has_queued_jobs.store(false, Ordering::Release);
        prune_expired_rejections(app);
        return Ok(());
    };

    let has_enrolled_machines = !state.machines.is_empty();
    let pass_now = state.now;
    // Run CPU scheduling outside the SQLite reader pool so DB readers stay free.
    let (schedule, current_reports_bt) =
        tokio::task::spawn_blocking(move || bella_scheduler::schedule_and_warnings(&state))
            .await
            .map_err(|join| {
                LedgerError::Io(std::io::Error::other(format!(
                    "scheduler pass did not finish: {join}"
                )))
            })?;

    let mut updates = Vec::new();
    for (id, warnings) in &current_reports_bt {
        let changed = match reports.get(id) {
            Some(prev) => prev != warnings,
            // Avoid a spurious startup write for queued jobs whose warnings are empty.
            None => !warnings.is_empty(),
        };
        if changed {
            updates.push((id.clone(), warnings.clone()));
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

    let changed: Vec<(JobId, QueueReason)> = schedule
        .reasons
        .iter()
        .filter(|(job, reason)| written.get(*job) != Some(*reason))
        .map(|(job, reason)| (job.clone(), reason.clone()))
        .collect();
    if !changed.is_empty() {
        let updated = app
            .db(move |ledger| {
                ledger.set_queue_reasons(&changed)?;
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

    let mut offered = false;
    for planned in schedule.offers {
        offered |= offer(app, planned).await;
    }
    if offered {
        app.events.touch();
    }
    Ok(())
}

/// Reserve and send one planned offer. Returns whether a reservation was
/// made. A refusal by the ledger (a capacity race, a machine that is no
/// longer reconciled, a job cancelled meanwhile) leaves the job queued for
/// the next pass.
async fn offer(app: &App, planned: PlannedOffer) -> bool {
    let expires_at = app.now().plus(app.tuning.offer_expiry);
    let PlannedOffer {
        job_id,
        machine_id,
        reservation,
        capacity,
        max_concurrent,
    } = planned;
    let (job, machine) = (job_id.clone(), machine_id.clone());
    let reserved = app
        .db(move |ledger| {
            ledger.create_offer(
                &job,
                &machine,
                &reservation,
                &capacity,
                max_concurrent,
                expires_at,
            )
        })
        .await;
    let record = match reserved {
        Ok(record) => record,
        Err(error) => {
            debug!(%job_id, %machine_id, %error, "offer not reserved; the job stays queued");
            return false;
        }
    };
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
        app.mark_work_queued();
        app.kick_dispatch();
    }
    true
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
