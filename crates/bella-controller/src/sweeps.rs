//! Periodic work: offer expiry, authority renewal, liveness, command
//! retransmission, environment leases and object garbage collection.
//!
//! Every sweep decides from the ledger and the controller's clock, so
//! running one twice, late, or after a restart converges on the same state.

use crate::error::Failure;
use crate::state::{App, PendingCommand, lock};
use bella_core::api::{EnvironmentState, EnvironmentView};
use bella_core::defaults::AUTHORITY_WINDOW;
use bella_core::ids::{AttemptId, Digest, EnvironmentId};
use bella_core::job::CleanupState;
use bella_core::lease::LeaseEnd;
use bella_core::machine::{AvailabilityFlag, MachineLifecycle};
use bella_core::protocol::ControllerCommand;
use bella_core::snapshot::Manifest;
use bella_core::store::get_bytes;
use bella_ledger::notes::NoteComparison;
use bella_ledger::{AttemptTarget, LedgerError, RetentionPolicy, notes};
use bella_store::GcReport;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{debug, info, warn};

fn interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period.max(Duration::from_millis(1)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// The frequent sweeps. Each runs on its own interval.
pub(crate) async fn run(app: App) {
    tokio::join!(run_sweeps(&app), run_renewals(&app), run_checkpoints(&app));
}

/// Periodically flush the ledger WAL off the writer mutex with `PASSIVE`
/// checkpoints, escalating to a brief writer-locked `TRUNCATE` once the WAL
/// exceeds [`TRUNCATE_WAL_PAGES`] so continuous heartbeats cannot push the WAL
/// head ahead indefinitely without resetting to frame 1.
async fn run_checkpoints(app: &App) {
    const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10);
    const TRUNCATE_WAL_PAGES: u64 = 4096;
    const TRUNCATE_BUSY_TIMEOUT: Duration = Duration::from_millis(100);
    const SHUTDOWN_TRUNCATE_TIMEOUT: Duration = Duration::from_secs(2);
    const WARN_WAL_PAGES: u64 = 4096;
    const WARN_INTERVAL: Duration = Duration::from_secs(60);

    // Hand checkpointing over to this background task so commits on the writer
    // connection never trigger a multi-second synchronous WAL flush under the
    // writer mutex.
    if let Err(error) = app.db(|ledger| ledger.set_wal_autocheckpoint(0)).await {
        warn!(%error, "could not disable synchronous writer WAL auto-checkpoint");
    }

    let mut tick = interval(CHECKPOINT_INTERVAL);
    // Skip the immediate startup tick.
    tick.tick().await;
    let mut last_blocked_warn: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => {
                let _ = app
                    .db(|ledger| ledger.checkpoint_truncate_bounded(SHUTDOWN_TRUNCATE_TIMEOUT))
                    .await;
                return;
            }
            _ = tick.tick() => {
                match app.db(|ledger| ledger.checkpoint_passive()).await {
                    Ok((wal_pages, _checkpointed_pages)) if wal_pages >= TRUNCATE_WAL_PAGES => {
                        match app
                            .db(|ledger| ledger.checkpoint_truncate_bounded(TRUNCATE_BUSY_TIMEOUT))
                            .await
                        {
                            Ok((busy, after_wal_pages, after_checkpointed_pages)) => {
                                if after_wal_pages >= WARN_WAL_PAGES
                                    && (busy || after_checkpointed_pages < after_wal_pages)
                                {
                                    let now = tokio::time::Instant::now();
                                    if last_blocked_warn.is_none_or(|at| {
                                        now.saturating_duration_since(at) >= WARN_INTERVAL
                                    }) {
                                        warn!(
                                            wal_pages = after_wal_pages,
                                            checkpointed_pages = after_checkpointed_pages,
                                            busy,
                                            "ledger WAL truncate checkpoint could not reset WAL head"
                                        );
                                        last_blocked_warn = Some(now);
                                    }
                                } else {
                                    debug!(
                                        before_wal_pages = wal_pages,
                                        after_wal_pages,
                                        "truncated ledger WAL"
                                    );
                                    last_blocked_warn = None;
                                }
                            }
                            Err(error) => {
                                warn!(%error, "ledger WAL truncate checkpoint failed");
                            }
                        }
                    }
                    Ok(_) => {
                        last_blocked_warn = None;
                    }
                    Err(error) => {
                        warn!(%error, "passive ledger WAL checkpoint failed");
                    }
                }
            }
        }
    }
}

async fn run_renewals(app: &App) {
    let mut authority = interval(app.tuning.authority_renew_interval);
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            _ = authority.tick() => report("authority renewal", renew_authority(app).await),
        }
    }
}

async fn run_sweeps(app: &App) {
    let mut sweep = interval(app.tuning.sweep_interval);
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            _ = sweep.tick() => {
                report("offer expiry", expire_offers(app).await);
                report("liveness", liveness(app).await);
                report("cancellation", cancellations(app).await);
                report("environment leases", environment_leases(app).await);
                report("external reservations", expire_reservations(app).await);
            }
        }
    }
}

/// Search the output of failed jobs, so that the next failure can be
/// compared with them, and note what the owner should know. Compare what
/// passed since with the notes about earlier failures.
/// Starts with those an earlier process left behind.
pub(crate) async fn run_failure_index(app: App) {
    loop {
        // Taken before the query: a job that ends during it is seen next.
        let more = app.job_results.notified();
        match app.db(|ledger| ledger.unindexed_failures(500)).await {
            Ok(jobs) => {
                for job in jobs {
                    if app.shutdown.is_cancelled() {
                        return;
                    }
                    let id = job.clone();
                    let noted = app
                        .db(move |ledger| {
                            if ledger.index_failure(&id)? {
                                ledger.note_for_owner(&id)
                            } else {
                                Ok(0)
                            }
                        })
                        .await;
                    match noted {
                        Ok(0) => {}
                        Ok(noted) => debug!(noted, job_id = %job, "noted for the owner"),
                        Err(error) => warn!(%error, job_id = %job, "failed job not indexed"),
                    }
                }
            }
            Err(error) => warn!(%error, "failed jobs not listed"),
        }
        if let Err(failure) = compare_notes(&app).await {
            warn!(?failure, "notes not compared with what passed");
        }
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            () = more => {}
        }
    }
}

/// Compare the source of each new pass with the source that failed before
/// it, for failures a model has explained.
async fn compare_notes(app: &App) -> Result<(), Failure> {
    loop {
        let due = app.db(|ledger| ledger.notes_to_compare()).await?;
        if due.is_empty() || app.shutdown.is_cancelled() {
            return Ok(());
        }
        compare_each(app, due).await?;
    }
}

async fn compare_each(app: &App, due: Vec<NoteComparison>) -> Result<(), Failure> {
    app.blocking(move |app| {
        let mut manifests: HashMap<Digest, Option<Manifest>> = HashMap::new();
        for one in due {
            for digest in [&one.failed, &one.passed] {
                manifests.entry(digest.clone()).or_insert_with(|| {
                    let bytes = get_bytes(app.store.as_ref(), digest).ok()?;
                    serde_json::from_slice(&bytes).ok()
                });
            }
            let source = |digest| manifests.get(digest).and_then(Option::as_ref);
            let result = source(&one.failed)
                .zip(source(&one.passed))
                .map(|(failed, passed)| notes::compare(failed, passed, &one.names));
            app.ledger.record_comparison(&one, result)?;
        }
        Ok(())
    })
    .await
}

/// Bounded maintenance passes run per GC cycle so a huge backlog catches up
/// without ever holding the SQLite writer lock for long stretches.
const MAX_MAINTENANCE_PASSES: usize = 40;
const MAINTENANCE_YIELD: Duration = Duration::from_millis(25);
const INITIAL_GC_DELAY: Duration = Duration::from_secs(30);

async fn run_maintenance_catchup(app: &App) {
    let mut pairing_codes = 0u64;
    let mut events = 0u64;
    let mut failures = 0u64;
    let mut log_chunks = 0u64;
    let mut artifacts = 0u64;
    let mut attempts_compacted = 0u64;
    let mut log_chunks_compacted = 0u64;
    let mut pages_reclaimed = 0u64;
    let mut passes = 0usize;

    for _ in 0..MAX_MAINTENANCE_PASSES {
        if app.shutdown.is_cancelled() {
            break;
        }
        match app
            .db(|ledger| ledger.maintenance(RetentionPolicy::default()))
            .await
        {
            Ok(report) => {
                let pruned = report.total_pruned();
                if pruned == 0
                    && report.attempts_compacted == 0
                    && report.log_chunks_compacted == 0
                    && report.pages_reclaimed == 0
                {
                    break;
                }
                passes += 1;
                pairing_codes += report.pairing_codes_pruned;
                events += report.events_pruned;
                failures += report.failures_pruned;
                log_chunks += report.log_chunks_pruned;
                artifacts += report.artifacts_pruned;
                attempts_compacted += report.attempts_compacted;
                log_chunks_compacted += report.log_chunks_compacted;
                pages_reclaimed += report.pages_reclaimed;
                let _ = app.db(|ledger| ledger.checkpoint_passive()).await;
                tokio::time::sleep(MAINTENANCE_YIELD).await;
            }
            Err(error) => {
                warn!(%error, passes, "ledger maintenance failed");
                break;
            }
        }
    }

    if passes > 0 {
        let _ = app
            .db(|ledger| {
                ledger.optimize();
                Ok::<_, LedgerError>(())
            })
            .await;
        let _ = app
            .db(|ledger| ledger.checkpoint_truncate_bounded(Duration::from_millis(100)))
            .await;
        info!(
            passes,
            pairing_codes,
            events,
            failures,
            log_chunks,
            artifacts,
            attempts_compacted,
            log_chunks_compacted,
            pages_reclaimed,
            "ledger maintenance finished"
        );
    }
}

/// Garbage collection, on its own task because a pass over a large store
/// takes a while. Maintenance runs first so newly expired artifacts and
/// snapshots become unreferenced and are reclaimed in the same cycle.
pub(crate) async fn run_gc(app: App) {
    let period = app.tuning.gc_interval.max(Duration::from_millis(1));
    let first = period.min(INITIAL_GC_DELAY);
    let mut due = tokio::time::interval_at(tokio::time::Instant::now() + first, period);
    due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            _ = due.tick() => {
                run_maintenance_catchup(&app).await;
                if app.shutdown.is_cancelled() {
                    return;
                }
                if let Err(failure) = collect_garbage(&app).await {
                    warn!(?failure, "object garbage collection failed");
                }
            }
        }
    }
}

fn report(sweep: &str, result: Result<(), LedgerError>) {
    if let Err(error) = result {
        warn!(sweep, %error, "sweep failed");
    }
}

/// Withdraw offers nobody answered in time and tell their workers.
async fn expire_offers(app: &App) -> Result<(), LedgerError> {
    let now = app.now();
    // Skip acquiring the exclusive SQLite writer lock when nothing is due.
    if !app
        .db(move |ledger| ledger.has_expiring_offers(now))
        .await?
    {
        return Ok(());
    }
    let expired = app.db(move |ledger| ledger.expire_offers(now)).await?;
    if expired.is_empty() {
        return Ok(());
    }
    for target in expired {
        info!(
            job_id = %target.job_id,
            attempt_id = %target.attempt.attempt_id,
            generation = target.attempt.generation,
            machine_id = %target.machine_id,
            "offer expired; job queued again"
        );
        app.note_rejection(
            &target.job_id,
            &target.machine_id,
            bella_scheduler::OfferSetback::Expired,
        );
        let adaptive_update = lock(&app.adaptive).record_unresponsive(
            &target.machine_id,
            "offer expired unanswered",
            now,
        );
        if let Some(record) = adaptive_update {
            warn!(
                machine_id = %target.machine_id,
                cpu_scale_bps = record.cpu_scale_bps,
                "lowered adaptive load cap after expired offer"
            );
            app.save_adaptive(record).await;
        }
        let revoke = ControllerCommand::Revoke {
            attempt: target.attempt,
            reason: "the offer expired".into(),
        };
        // A machine that is gone learns of it when it reconciles.
        let _ = app.hub.send(&target.machine_id, revoke, app.epoch, now);
    }
    app.changed();
    Ok(())
}

/// Renew the execution authority of every started attempt on a machine
/// that can be told about it.
async fn renew_authority(app: &App) -> Result<(), LedgerError> {
    let before = app.now().plus(AUTHORITY_WINDOW);
    // Avoid acquiring the global SQLite writer lock on idle 10s ticks.
    if !app
        .db(move |ledger| ledger.has_due_authorities(before))
        .await?
    {
        return Ok(());
    }
    let epoch = app.epoch;
    let shared = app.clone();
    let renewed = app
        .db(move |ledger| {
            ledger
                .renew_due_authorities(before, epoch, |machine| shared.hub.ready(machine).is_some())
        })
        .await?;
    for due in renewed {
        let target = due.target;
        let authority = due.authority;
        debug!(
            job_id = %target.job_id,
            attempt_id = %target.attempt.attempt_id,
            generation = target.attempt.generation,
            machine_id = %target.machine_id,
            valid_until = authority.valid_until.0,
            "authority renewed"
        );
        let renew = ControllerCommand::RenewAuthority {
            attempt: target.attempt,
            authority,
        };
        let _ = app.hub.send(&target.machine_id, renew, epoch, app.now());
    }
    Ok(())
}

/// Flag machines that have gone quiet. Stale machines get no new offers;
/// unreachable ones also have their attempts marked uncertain. Neither
/// releases anything: silence proves nothing about the processes.
async fn liveness(app: &App) -> Result<(), LedgerError> {
    let now = app.now();
    let stale_after = app.tuning.telemetry_stale_after;
    let unreachable_after = app.tuning.unreachable_after;
    let started_at = app.started_at;
    let shared = app.clone();
    let frames = app.hub.last_frames();
    let changed = app
        .db(move |ledger| {
            let mut changed = false;
            for view in ledger.machine_liveness()? {
                if view.lifecycle != MachineLifecycle::Ready {
                    continue;
                }
                // A machine that has never connected has nothing to lose
                // contact with.
                let Some(recorded) = view.last_seen_at else {
                    continue;
                };
                // A frame that arrived but waits behind others to be
                // handled still shows the machine is there.
                let seen = frames
                    .get(&view.id)
                    .map_or(recorded, |&frame| recorded.max(frame));
                // Machines get a full window to come back after a
                // controller restart before they are flagged. Never penalize
                // adaptive load caps for workers that have not yet reconnected
                // after a controller restart (`seen <= started_at`).
                let heard_since_start = seen > started_at;
                let silent = now.since(seen.max(started_at));
                let stale = silent >= stale_after;
                let unreachable = silent >= unreachable_after;
                let flagged_stale = view.has_stale_flag;
                let flagged_unreachable = view.has_unreachable_flag;
                if stale || unreachable {
                    let mut out = lock(&shared.out_of_contact);
                    if !out.contains(&view.id) {
                        out.insert(view.id.clone());
                    }
                }
                if stale && !flagged_stale {
                    changed |= ledger.set_machine_condition(&view.id, AvailabilityFlag::Stale, true)?;
                    warn!(machine_id = %view.id, silent_ms = silent.as_millis() as u64, "machine is stale: no new offers");
                    if view.has_held_attempts && heard_since_start {
                        let reason = format!(
                            "heartbeat went stale ({}ms silent) while running work",
                            silent.as_millis() as u64
                        );
                        if let Some(record) = lock(&shared.adaptive).record_unresponsive(&view.id, reason, now) {
                            warn!(
                                machine_id = %view.id,
                                cpu_scale_bps = record.cpu_scale_bps,
                                "lowered adaptive load cap after worker went stale under load"
                            );
                            ledger.save_machine_adaptation(&record)?;
                        }
                    }
                }
                if unreachable && !flagged_unreachable {
                    changed |=
                        ledger.set_machine_condition(&view.id, AvailabilityFlag::Unreachable, true)?;
                    warn!(
                        machine_id = %view.id,
                        silent_ms = silent.as_millis() as u64,
                        has_held_attempts = view.has_held_attempts,
                        "machine is unreachable: its reservations stay held and its attempts are uncertain"
                    );
                    if view.has_held_attempts && heard_since_start {
                        let reason = format!(
                            "machine became unreachable ({}ms silent) while running work",
                            silent.as_millis() as u64
                        );
                        if let Some(record) = lock(&shared.adaptive).record_unresponsive(&view.id, reason, now) {
                            warn!(
                                machine_id = %view.id,
                                cpu_scale_bps = record.cpu_scale_bps,
                                "lowered adaptive load cap after worker became unreachable under load"
                            );
                            ledger.save_machine_adaptation(&record)?;
                        }
                    }
                }
                if !stale && view.connected && (flagged_stale || flagged_unreachable) {
                    // Heard from again, but the flags were not cleared by a
                    // heartbeat (they date from before a restart).
                    changed |= ledger.set_machine_condition(&view.id, AvailabilityFlag::Stale, false)?;
                    changed |=
                        ledger.set_machine_condition(&view.id, AvailabilityFlag::Unreachable, false)?;
                    lock(&shared.out_of_contact).remove(&view.id);
                }
            }
            Ok(changed)
        })
        .await?;
    if changed {
        app.changed();
    }
    Ok(())
}

/// Send `Cancel` for a started attempt whose job is being cancelled, now.
pub(crate) async fn send_cancel(app: &App, target: &AttemptTarget, reason: &str) {
    let machine = target.machine_id.clone();
    let grace_secs = match app.db(move |ledger| ledger.machine_policy(&machine)).await {
        Ok(policy) => policy.cleanup_grace_secs,
        Err(_) => bella_core::defaults::TERMINATE_GRACE.as_secs(),
    };
    let cancel = ControllerCommand::Cancel {
        attempt: target.attempt.clone(),
        reason: reason.to_string(),
        grace_secs,
    };
    let now = app.now();
    let sent = app.hub.send(&target.machine_id, cancel, app.epoch, now);
    info!(
        job_id = %target.job_id,
        attempt_id = %target.attempt.attempt_id,
        generation = target.attempt.generation,
        machine_id = %target.machine_id,
        delivered = sent.is_ok(),
        "cancel requested"
    );
    let mut pending = lock(&app.pending_cancels);
    let entry = pending
        .entry(target.attempt.attempt_id.clone())
        .or_insert_with(|| PendingCommand {
            target: target.clone(),
            reason: reason.to_string(),
            last_sent: None,
        });
    if sent.is_ok() {
        entry.last_sent = Some(now);
    }
}

/// Keep sending `Cancel` until the attempt reports that it is cleaning up
/// or its reservation is released. A worker that reconnects in between is
/// also told to abort by its reconcile verdict.
async fn cancellations(app: &App) -> Result<(), LedgerError> {
    let pending: Vec<PendingCommand> = lock(&app.pending_cancels).values().cloned().collect();
    let now = app.now();
    for command in pending {
        let attempt_id = command.target.attempt.attempt_id.clone();
        let id = attempt_id.clone();
        let settled = match app.db(move |ledger| ledger.attempt(&id)).await {
            Ok(record) => !record.held || record.cleanup > CleanupState::Requested,
            Err(LedgerError::NotFound(_)) => true,
            Err(error) => return Err(error),
        };
        if settled {
            lock(&app.pending_cancels).remove(&attempt_id);
            continue;
        }
        let due = command
            .last_sent
            .is_none_or(|sent| now.since(sent) >= app.tuning.command_resend_interval);
        if due && app.hub.ready(&command.target.machine_id).is_some() {
            send_cancel(app, &command.target, &command.reason).await;
        }
    }
    Ok(())
}

/// Ask for an environment to finish and tell its worker. Its resources stay
/// reserved until the worker's release proof arrives.
pub(crate) async fn finish_environment(
    app: &App,
    environment: &EnvironmentId,
    reason: &str,
) -> Result<EnvironmentView, LedgerError> {
    let id = environment.clone();
    let text = reason.to_string();
    let finish = app
        .db(move |ledger| ledger.request_environment_finish(&id, &text))
        .await?;
    if let Some(target) = finish.target {
        send_finish(app, &target, reason);
    }
    app.changed();
    Ok(finish.environment)
}

fn send_finish(app: &App, target: &AttemptTarget, reason: &str) {
    let now = app.now();
    let command = ControllerCommand::FinishEnvironment {
        attempt: target.attempt.clone(),
        reason: reason.to_string(),
    };
    let sent = app.hub.send(&target.machine_id, command, app.epoch, now);
    info!(
        job_id = %target.job_id,
        attempt_id = %target.attempt.attempt_id,
        generation = target.attempt.generation,
        machine_id = %target.machine_id,
        delivered = sent.is_ok(),
        reason,
        "environment finish requested"
    );
    if sent.is_ok() {
        lock(&app.finish_sent).insert(target.attempt.attempt_id.clone(), now);
    }
}

fn lease_end_reason(end: LeaseEnd) -> &'static str {
    match end {
        LeaseEnd::IdleTimeout => "the environment was idle for its whole idle timeout",
        LeaseEnd::LeaseExpired => "the environment's lease expired",
        LeaseEnd::MaxLifetime => "the environment reached its maximum lifetime",
    }
}

/// Finish environments whose lease has ended, and keep telling the worker
/// of every environment that is finishing until it lets go.
async fn environment_leases(app: &App) -> Result<(), LedgerError> {
    if !app.db(|ledger| ledger.has_live_environments()).await? {
        lock(&app.finish_sent).clear();
        return Ok(());
    }
    let now = app.now();
    let expired = app
        .db(move |ledger| ledger.expired_environments(now))
        .await?;
    for due in expired {
        finish_environment(app, &due.environment.id, lease_end_reason(due.reason)).await?;
    }

    let live = app.db(|ledger| ledger.environments(false)).await?;
    let finishing: Vec<&EnvironmentView> = live
        .iter()
        .filter(|environment| environment.state == EnvironmentState::Finishing)
        .collect();
    let attempts: HashSet<&AttemptId> = finishing.iter().map(|e| &e.attempt_id).collect();
    lock(&app.finish_sent).retain(|attempt, _| attempts.contains(attempt));
    for environment in finishing {
        let last = lock(&app.finish_sent).get(&environment.attempt_id).copied();
        let due = last.is_none_or(|sent| now.since(sent) >= app.tuning.command_resend_interval);
        if !due || app.hub.ready(&environment.machine_id).is_none() {
            continue;
        }
        let id = environment.id.clone();
        let finish = app
            .db(move |ledger| ledger.request_environment_finish(&id, "finish requested"))
            .await?;
        if let Some(target) = finish.target {
            send_finish(app, &target, "finish requested");
        }
    }
    Ok(())
}

/// Expire external machine reservations whose lease deadline has passed and
/// wake the scheduler so queued jobs can claim the freed capacity.
async fn expire_reservations(app: &App) -> Result<(), LedgerError> {
    let now = app.now();
    if !app
        .db(move |ledger| ledger.has_expiring_reservations(now))
        .await?
    {
        return Ok(());
    }
    let expired = app
        .db(move |ledger| ledger.expire_reservations(now))
        .await?;
    if expired.is_empty() {
        return Ok(());
    }
    for reservation in expired {
        info!(
            reservation_id = %reservation.id,
            machine_id = %reservation.machine_id,
            machine_name = %reservation.machine_name,
            "external reservation expired; capacity returned to fleet"
        );
    }
    app.changed();
    Ok(())
}

/// Delete objects that nothing refers to and that are older than the grace
/// period. Live objects are the manifests of snapshots still in use, every
/// object those manifests list, and every recorded artifact. When a live
/// manifest cannot be read the pass collects nothing and fails, because
/// the objects it lists cannot be identified.
///
/// Snapshot registration and job submission are held off while this runs,
/// so neither can come to rely on an object this pass is about to remove:
/// they either see it gone and refuse, or commit first and make it live.
/// Minimal manifest view used during garbage collection so scanning thousands
/// of live manifests skips allocating every file's path, symlink target, and
/// metadata strings.
#[derive(Deserialize)]
struct ManifestDigestsOnly {
    roots: Vec<RootDigestsOnly>,
}

#[derive(Deserialize)]
struct RootDigestsOnly {
    entries: Vec<EntryDigestOnly>,
}

#[derive(Deserialize)]
struct EntryDigestOnly {
    #[serde(default)]
    digest: Option<Digest>,
}

pub(crate) async fn collect_garbage(app: &App) -> Result<GcReport, Failure> {
    let _exclusive = app.gc_gate.write().await;
    lock(&app.complete_snapshots).clear();
    let grace = app.tuning.gc_grace;
    let report = app
        .blocking(move |app| {
            let roots = app.ledger.live_digests()?;
            let mut live: HashSet<Digest> = roots.artifacts.into_iter().collect();
            live.extend(roots.compared_manifests);
            for manifest_digest in roots.snapshot_manifests {
                let parsed = get_bytes(app.store.as_ref(), &manifest_digest)
                    .map_err(|error| error.to_string())
                    .and_then(|bytes| {
                        serde_json::from_slice::<ManifestDigestsOnly>(&bytes)
                            .map_err(|error| error.to_string())
                    });
                match parsed {
                    Ok(manifest) => {
                        for root in manifest.roots {
                            for entry in root.entries {
                                if let Some(digest) = entry.digest {
                                    live.insert(digest);
                                }
                            }
                        }
                    }
                    Err(error) => {
                        // Its files cannot be named, so nothing can be told
                        // apart from them: collecting now could delete the
                        // source of a live snapshot. Collect nothing.
                        return Err(Failure::internal(format!(
                            "live snapshot manifest {manifest_digest} could not be read ({error}); \
                             no objects were collected"
                        )));
                    }
                }
                live.insert(manifest_digest);
            }
            let report = app.store.gc(&|digest| live.contains(digest), grace)?;
            bella_store::shrink_pools();
            Ok(report)
        })
        .await?;
    info!(
        removed = report.objects_removed,
        live = report.objects_live,
        in_grace = report.objects_in_grace,
        temps_removed = report.temps_removed,
        bytes_freed = report.bytes_freed,
        failed = report.failed,
        "object garbage collection finished"
    );
    Ok(report)
}
