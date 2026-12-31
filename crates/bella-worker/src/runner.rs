//! The attempt runner: one thread per started attempt, from `Preparing` to
//! the release proof, plus the cleanup pass shared with recovery and with
//! the retry of quarantined attempts.
//!
//! Every state change is journaled, together with the event that reports
//! it, before the runner acts on it.

use crate::SYSTEM_STEP;
use crate::collect;
use crate::core::{AttemptHandle, Core, StopReason, describe_incompatibilities, scope_limits};
use crate::env;
use crate::readiness;
use crate::shim::{
    self, AttemptResumeState, RESUME_STATE_VERSION, ShimExit, ShimSpec, StepShimMeta,
};
use crate::spool::{AttemptLogs, LogWatch, Pump};
use bella_contain::{Child, ExitInfo, LimitHits, Limits, Membership, ProcessSpec, Scope};
use bella_core::ids::Digest;
use bella_core::job::{CleanupState, CommandSpec, Outcome, ReadinessProbe, StepKind, StepSpec};
use bella_core::machine::MachinePolicy;
use bella_core::measurement::MeasurementCoverage;
use bella_core::protocol::{
    ArtifactKind, AttemptEvent, AttemptRef, Endpoint, LocalAttemptState, LogStream, Offer,
    ReleaseProof, ScopeIdentity, StepState, UsageSummary,
};
use bella_core::snapshot::Manifest;
use bella_core::store::{ObjectStore, StoreError};
use bella_core::{AttemptId, UnixMillis};
use bella_journal::{AttemptRecord, JournalError, JournalTx};
use bella_materialize::MaterializeError;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Most files collected as artifacts and test reports of one attempt.
const MAX_COLLECTED_FILES: usize = 10_000;
/// Source objects fetched from the controller at once while preparing.
const PREFETCH_THREADS: usize = 16;
/// How long a stopped process may take to be reaped after its scope was
/// killed, and how long output pipes are read after the scope is empty.
const REAP_LIMIT: Duration = Duration::from_secs(2);
/// Longest a single readiness command may run.
const PROBE_COMMAND_LIMIT: Duration = Duration::from_secs(30);
/// Minimum average CPU rate (in milli-CPUs; 20 = 2% of one core) over a sample
/// window that counts as active work and resets `no_output_timeout`.
const NO_OUTPUT_ACTIVE_CPU_MILLI: u64 = 20;
/// Bounds for how often `no_output_timeout` samples containment CPU usage.
const NO_OUTPUT_CPU_SAMPLE_MIN: Duration = Duration::from_millis(250);
const NO_OUTPUT_CPU_SAMPLE_MAX: Duration = Duration::from_secs(2);

/// After measuring a workspace, rest this many times as long as it took.
/// Listing some 100 000 files again and again takes more from the disk than
/// a build does.
const DISK_CHECK_REST: u32 = 50;

/// A step that did nothing for less than this is not reported as idle.
const IDLE_REPORTED: Duration = Duration::from_secs(60);

/// Grace for a shim's exit file to become visible once its PID disappears from
/// the containment scope before treating the shim as forcibly killed.
const SHIM_EXIT_GRACE: Duration = Duration::from_millis(250);

/// Start the runner thread of an attempt whose start permit is fresh.
pub(crate) fn launch(core: &Arc<Core>, handle: Arc<AttemptHandle>) {
    let name = format!("bella-run-{}", short_id(handle.id()));
    let thread_core = core.clone();
    let thread_handle = handle.clone();
    let spawned = std::thread::Builder::new().name(name).spawn(move || {
        let mut run = Run::new(&thread_core, &thread_handle);
        let outcome = run.execute();
        if run.is_detaching() {
            run.detach();
        } else {
            run.conclude(outcome);
        }
        thread_handle.busy.store(false, Ordering::SeqCst);
    });
    match spawned {
        Ok(thread) => core.adopt_thread(thread),
        Err(error) => {
            // Nothing ran and nothing was created: report and release.
            let mut run = Run::new(core, &handle);
            run.conclude(Outcome::InfraInterrupted {
                detail: format!("the worker could not start a thread for the attempt: {error}"),
            });
            handle.busy.store(false, Ordering::SeqCst);
        }
    }
}

/// Resume a same-boot attempt that was running under detached step shims
/// before the worker daemon restarted.
pub(crate) fn resume(core: &Arc<Core>, record: AttemptRecord, resume_state: AttemptResumeState) {
    let attempt = record.attempt.clone();
    let spool_dir = core.logs.attempt_dir(&attempt.attempt_id);
    let policy = core.policy();
    let limits = scope_limits(
        &record.offer.reservation,
        &policy,
        &core.inventory.borrow().hardware,
    );

    // Re-adopt the containment scope (if one was journaled).
    let adopted_scope = match &record.scope {
        Some(identity) => match core.containment.adopt(identity) {
            Ok(Some(mut scope)) => {
                let _ = scope.set_limits(&limits);
                Some(scope)
            }
            Ok(None) => {
                // On Windows a scope dropped cleanly between steps (0 active
                // processes) ends its keeper. Check whether any step was still
                // active without a recorded exit file; if so, the scope died
                // unexpectedly and we must interrupt and clean up.
                let active_without_exit = record.steps.iter().any(|(step, info)| {
                    matches!(info.state, StepState::Running | StepState::Ready)
                        && shim::read_step_exit(&shim::step_exit_path(&spool_dir, step)).is_none()
                });
                if active_without_exit {
                    recover(
                        core,
                        record,
                        "the worker restarted while the attempt was running, and its containment scope was no longer alive",
                        None,
                    );
                    return;
                }
                None
            }
            Err(error) => {
                tracing::warn!(attempt = %attempt.attempt_id, %error, "could not re-adopt scope for live resume; falling back to recovery");
                recover(
                    core,
                    record,
                    "the worker restarted while the attempt was running; its scope could not be re-adopted, so it was stopped",
                    None,
                );
                return;
            }
        },
        None => None,
    };

    let handle = AttemptHandle::new(record.offer.clone(), record.state);
    handle.busy.store(true, Ordering::SeqCst);
    handle.resumable.store(true, Ordering::SeqCst);
    if resume_state.started {
        handle.mark_started(UnixMillis(resume_state.started_at_ms));
        handle.observations().resumed();
    }
    *handle
        .scope
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = adopted_scope;
    core.cache
        .pin(handle.id(), [handle.offer.manifest_digest.clone()]);
    let restored_caches =
        core.workspace_caches
            .restore(handle.id(), &resume_state.caches, &record.offer.spec.caches);
    let restored_cache_env = if resume_state.cache_env.is_empty() {
        restored_caches.env_vars
    } else {
        resume_state.cache_env.clone()
    };
    handle.observations().mounted(
        restored_caches.warm,
        restored_caches.cold,
        restored_caches.mounted_paths,
    );
    if let Some(authority) = &record.authority {
        core.sync_shim_deadline(handle.id(), authority);
    }
    let logs = core.logs.open_live(
        &attempt,
        &core.journal,
        record.offer.spec.outputs.max_log_bytes,
    );
    core.insert_handle(handle.clone());
    if record.last_event_seq > record.acked_event_seq {
        core.events_pending(handle.id());
    }

    let name = format!("bella-resume-{}", short_id(handle.id()));
    let thread_core = core.clone();
    let thread_handle = handle.clone();
    let spawned = std::thread::Builder::new().name(name).spawn(move || {
        let mut run = Run::from_resume(
            &thread_core,
            &thread_handle,
            &record,
            resume_state,
            restored_cache_env,
            logs,
        );
        let outcome = run.execute_resumed(record.state);
        if run.is_detaching() {
            run.detach();
        } else {
            run.conclude(outcome);
        }
        thread_handle.busy.store(false, Ordering::SeqCst);
    });
    if let Err(error) = spawned {
        tracing::error!(attempt = %attempt.attempt_id, %error, "could not spawn resume thread");
        let mut run = Run::new(core, &handle);
        run.conclude(Outcome::InfraInterrupted {
            detail: format!("the worker could not start a thread to resume the attempt: {error}"),
        });
        handle.busy.store(false, Ordering::SeqCst);
    } else if let Ok(thread) = spawned {
        core.adopt_thread(thread);
    }
}

/// Resume a same-boot attempt that was authorised or preparing before any
/// containment scope or process was created.
pub(crate) fn resume_unspawned(core: &Arc<Core>, record: AttemptRecord) {
    let handle = AttemptHandle::new(record.offer.clone(), record.state);
    handle.busy.store(true, Ordering::SeqCst);
    handle.resumable.store(true, Ordering::SeqCst);
    core.cache
        .pin(handle.id(), [handle.offer.manifest_digest.clone()]);
    if let Some(authority) = &record.authority {
        core.sync_shim_deadline(handle.id(), authority);
    }
    core.insert_handle(handle.clone());
    if record.last_event_seq > record.acked_event_seq {
        core.events_pending(handle.id());
    }

    let name = format!("bella-resume-{}", short_id(handle.id()));
    let thread_core = core.clone();
    let thread_handle = handle.clone();
    let spawned = std::thread::Builder::new().name(name).spawn(move || {
        let mut run = Run::new(&thread_core, &thread_handle);
        if let Some(workspace) = &record.workspace {
            let ws = PathBuf::from(workspace);
            run.src = ws.join("src");
            run.tmp = ws.join("tmp");
            run.workspace = ws;
        }
        let outcome = run.execute_resumed_unspawned(record.state);
        if run.is_detaching() {
            run.detach();
        } else {
            run.conclude(outcome);
        }
        thread_handle.busy.store(false, Ordering::SeqCst);
    });
    match spawned {
        Ok(thread) => core.adopt_thread(thread),
        Err(error) => {
            let mut run = Run::new(core, &handle);
            run.conclude(Outcome::InfraInterrupted {
                detail: format!(
                    "the worker could not start a thread to resume the attempt: {error}"
                ),
            });
            handle.busy.store(false, Ordering::SeqCst);
        }
    }
}

/// Settle an attempt found in the journal at startup: report it as
/// interrupted unless it already has an outcome, then clean it up.
///
/// `proven` is how the absence of processes is known when no scope of the
/// current boot is on record (a reboot, or no scope was ever created).
pub(crate) fn recover(core: &Arc<Core>, record: AttemptRecord, detail: &str, proven: Option<&str>) {
    let attempt = record.attempt.clone();
    let handle = AttemptHandle::new(record.offer.clone(), record.state);
    handle.busy.store(true, Ordering::SeqCst);
    core.insert_handle(handle.clone());
    let logs = core.logs.open(&attempt, &core.journal);
    logs.system(SYSTEM_STEP, &format!("[builderella] {detail}"));

    let journaled = core.tx(|tx| {
        let id = &attempt.attempt_id;
        let current = tx
            .attempt(id)?
            .ok_or_else(|| JournalError::NotFound(id.clone()))?;
        if current.outcome.is_none() {
            let outcome = Outcome::InfraInterrupted {
                detail: detail.to_string(),
            };
            let usage = current.usage.clone().unwrap_or_default();
            if tx.record_outcome(id, &outcome, &usage)? {
                tx.append_event(&attempt, AttemptEvent::Exited { outcome, usage })?;
            }
        }
        crate::core::stop_recorded_steps(tx, &attempt, &current.steps)?;
        if !matches!(
            current.state,
            LocalAttemptState::Cleaning | LocalAttemptState::Quarantined
        ) {
            tx.set_state(id, LocalAttemptState::Cleaning)?;
        }
        Ok(current.state)
    });
    match journaled {
        Ok(LocalAttemptState::Quarantined) => handle.set_state(LocalAttemptState::Quarantined),
        Ok(_) => handle.set_state(LocalAttemptState::Cleaning),
        Err(error) => {
            tracing::error!(attempt = %attempt.attempt_id, %error, "could not journal the recovery of an attempt");
        }
    }
    core.events_pending(&attempt.attempt_id);
    // Run startup cleanup on a background thread so deleting large workspaces
    // (such as `node_modules` on Windows) never blocks the worker from
    // connecting and reconciling with the controller. The handle stays
    // registered in `Cleaning`/`Quarantined` with `busy = true` until cleanup
    // finishes and releases the reservation.
    let thread_core = core.clone();
    let thread_handle = handle.clone();
    let owned_proven = proven.map(str::to_string);
    let spawned = std::thread::Builder::new()
        .name(format!("bella-recover-{}", short_id(handle.id())))
        .spawn(move || {
            finish_cleanup(&thread_core, &thread_handle, &[], owned_proven.as_deref());
            thread_handle.busy.store(false, Ordering::SeqCst);
        });
    match spawned {
        Ok(thread) => core.adopt_thread(thread),
        Err(error) => {
            tracing::warn!(
                attempt = %attempt.attempt_id,
                %error,
                "could not spawn recovery cleanup thread; running synchronously"
            );
            finish_cleanup(core, &handle, &[], proven);
            handle.busy.store(false, Ordering::SeqCst);
        }
    }
}

/// Try the cleanup of a quarantined attempt again, on a thread of its own.
/// The caller has set `handle.busy`.
pub(crate) fn retry_cleanup(core: &Arc<Core>, handle: Arc<AttemptHandle>) {
    let thread_core = core.clone();
    let thread_handle = handle.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("bella-clean-{}", short_id(handle.id())))
        .spawn(move || {
            finish_cleanup(&thread_core, &thread_handle, &[], None);
            thread_handle.busy.store(false, Ordering::SeqCst);
        });
    match spawned {
        Ok(thread) => core.adopt_thread(thread),
        Err(_) => handle.busy.store(false, Ordering::SeqCst),
    }
}

/// The object cache as one attempt's materialization sees it: once the
/// attempt is told to stop, no further object is opened, so a long
/// materialization ends at the next file instead of running to completion.
struct StopAware<'a> {
    store: &'a dyn ObjectStore,
    handle: &'a AttemptHandle,
}

impl ObjectStore for StopAware<'_> {
    fn contains(&self, digest: &Digest) -> Result<bool, StoreError> {
        self.store.contains(digest)
    }

    fn put(
        &self,
        reader: &mut dyn std::io::Read,
        expected: Option<&Digest>,
    ) -> Result<(Digest, u64), StoreError> {
        self.store.put(reader, expected)
    }

    fn open(&self, digest: &Digest) -> Result<Box<dyn std::io::Read + Send>, StoreError> {
        if self.handle.stop_reason().is_some() {
            return Err(StoreError::Unavailable(
                "the attempt is stopping".to_string(),
            ));
        }
        self.store.open(digest)
    }

    fn size(&self, digest: &Digest) -> Result<Option<u64>, StoreError> {
        self.store.size(digest)
    }

    fn verifies_on_open(&self) -> bool {
        self.store.verifies_on_open()
    }

    fn read_small_verified(
        &self,
        digest: &Digest,
        expected_len: u64,
        out: &mut [u8],
    ) -> Option<Result<usize, StoreError>> {
        if self.handle.stop_reason().is_some() {
            return Some(Err(StoreError::Unavailable(
                "the attempt is stopping".to_string(),
            )));
        }
        self.store.read_small_verified(digest, expected_len, out)
    }
}

/// The random tail of an attempt id: short enough for a workspace path.
fn short_id(id: &AttemptId) -> &str {
    let text = id.as_str();
    &text[text.len().saturating_sub(12)..]
}

/// A scope name for an attempt: unique per attempt, `[a-z0-9_-]` only.
fn scope_name(id: &AttemptId) -> String {
    id.as_str()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn exit_code(exit: &ExitInfo) -> Option<i32> {
    exit.code.or(exit.signal.map(|signal| 128 + signal))
}

/// One pass over what must be true before an attempt is released: its
/// scope stopped, verified empty and removed, its output pipes drained and
/// its workspace gone. `Err` names exactly what is left.
fn cleanup_pass(
    core: &Arc<Core>,
    handle: &AttemptHandle,
    pumps: &[Pump],
    proven: Option<&str>,
) -> Result<(ReleaseProof, bool), String> {
    let record = core
        .journal
        .attempt(handle.id())
        .map_err(|error| format!("the journal could not be read: {error}"))?
        .ok_or_else(|| "the attempt is missing from the journal".to_string())?;
    let policy = core.policy();
    let grace = handle
        .stop_grace()
        .unwrap_or(Duration::from_secs(policy.cleanup_grace_secs));

    let mut guard = handle
        .scope
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut gone = None;
    if guard.is_none()
        && let Some(identity) = &record.scope
    {
        // A scope of this boot that this process holds no handle to.
        match core.containment.adopt(identity) {
            Ok(Some(scope)) => *guard = Some(scope),
            Ok(None) => gone = Some(format!("scope `{}` no longer exists", identity.name)),
            Err(error) => {
                return Err(format!(
                    "scope `{}` could not be re-adopted: {error}",
                    identity.name
                ));
            }
        }
    }
    let method = match guard.as_mut() {
        Some(scope) => {
            let name = scope.identity().name;
            match bella_contain::stop_scope(scope.as_mut(), grace, core.tuning.kill_wait) {
                Ok(Membership::Empty) => {}
                Ok(Membership::Alive(count)) => {
                    return Err(format!(
                        "{count} process(es) of the attempt are still alive in scope `{name}` after a forced kill"
                    ));
                }
                Ok(Membership::Unknown) => {
                    return Err(format!(
                        "the containment adapter cannot tell whether scope `{name}` is empty"
                    ));
                }
                Err(error) => {
                    return Err(format!("scope `{name}` could not be stopped: {error}"));
                }
            }
            handle.scope_stopped();
            if let Ok(usage) = scope.usage() {
                handle.record_usage(usage, core.clock.now());
            }
            match guard.take() {
                Some(scope) => scope
                    .destroy()
                    .map_err(|error| format!("scope `{name}` could not be removed: {error}"))?,
                None => String::new(),
            }
        }
        None => match (gone, proven) {
            (Some(gone), _) => gone,
            (None, Some(proven)) => proven.to_string(),
            (None, None) => "no containment scope was created for the attempt".to_string(),
        },
    };
    drop(guard);

    // With the scope empty every pipe reaches its end; also tell any
    // file-tailing pumps (from detached shims) to drain to EOF and exit.
    let deadline = Instant::now() + REAP_LIMIT;
    for pump in pumps {
        pump.finish_tail(None);
    }
    for pump in pumps {
        pump.wait_until(deadline);
    }

    // A large workspace may take minutes to delete after its scope is empty.
    // Keep a quarantined attempt's reason visible until a retry actually succeeds.
    let reported_stopped = record.state == LocalAttemptState::Cleaning
        && report_processes_stopped(core, handle, &method);

    // Return mounted persistent workspace caches to their slot pool after the
    // scope is proven empty and before the attempt workspace is removed.
    core.workspace_caches.release(handle.id(), true)?;

    if let Some(workspace) = &record.workspace {
        let path = Path::new(workspace);
        match bella_materialize::remove_tree(path) {
            Ok(()) => {}
            // Files a job's containers left owned by another user (root) on Linux.
            #[cfg(target_os = "linux")]
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                crate::reclaim::reclaim_workspace(path).map_err(|reason| {
                    format!("the workspace could not be removed: {error}; {reason}")
                })?;
                tracing::info!(workspace = %path.display(), "took back files owned by another user");
                bella_materialize::remove_tree(path).map_err(|error| {
                    format!("the workspace could not be removed after taking it back: {error}")
                })?;
            }
            Err(error) => return Err(format!("the workspace could not be removed: {error}")),
        }
        if path.exists() {
            return Err("the workspace still exists after it was removed".to_string());
        }
    }
    let proof = ReleaseProof {
        scope_empty: true,
        workspace_removed: true,
        method,
    };
    Ok((proof, reported_stopped))
}

fn report_processes_stopped(core: &Core, handle: &AttemptHandle, method: &str) -> bool {
    match core.tx(|tx| {
        tx.append_event(
            &handle.attempt,
            AttemptEvent::Cleanup {
                state: CleanupState::ProcessesStopped,
                detail: method.to_owned(),
            },
        )
    }) {
        Ok(_) => {
            core.events_pending(handle.id());
            true
        }
        Err(error) => {
            tracing::warn!(attempt = %handle.id(), %error, "could not journal process cleanup before workspace removal");
            false
        }
    }
}

/// Run a cleanup pass and journal its result: a release with its proof, or
/// a quarantine with the exact thing that is left. A quarantined attempt
/// keeps its reservation; the protection loop calls this again later.
pub(crate) fn finish_cleanup(
    core: &Arc<Core>,
    handle: &Arc<AttemptHandle>,
    pumps: &[Pump],
    proven: Option<&str>,
) {
    let attempt = &handle.attempt;
    let id = handle.id();
    let failure = match cleanup_pass(core, handle, pumps, proven) {
        Ok((proof, reported_stopped)) => {
            let released = core.tx(|tx| {
                let record = tx
                    .attempt(id)?
                    .ok_or_else(|| JournalError::NotFound(id.clone()))?;
                if record.state == LocalAttemptState::Quarantined {
                    tx.set_state(id, LocalAttemptState::Cleaning)?;
                }
                if !reported_stopped {
                    tx.append_event(
                        attempt,
                        AttemptEvent::Cleanup {
                            state: CleanupState::ProcessesStopped,
                            detail: proof.method.clone(),
                        },
                    )?;
                }
                tx.append_event(
                    attempt,
                    AttemptEvent::Cleanup {
                        state: CleanupState::CleanupComplete,
                        detail: "the workspace was removed".to_string(),
                    },
                )?;
                tx.release(attempt, proof.clone())?;
                Ok(())
            });
            match released {
                Ok(()) => {
                    handle.clear_quarantine();
                    core.released(handle);
                    return;
                }
                Err(error) => format!("the release could not be journaled: {error}"),
            }
        }
        Err(reason) => reason,
    };

    const QUARANTINE_WARN_EVERY: u32 = 30;
    let (reason_changed, retries) = handle.record_quarantine_failure(failure.clone());
    if reason_changed || retries % QUARANTINE_WARN_EVERY == 0 {
        tracing::warn!(
            attempt = %id,
            reason = %failure,
            retries,
            "cleanup could not be verified; the attempt stays quarantined"
        );
    } else {
        tracing::debug!(
            attempt = %id,
            reason = %failure,
            retries,
            "cleanup still could not be verified; the attempt stays quarantined"
        );
    }
    if reason_changed {
        let journaled = core.tx(|tx| {
            let record = tx
                .attempt(id)?
                .ok_or_else(|| JournalError::NotFound(id.clone()))?;
            if record.state == LocalAttemptState::Cleaning {
                tx.set_state(id, LocalAttemptState::Quarantined)?;
            }
            tx.append_event(
                attempt,
                AttemptEvent::Quarantined {
                    reason: failure.clone(),
                },
            )?;
            Ok(())
        });
        if let Err(error) = journaled {
            tracing::error!(attempt = %id, %error, "could not journal a quarantine");
        }
        core.events_pending(id);
    }
    handle.set_state(LocalAttemptState::Quarantined);
    core.heartbeat_wake.notify_one();
}

struct ShimmedProcess {
    meta: StepShimMeta,
    direct_child: Option<Box<dyn Child>>,
    stdout_pump: usize,
    stderr_pump: usize,
    exited: Option<ShimExit>,
    missing_since: Option<Instant>,
}

impl Drop for ShimmedProcess {
    fn drop(&mut self) {
        // Reap finished shims that had not finished kernel teardown yet so
        // Linux workers never accumulate `[bella] <defunct>` zombies. Leave
        // still-running shims (`self.exited.is_none()`) untouched so live
        // worker upgrades/restarts detach cleanly.
        if self.exited.is_some()
            && let Some(mut child) = self.direct_child.take()
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = std::thread::Builder::new()
                .name("bella-reap".to_string())
                .spawn(move || reap(child.as_mut()));
        }
    }
}

/// Reap a shimmed child that just recorded its exit file. The shim exits
/// immediately after writing `exit.json`, so a brief bounded poll collects its
/// status without noticeably delaying step completion.
fn reap_exited_child(slot: &mut Option<Box<dyn Child>>) {
    let Some(child) = slot.as_mut() else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(None) => return,
            _ => {
                *slot = None;
                return;
            }
        }
    }
}

enum ProcessPoll {
    Running,
    Exited {
        exit: ExitInfo,
        shim_exit: Option<ShimExit>,
        vanished: bool,
    },
}

enum StepProcess {
    Direct(Box<dyn Child>),
    Shimmed(Box<ShimmedProcess>),
}

impl StepProcess {
    fn try_poll(&mut self, handle: &AttemptHandle) -> Result<ProcessPoll, String> {
        self.try_poll_with_scope(&handle.scope)
    }

    fn try_poll_with_scope(
        &mut self,
        scope: &Mutex<Option<Box<dyn Scope>>>,
    ) -> Result<ProcessPoll, String> {
        match self {
            StepProcess::Direct(child) => match child.try_wait() {
                Ok(Some(exit)) => Ok(ProcessPoll::Exited {
                    exit,
                    shim_exit: None,
                    vanished: false,
                }),
                Ok(None) => Ok(ProcessPoll::Running),
                Err(error) => Err(error.to_string()),
            },
            StepProcess::Shimmed(shimmed) => {
                if let Some(exit) = &shimmed.exited {
                    return Ok(ProcessPoll::Exited {
                        exit: exit.exit_info(),
                        shim_exit: Some(exit.clone()),
                        vanished: false,
                    });
                }
                let direct_alive = match shimmed.direct_child.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(None) => true,
                        Ok(Some(_)) | Err(_) => {
                            shimmed.direct_child = None;
                            false
                        }
                    },
                    None => false,
                };
                if let Some(exit) = shim::read_step_exit(&shimmed.meta.exit_path) {
                    shimmed.exited = Some(exit.clone());
                    reap_exited_child(&mut shimmed.direct_child);
                    return Ok(ProcessPoll::Exited {
                        exit: exit.exit_info(),
                        shim_exit: Some(exit),
                        vanished: false,
                    });
                }
                if direct_alive {
                    shimmed.missing_since = None;
                    return Ok(ProcessPoll::Running);
                }
                let alive = {
                    let guard = scope
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match guard.as_ref() {
                        Some(scope) => scope.contains_pid(shimmed.meta.shim_pid).unwrap_or(true),
                        None => false,
                    }
                };
                if alive {
                    shimmed.missing_since = None;
                    return Ok(ProcessPoll::Running);
                }
                // Re-check exit file immediately after observing the PID gone
                // to close the race between writing `exit.json` and exiting.
                if let Some(exit) = shim::read_step_exit(&shimmed.meta.exit_path) {
                    shimmed.exited = Some(exit.clone());
                    reap_exited_child(&mut shimmed.direct_child);
                    return Ok(ProcessPoll::Exited {
                        exit: exit.exit_info(),
                        shim_exit: Some(exit),
                        vanished: false,
                    });
                }
                let since = *shimmed.missing_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= SHIM_EXIT_GRACE {
                    reap_exited_child(&mut shimmed.direct_child);
                    return Ok(ProcessPoll::Exited {
                        exit: ExitInfo {
                            code: None,
                            signal: Some(9),
                        },
                        shim_exit: None,
                        vanished: true,
                    });
                }
                Ok(ProcessPoll::Running)
            }
        }
    }

    fn reap(&mut self) {
        match self {
            StepProcess::Direct(child) => reap(child.as_mut()),
            StepProcess::Shimmed(shimmed) => {
                if let Some(child) = shimmed.direct_child.as_mut() {
                    reap(child.as_mut());
                    if !matches!(child.try_wait(), Ok(None)) {
                        shimmed.direct_child = None;
                    }
                }
            }
        }
    }

    fn activity_path(&self) -> Option<&Path> {
        match self {
            StepProcess::Direct(_) => None,
            StepProcess::Shimmed(shimmed) => Some(&shimmed.meta.activity_path),
        }
    }
}

struct Service {
    name: String,
    process: StepProcess,
    alive: bool,
}

/// How waiting for a foreground process ended.
enum End {
    Exit {
        exit: ExitInfo,
        shim_exit: Option<ShimExit>,
        vanished: bool,
    },
    Stop,
    /// Past its time limit, and nothing has moved for `idle_secs`.
    Hung {
        idle_secs: u64,
        recent_cpu_milli: u64,
    },
    /// A cleanup step used up the time for cleaning up.
    CleanupTimeout(u64),
    WaitFailed(String),
}

/// The run of one attempt.
struct Run<'a> {
    core: &'a Arc<Core>,
    handle: &'a Arc<AttemptHandle>,
    offer: Arc<Offer>,
    attempt: AttemptRef,
    policy: MachinePolicy,
    logs: Option<Arc<AttemptLogs>>,
    workspace: PathBuf,
    src: PathBuf,
    tmp: PathBuf,
    /// The source set is on disk, so steps can run.
    materialized: bool,
    states: BTreeMap<String, StepState>,
    services: Vec<Service>,
    pumps: Vec<Pump>,
    /// The first failure among the steps.
    failure: Option<Outcome>,
    /// `Started` was emitted.
    started: bool,
    /// When the job's time limit is reached. Nothing is stopped for that
    /// alone, see [`Run::wait`].
    job_deadline: Instant,
    /// The log says that the job passed its time limit.
    late: bool,
    monitor: Option<JoinHandle<()>>,
    /// Shared persistent `(tool_cache_dir, project_cache_dir)` for steps.
    shared_caches: Option<(PathBuf, PathBuf)>,
    /// Environment variables pointing steps at acquired workspace cache slots.
    cache_env: BTreeMap<String, PathBuf>,
}

impl<'a> Run<'a> {
    fn new(core: &'a Arc<Core>, handle: &'a Arc<AttemptHandle>) -> Self {
        let offer = handle.offer.clone();
        let workspace = core.work_root.join(short_id(handle.id()));
        let shared_caches = core.workspace_caches.ensure_shared_dirs(&offer.project_id);
        Self {
            core,
            handle,
            attempt: handle.attempt.clone(),
            policy: core.policy(),
            logs: None,
            src: workspace.join("src"),
            tmp: workspace.join("tmp"),
            workspace,
            materialized: false,
            states: BTreeMap::new(),
            services: Vec::new(),
            pumps: Vec::new(),
            failure: None,
            started: false,
            job_deadline: Instant::now() + Duration::from_secs(offer.spec.timeout_secs),
            late: false,
            monitor: None,
            shared_caches,
            cache_env: BTreeMap::new(),
            offer,
        }
    }

    fn from_resume(
        core: &'a Arc<Core>,
        handle: &'a Arc<AttemptHandle>,
        record: &AttemptRecord,
        resume_state: AttemptResumeState,
        cache_env: BTreeMap<String, PathBuf>,
        logs: Arc<AttemptLogs>,
    ) -> Self {
        let offer = handle.offer.clone();
        let workspace = record
            .workspace
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| core.work_root.join(short_id(handle.id())));
        let shared_caches = resume_state
            .shared_caches
            .or_else(|| core.workspace_caches.ensure_shared_dirs(&offer.project_id));
        let states: BTreeMap<String, StepState> = record
            .steps
            .iter()
            .map(|(k, v)| (k.clone(), v.state))
            .collect();
        let failure = resume_state.failure.or_else(|| {
            record.steps.iter().find_map(|(step, rec)| {
                let is_cleanup = offer
                    .spec
                    .steps
                    .iter()
                    .find(|s| s.name == *step)
                    .is_some_and(|s| s.kind == StepKind::Cleanup);
                if is_cleanup {
                    return None;
                }
                match rec.state {
                    StepState::Failed => Some(Outcome::Failed {
                        step: Some(step.clone()),
                        exit_code: rec.exit_code,
                    }),
                    StepState::TimedOut => Some(Outcome::TimedOut {
                        step: Some(step.clone()),
                    }),
                    _ => None,
                }
            })
        });
        let now_ms = core.clock.now().0;
        let elapsed_secs = now_ms.saturating_sub(resume_state.started_at_ms) / 1000;
        let remaining_secs = offer.spec.timeout_secs.saturating_sub(elapsed_secs);
        Self {
            core,
            handle,
            attempt: handle.attempt.clone(),
            policy: core.policy(),
            logs: Some(logs),
            src: workspace.join("src"),
            tmp: workspace.join("tmp"),
            workspace,
            materialized: resume_state.materialized,
            states,
            services: Vec::new(),
            pumps: Vec::new(),
            failure,
            started: resume_state.started,
            job_deadline: Instant::now() + Duration::from_secs(remaining_secs),
            late: elapsed_secs >= offer.spec.timeout_secs,
            monitor: None,
            shared_caches,
            cache_env,
            offer,
        }
    }

    fn id(&self) -> &AttemptId {
        &self.attempt.attempt_id
    }

    fn stopped(&self) -> bool {
        self.handle.stop_reason().is_some()
    }

    fn is_detaching(&self) -> bool {
        self.handle.is_detaching()
    }

    fn spool_dir(&self) -> PathBuf {
        self.core.logs.attempt_dir(self.id())
    }

    fn save_resume_state(&self) {
        if self.core.shim_command.is_none() {
            return;
        }
        let started_at_ms = self
            .handle
            .started_at()
            .unwrap_or_else(|| self.core.clock.now())
            .0;
        let state = AttemptResumeState {
            version: RESUME_STATE_VERSION,
            materialized: self.materialized,
            started: self.started,
            started_at_ms,
            caches: self.core.workspace_caches.saved_leases(self.id()),
            cache_env: self.cache_env.clone(),
            shared_caches: self.shared_caches.clone(),
            failure: self.failure.clone(),
        };
        if let Err(error) = shim::save_attempt_state(&self.spool_dir(), &state) {
            tracing::warn!(attempt = %self.id(), %error, "could not persist attempt resume state");
        }
    }

    /// Detach cleanly during a daemon upgrade/restart without stopping the
    /// containment scope, removing the workspace, or releasing caches.
    fn detach(&mut self) {
        self.save_resume_state();
        for pump in &self.pumps {
            pump.detach();
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        for pump in &self.pumps {
            pump.wait_until(deadline);
        }
        self.handle.mark_done();
        if let Some(monitor) = self.monitor.take() {
            let _ = monitor.join();
        }
        // Dropping `self` leaves `handle.scope` (owned by `Core` until exit)
        // untouched; its OS drop leaves live scopes and Windows keepers alive.
    }

    /// Ensure the attempt has a live containment scope before spawning a step
    /// (creates a fresh one if an earlier empty scope vanished across restart).
    fn ensure_scope(&mut self) -> Result<(), String> {
        {
            let guard = self
                .handle
                .scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_some() {
                return Ok(());
            }
        }
        let limits = self.limits();
        let scope = self
            .core
            .containment
            .create(&scope_name(self.id()), &limits)
            .map_err(|error| format!("a containment scope could not be created: {error}"))?;
        let identity = scope.identity();
        *self
            .handle
            .scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(scope);
        let id = self.id().clone();
        self.journal(|tx| tx.set_scope(&id, &identity))
            .map_err(|()| "the journal refused to record the scope".to_string())?;
        Ok(())
    }

    fn limits(&self) -> Limits {
        scope_limits(
            &self.offer.reservation,
            &self.policy,
            &self.core.inventory.borrow().hardware,
        )
    }

    fn note(&self, step: &str, text: &str) {
        if let Some(logs) = &self.logs {
            logs.system(step, &format!("[builderella] {text}"));
        }
    }

    /// Why the journal refuses to let the attempt go on, as a stop reason.
    fn authority_reason(&self) -> StopReason {
        let now = self.core.clock.now();
        let past_deadline = self
            .core
            .journal
            .attempt(self.id())
            .ok()
            .flatten()
            .and_then(|record| record.authority)
            .is_some_and(|authority| now >= authority.hard_deadline);
        if past_deadline {
            StopReason::HardDeadline
        } else {
            StopReason::AuthorityLapsed
        }
    }

    /// Run journal operations as one transaction. A refusal because the
    /// authority ended or a stop was requested, and any journal fault,
    /// becomes a stop request; `Err` then tells the caller to do nothing
    /// further.
    fn journal<T>(
        &self,
        work: impl Fn(&JournalTx<'_>) -> Result<T, JournalError>,
    ) -> Result<T, ()> {
        match self.core.tx(work) {
            Ok(value) => {
                self.core.events_pending(self.id());
                Ok(value)
            }
            Err(JournalError::AuthorityExpired { .. }) => {
                self.handle.request_stop(self.authority_reason(), None);
                Err(())
            }
            Err(JournalError::CancelRequested { .. }) => {
                // The stop request that set the flag names the reason; a
                // flag found without one came from an authority check.
                if self.handle.stop_reason().is_none() {
                    self.handle.request_stop(self.authority_reason(), None);
                }
                Err(())
            }
            Err(error) => {
                tracing::error!(attempt = %self.id(), %error, "journal failure in the attempt runner");
                self.handle
                    .request_stop(StopReason::JournalFailure(error.to_string()), None);
                Err(())
            }
        }
    }

    fn set_state(&self, state: LocalAttemptState, event: AttemptEvent) -> Result<(), ()> {
        let (id, attempt) = (self.id(), &self.attempt);
        self.journal(|tx| {
            tx.set_state(id, state)?;
            tx.append_event(attempt, event.clone())?;
            Ok(())
        })?;
        self.handle.set_state(state);
        self.core.heartbeat_wake.notify_one();
        Ok(())
    }

    fn set_step(&mut self, step: &str, state: StepState, code: Option<i32>) -> Result<(), ()> {
        let (id, attempt) = (self.attempt.attempt_id.clone(), self.attempt.clone());
        self.journal(|tx| {
            tx.set_step_state(&id, step, state, code)?;
            tx.append_event(
                &attempt,
                AttemptEvent::StepChanged {
                    step: step.to_string(),
                    state,
                    exit_code: code,
                },
            )?;
            Ok(())
        })?;
        self.states.insert(step.to_string(), state);
        Ok(())
    }

    fn fail(&mut self, outcome: Outcome) {
        if self.failure.is_none() {
            self.failure = Some(outcome);
            self.save_resume_state();
        }
    }

    /// The grace to give processes before they are killed.
    fn grace(&self) -> Duration {
        self.handle
            .stop_grace()
            .unwrap_or(Duration::from_secs(self.policy.cleanup_grace_secs))
    }

    // ------------------------------------------------------------- prepare

    /// Everything before the first step. `Err` is the outcome of an attempt
    /// that cannot run its steps.
    fn prepare(&mut self) -> Result<(), Outcome> {
        let stop_outcome = |handle: &AttemptHandle| {
            handle
                .stop_reason()
                .map(|reason| reason.outcome())
                .unwrap_or(Outcome::Cancelled)
        };
        if self
            .set_state(LocalAttemptState::Preparing, AttemptEvent::Preparing)
            .is_err()
        {
            return Err(stop_outcome(self.handle));
        }
        let outputs = &self.offer.spec.outputs;
        match self.core.logs.create(&self.attempt, outputs.max_log_bytes) {
            Ok(logs) => self.logs = Some(logs),
            Err(error) => {
                return Err(Outcome::InfraInterrupted {
                    detail: format!("the log spool could not be created: {error}"),
                });
            }
        }
        if let Err(detail) = self.check_spec() {
            return Err(Outcome::Rejected { detail });
        }

        // Workspace: journaled before it exists.
        if self.workspace.exists() {
            self.workspace = self.core.work_root.join(scope_name(self.id()));
            self.src = self.workspace.join("src");
            self.tmp = self.workspace.join("tmp");
            let _ = bella_materialize::remove_tree(&self.workspace);
        }
        let workspace = self.workspace.to_string_lossy().into_owned();
        let id = self.id().clone();
        if self
            .journal(|tx| tx.set_workspace(&id, &workspace))
            .is_err()
        {
            return Err(stop_outcome(self.handle));
        }
        if let Err(error) = std::fs::create_dir_all(&self.tmp) {
            return Err(Outcome::InfraInterrupted {
                detail: format!("the workspace could not be created: {error}"),
            });
        }

        // Scope: journaled before the first spawn.
        let limits = self.limits();
        let scope = match self
            .core
            .containment
            .create(&scope_name(self.id()), &limits)
        {
            Ok(scope) => scope,
            Err(error) => {
                return Err(Outcome::InfraInterrupted {
                    detail: format!("a containment scope could not be created: {error}"),
                });
            }
        };
        let identity = scope.identity();
        *self
            .handle
            .scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(scope);
        if self.journal(|tx| tx.set_scope(&id, &identity)).is_err() {
            return Err(stop_outcome(self.handle));
        }
        self.handle.mark_started(self.core.clock.now());
        self.save_resume_state();

        if let Err(outcome) = self.materialize() {
            // A stop ends materialization early; the stop is the outcome.
            return Err(if self.stopped() {
                stop_outcome(self.handle)
            } else {
                outcome
            });
        }
        self.mount_caches();
        // Start workspace disk monitoring after materialization and cache
        // mounting so it never competes with NTFS/AV during tree creation
        // (materialization already enforces `max_total_bytes` upfront) and
        // always observes mounted cache exclusions.
        self.monitor = spawn_monitor(self.core, self.handle, &self.workspace);
        self.save_resume_state();
        if self.stopped() {
            return Err(stop_outcome(self.handle));
        }
        Ok(())
    }

    /// Fresh and restarted preparation publish the same leases, cache
    /// environment and scratch-disk exclusions before the first step.
    fn mount_caches(&mut self) {
        self.materialized = true;
        if !self.offer.spec.caches.is_empty() {
            let cache_started = Instant::now();
            let acquired = self.core.workspace_caches.acquire(
                self.id(),
                &self.offer.project_id,
                &self.offer.spec.recipe,
                &self.src,
                &self.offer.spec.caches,
            );
            let cache_elapsed = cache_started.elapsed();
            for note in &acquired.notes {
                self.note(SYSTEM_STEP, note);
            }
            if !acquired.warm.is_empty() || !acquired.cold.is_empty() {
                self.note(
                    SYSTEM_STEP,
                    &format!(
                        "workspace caches: warm=[{}], cold=[{}] ({:.2}s)",
                        acquired.warm.join(", "),
                        acquired.cold.join(", "),
                        cache_elapsed.as_secs_f64()
                    ),
                );
            }
            self.cache_env = acquired.env_vars;
            self.handle.observations().mounted(
                acquired.warm,
                acquired.cold,
                acquired.mounted_paths,
            );
        }
    }

    /// Reject specifications this runner cannot execute as written.
    fn check_spec(&self) -> Result<(), String> {
        let steps = &self.offer.spec.steps;
        for (index, step) in steps.iter().enumerate() {
            if !env::valid_step_name(&step.name) {
                return Err(format!(
                    "step name `{}` is not usable: names are 1 to 64 characters of a-z, 0-9, `_` and `-`",
                    step.name.escape_debug()
                ));
            }
            if step.name == SYSTEM_STEP {
                return Err(format!("step name `{SYSTEM_STEP}` is reserved"));
            }
            if steps[..index].iter().any(|other| other.name == step.name) {
                return Err(format!("step name `{}` is used twice", step.name));
            }
            for dependency in &step.depends_on {
                let earlier = steps[..index]
                    .iter()
                    .find(|other| &other.name == dependency);
                match earlier {
                    Some(other) if other.kind == StepKind::Cleanup => {
                        return Err(format!(
                            "step `{}` depends on the cleanup step `{dependency}`",
                            step.name
                        ));
                    }
                    Some(_) => {}
                    None => {
                        return Err(format!(
                            "step `{}` depends on `{dependency}`, which is not an earlier step",
                            step.name
                        ));
                    }
                }
            }
            env::step_cwd(&self.src, step.cwd.as_deref())
                .map_err(|reason| format!("step `{}`: {reason}", step.name))?;
        }
        Ok(())
    }

    fn materialize(&mut self) -> Result<(), Outcome> {
        let unavailable = |detail: String| Outcome::InfraInterrupted { detail };
        let rejected = |detail: String| Outcome::Rejected { detail };
        let cache = self.core.cache.clone();
        let digest = &self.offer.manifest_digest;

        let bytes = match bella_core::store::get_bytes(cache.as_ref(), digest) {
            Ok(bytes) => bytes,
            Err(_) if cache.discard_if_corrupt(digest) => {
                bella_core::store::get_bytes(cache.as_ref(), digest).map_err(|error| {
                    unavailable(format!("the snapshot manifest could not be read: {error}"))
                })?
            }
            Err(StoreError::NotFound(_)) => {
                return Err(unavailable(format!(
                    "the snapshot manifest {digest} is not in the object store"
                )));
            }
            Err(error) => {
                return Err(unavailable(format!(
                    "the snapshot manifest could not be read: {error}"
                )));
            }
        };
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|error| rejected(format!("the snapshot manifest is not readable: {error}")))?;
        manifest
            .validate()
            .map_err(|error| rejected(format!("the snapshot manifest is invalid: {error}")))?;

        // Pin before the first object is fetched, so a collection that runs
        // meanwhile cannot take what this attempt is about to need.
        let mut needed: Vec<Digest> = manifest.digests().into_iter().collect();
        let file_count = needed.len();
        needed.push(digest.clone());
        self.core.cache.pin(self.id(), needed.iter().cloned());

        let case_sensitive = self.core.work_root_case_sensitive();
        if let Err(problems) =
            bella_materialize::check_platform(&manifest, self.core.os(), case_sensitive)
        {
            return Err(rejected(describe_incompatibilities(&problems)));
        }

        let missing = cache.missing_local(&needed[..file_count]);
        if !missing.is_empty() {
            let started = Instant::now();
            let handle = self.handle;
            let stop = || handle.stop_reason().is_some();
            let fetched = cache.prefetch(&missing, PREFETCH_THREADS, &stop);
            self.note(
                SYSTEM_STEP,
                &format!(
                    "fetched {fetched} of {} source object(s) missing from this machine's \
                     cache in {:.1}s",
                    missing.len(),
                    started.elapsed().as_secs_f64()
                ),
            );
        }

        let mut options = self.core.tuning.materialize.clone();
        if self.offer.reservation.disk_bytes > 0 {
            options.max_total_bytes = options
                .max_total_bytes
                .min(self.offer.reservation.disk_bytes);
        }
        let source = StopAware {
            store: cache.as_ref(),
            handle: self.handle,
        };
        let mut result = bella_materialize::materialize(&manifest, &source, &self.src, &options);
        if let Err(error) = &result
            && let Some(damaged) = damaged_object(error)
            && cache.discard_if_corrupt(damaged)
        {
            // The local copy was damaged; fetch it again once.
            self.note(
                SYSTEM_STEP,
                "a cached source object was damaged and is fetched again",
            );
            result = bella_materialize::materialize(&manifest, &source, &self.src, &options);
        }
        match result {
            Ok(report) => {
                self.note(
                    SYSTEM_STEP,
                    &format!(
                        "materialized {} file(s), {} bytes in {:.2}s",
                        report.files,
                        report.bytes,
                        report.duration.as_secs_f64()
                    ),
                );
                Ok(())
            }
            Err(error) => {
                let detail = format!("the snapshot could not be materialized: {error}");
                if cannot_run_as_specified(&error) {
                    Err(rejected(detail))
                } else {
                    Err(unavailable(detail))
                }
            }
        }
    }

    // --------------------------------------------------------------- steps

    /// Start one process of the attempt inside its scope. When detached step
    /// shims are configured and `use_shim` is true, launches the process under
    /// a detached shim whose stdout/stderr survive worker restarts.
    fn spawn(
        &mut self,
        step: &StepSpec,
        command: &CommandSpec,
        capture: bool,
        use_shim: bool,
        watch: Option<(&str, &Arc<AtomicBool>)>,
    ) -> Result<StepProcess, String> {
        self.ensure_scope()?;
        let argv = env::resolve_command(command)?;
        let cwd = env::step_cwd(&self.src, step.cwd.as_deref())?;
        if !cwd.is_dir() {
            return Err(format!(
                "the working directory `{}` does not exist in the snapshot",
                step.cwd.as_deref().unwrap_or(".")
            ));
        }
        let shared_caches = self
            .shared_caches
            .as_ref()
            .map(|(tool, project)| (tool.as_path(), project.as_path()));
        let spec = ProcessSpec {
            argv,
            cwd,
            env: env::step_env(
                &self.core.system_env,
                &self.offer,
                &self.core.inventory.borrow().capabilities,
                &self.src,
                &self.tmp,
                &step.env,
                env::StepCaches {
                    shared: shared_caches,
                    mounts: &self.cache_env,
                },
            ),
        };
        if use_shim
            && capture
            && let Some(shim_cmd) = self.core.shim_command.clone()
        {
            return self.spawn_shimmed(step, spec, shim_cmd, watch);
        }
        let (spawned, identity) = loop {
            let mut guard = self
                .handle
                .scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let scope = guard
                .as_mut()
                .ok_or_else(|| "the attempt has no containment scope".to_string())?;
            if self.handle.is_paused() {
                // A new process would not be held, or starting it would
                // hang and keep the scope locked.
                if self.handle.state() == LocalAttemptState::Running && !self.stopped() {
                    drop(guard);
                    self.handle.sleep(self.core.tuning.poll_interval);
                    continue;
                }
                self.handle
                    .hold(scope.as_mut(), false)
                    .map_err(|error| error.to_string())?;
            }
            let spawned = scope.spawn(&spec).map_err(|error| error.to_string())?;
            break (spawned, scope.identity());
        };
        self.spawned(identity, &spec.argv);
        let logs = if capture { self.logs.clone() } else { None };
        let watcher = |found: &(&str, &Arc<AtomicBool>)| LogWatch::new(found.0, found.1.clone());
        self.pumps.push(Pump::spawn(
            logs.clone(),
            &step.name,
            LogStream::Stdout,
            spawned.stdout,
            watch.as_ref().map(watcher),
        ));
        self.pumps.push(Pump::spawn(
            logs,
            &step.name,
            LogStream::Stderr,
            spawned.stderr,
            watch.as_ref().map(watcher),
        ));
        Ok(StepProcess::Direct(spawned.child))
    }

    fn spawned(&mut self, identity: ScopeIdentity, argv: &[String]) {
        let id = self.id().clone();
        let _ = self.journal(|tx| tx.set_scope(&id, &identity));
        if self.handle.state() != LocalAttemptState::Running {
            return;
        }
        // Resolve each actual invocation once. Seed the first one with the
        // declared policy, then keep the least complete coverage across steps.
        let mut coverage = MeasurementCoverage::for_argv(argv);
        if !self.started {
            coverage = coverage.with_observation(Some(self.offer.spec.measurement_coverage()));
        }
        self.handle
            .observations()
            .spawned(self.core.clock.now(), coverage);
        if !self.started {
            self.started = true;
            self.save_resume_state();
            let _ = self
                .core
                .emit(&self.attempt, AttemptEvent::Started { scope: identity });
        }
    }

    fn spawn_shimmed(
        &mut self,
        step: &StepSpec,
        real_spec: ProcessSpec,
        mut shim_argv: Vec<String>,
        watch: Option<(&str, &Arc<AtomicBool>)>,
    ) -> Result<StepProcess, String> {
        let spool_dir = self.spool_dir();
        let stdout_path = shim::step_stdout_path(&spool_dir, &step.name);
        let stderr_path = shim::step_stderr_path(&spool_dir, &step.name);
        let exit_path = shim::step_exit_path(&spool_dir, &step.name);
        let activity_path = shim::step_activity_path(&spool_dir, &step.name);
        let _ = std::fs::remove_file(&exit_path);
        let _ = std::fs::remove_file(&activity_path);
        let _ = std::fs::remove_file(&stdout_path);
        let _ = std::fs::remove_file(&stderr_path);

        let wall_clock = self.core.uses_wall_clock();
        let hard_deadline_ms = if wall_clock {
            self.core
                .journal
                .attempt(self.id())
                .ok()
                .flatten()
                .and_then(|rec| rec.authority)
                .map(|auth| auth.hard_deadline.0)
        } else {
            None
        };
        let deadline_path = wall_clock.then(|| shim::deadline_file_path(&spool_dir));
        let max_log_bytes = self
            .logs
            .as_ref()
            .map_or(self.offer.spec.outputs.max_log_bytes, |logs| {
                logs.remaining_allowance()
            });

        let shim_spec = ShimSpec {
            argv: real_spec.argv,
            cwd: real_spec.cwd,
            env: real_spec.env,
            stdout_path: stdout_path.clone(),
            stderr_path: stderr_path.clone(),
            exit_path: exit_path.clone(),
            activity_path: activity_path.clone(),
            deadline_path,
            max_log_bytes,
            hard_deadline_ms,
        };
        let spec_path = shim::save_step_spec(&spool_dir, &step.name, &shim_spec)
            .map_err(|error| format!("could not write step shim spec: {error}"))?;
        shim_argv.push(spec_path.to_string_lossy().into_owned());

        let shim_proc_spec = ProcessSpec {
            argv: shim_argv,
            cwd: self.tmp.clone(),
            env: self.core.system_env.clone(),
        };
        let (child, identity) = loop {
            let mut guard = self
                .handle
                .scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let scope = guard
                .as_mut()
                .ok_or_else(|| "the attempt has no containment scope".to_string())?;
            if self.handle.is_paused() {
                if self.handle.state() == LocalAttemptState::Running && !self.stopped() {
                    drop(guard);
                    self.handle.sleep(self.core.tuning.poll_interval);
                    continue;
                }
                self.handle
                    .hold(scope.as_mut(), false)
                    .map_err(|error| error.to_string())?;
            }
            let child = scope
                .spawn_detached(&shim_proc_spec)
                .map_err(|error| error.to_string())?;
            break (child, scope.identity());
        };
        self.spawned(identity, &shim_spec.argv);

        let meta = StepShimMeta {
            step: step.name.clone(),
            is_service: step.kind == StepKind::Service,
            shim_pid: child.pid(),
            stdout_path,
            stderr_path,
            exit_path,
            activity_path,
            started_at_ms: self.core.clock.now().0,
        };
        let _ = shim::save_step_meta(&spool_dir, &meta);

        let (stdout_pump, stderr_pump) = self.attach_tail_pumps(&meta, watch);
        Ok(StepProcess::Shimmed(Box::new(ShimmedProcess {
            meta,
            direct_child: Some(child),
            stdout_pump,
            stderr_pump,
            exited: None,
            missing_since: None,
        })))
    }

    fn attach_tail_pumps(
        &mut self,
        meta: &StepShimMeta,
        watch: Option<(&str, &Arc<AtomicBool>)>,
    ) -> (usize, usize) {
        let logs = self.logs.clone();
        let out_offset = logs
            .as_ref()
            .map_or(0, |l| l.stream_produced(&meta.step, LogStream::Stdout));
        let err_offset = logs
            .as_ref()
            .map_or(0, |l| l.stream_produced(&meta.step, LogStream::Stderr));
        let watcher = |found: &(&str, &Arc<AtomicBool>)| LogWatch::new(found.0, found.1.clone());
        let stdout_pump = self.pumps.len();
        self.pumps.push(Pump::tail_file(
            logs.clone(),
            &meta.step,
            LogStream::Stdout,
            meta.stdout_path.clone(),
            out_offset,
            watch.as_ref().map(watcher),
        ));
        let stderr_pump = self.pumps.len();
        self.pumps.push(Pump::tail_file(
            logs,
            &meta.step,
            LogStream::Stderr,
            meta.stderr_path.clone(),
            err_offset,
            watch.as_ref().map(watcher),
        ));
        (stdout_pump, stderr_pump)
    }

    fn reattach_shimmed(
        &mut self,
        meta: StepShimMeta,
        watch: Option<(&str, &Arc<AtomicBool>)>,
    ) -> StepProcess {
        let (stdout_pump, stderr_pump) = self.attach_tail_pumps(&meta, watch);
        StepProcess::Shimmed(Box::new(ShimmedProcess {
            meta,
            direct_child: None,
            stdout_pump,
            stderr_pump,
            exited: None,
            missing_since: None,
        }))
    }

    /// Finish draining the pumps of `process` once it has exited and clean up
    /// temporary shim raw stream files.
    fn finish_process_pumps(&self, process: &StepProcess, shim_exit: Option<&ShimExit>) {
        let deadline = Instant::now() + self.core.tuning.log_drain_grace;
        match process {
            StepProcess::Direct(_) => self.drain_last_pumps(),
            StepProcess::Shimmed(shimmed) => {
                if let Some(exit) = shim_exit {
                    if let Some(pump) = self.pumps.get(shimmed.stdout_pump) {
                        pump.finish_tail(Some(exit.stdout_bytes));
                    }
                    if let Some(pump) = self.pumps.get(shimmed.stderr_pump) {
                        pump.finish_tail(Some(exit.stderr_bytes));
                    }
                    if let Some(logs) = &self.logs {
                        logs.note_external_received(
                            &shimmed.meta.step,
                            LogStream::Stdout,
                            exit.stdout_received,
                        );
                        logs.note_external_received(
                            &shimmed.meta.step,
                            LogStream::Stderr,
                            exit.stderr_received,
                        );
                    }
                } else {
                    if let Some(pump) = self.pumps.get(shimmed.stdout_pump) {
                        pump.finish_tail(None);
                    }
                    if let Some(pump) = self.pumps.get(shimmed.stderr_pump) {
                        pump.finish_tail(None);
                    }
                }
                if let Some(pump) = self.pumps.get(shimmed.stdout_pump) {
                    pump.wait_until(deadline);
                }
                if let Some(pump) = self.pumps.get(shimmed.stderr_pump) {
                    pump.wait_until(deadline);
                }
                let _ = std::fs::remove_file(&shimmed.meta.stdout_path);
                let _ = std::fs::remove_file(&shimmed.meta.stderr_path);
                let _ = std::fs::remove_file(&shimmed.meta.activity_path);
            }
        }
    }

    /// Wait for the output pipes of the process started last to reach
    /// their end, for at most the drain grace.
    fn drain_last_pumps(&self) {
        let deadline = Instant::now() + self.core.tuning.log_drain_grace;
        for pump in self.pumps.iter().rev().take(2) {
            pump.wait_until(deadline);
        }
    }

    /// Stop every process of the attempt. Services are gone afterwards.
    fn stop_scope(&mut self, grace: Duration) {
        {
            let mut guard = self
                .handle
                .scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(scope) = guard.as_mut()
                && let Err(error) =
                    bella_contain::stop_scope(scope.as_mut(), grace, self.core.tuning.kill_wait)
            {
                tracing::warn!(attempt = %self.id(), %error, "could not stop the attempt's scope");
            }
            self.handle.scope_stopped();
        }
        let stopped: Vec<String> = self
            .services
            .iter_mut()
            .filter(|service| service.alive)
            .map(|service| {
                service.process.reap();
                service.alive = false;
                service.name.clone()
            })
            .collect();
        for name in stopped {
            let _ = self.set_step(&name, StepState::Stopped, None);
        }
    }

    /// Notice services that ended on their own: that fails the attempt.
    fn poll_services(&mut self) {
        let mut ended = Vec::new();
        for service in self.services.iter_mut().filter(|service| service.alive) {
            if let Ok(ProcessPoll::Exited { exit, .. }) = service.process.try_poll(self.handle) {
                service.alive = false;
                ended.push((service.name.clone(), exit_code(&exit)));
            }
        }
        for (name, code) in ended {
            self.note(&name, "the service exited on its own");
            let _ = self.set_step(&name, StepState::Failed, code);
            self.fail(Outcome::Failed {
                step: Some(name),
                exit_code: code,
            });
        }
    }

    fn dependencies_met(&self, step: &StepSpec) -> bool {
        step.depends_on.iter().all(|dependency| {
            matches!(
                self.states.get(dependency),
                Some(StepState::Succeeded | StepState::Ready)
            )
        })
    }

    fn run_steps(&mut self) {
        // `Running` has no event of its own: `Started` and the first
        // step's change report it.
        let id = self.id().clone();
        let running = self.journal(|tx| tx.set_state(&id, LocalAttemptState::Running));
        if running.is_ok() {
            self.handle.set_state(LocalAttemptState::Running);
            self.core.heartbeat_wake.notify_one();
            self.run_remaining_steps();
        }
        if !self.is_detaching() {
            self.skip_unreached(false);
        }
    }

    fn run_remaining_steps(&mut self) {
        let steps = self.offer.spec.steps.clone();
        let spool_dir = self.spool_dir();
        for step in steps.iter().filter(|step| step.kind != StepKind::Cleanup) {
            if self.stopped() {
                break;
            }
            self.poll_services();
            match self.states.get(&step.name).copied() {
                Some(
                    StepState::Succeeded
                    | StepState::Failed
                    | StepState::TimedOut
                    | StepState::Stopped
                    | StepState::Skipped
                    | StepState::Ready,
                ) => continue,
                Some(StepState::Running) => {
                    if let Some(meta) = shim::load_step_meta(&spool_dir, &step.name) {
                        if step.kind == StepKind::Service {
                            let found = Arc::new(AtomicBool::new(false));
                            let watch =
                                match step.readiness.as_ref().map(|readiness| &readiness.probe) {
                                    Some(ReadinessProbe::LogLine { contains }) => {
                                        Some((contains.as_str(), &found))
                                    }
                                    _ => None,
                                };
                            let process = self.reattach_shimmed(meta, watch);
                            self.await_service_readiness(step, process, found);
                        } else {
                            let mut process = self.reattach_shimmed(meta, None);
                            self.finish_task(step, &mut process, None);
                        }
                        continue;
                    }
                    // Step was marked Running in the journal before its shim
                    // started; launch it now without duplicating the event.
                    if step.kind == StepKind::Service {
                        self.start_service_process(step);
                    } else {
                        self.start_task_process(step, None);
                    }
                    continue;
                }
                Some(StepState::Pending) | None => {}
            }
            if !self.dependencies_met(step) {
                let _ = self.set_step(&step.name, StepState::Skipped, None);
                continue;
            }
            if step.kind == StepKind::Service {
                self.start_service(step);
            } else {
                self.run_task(step, None);
            }
        }
        if !self.is_detaching() {
            self.poll_services();
        }
    }

    /// Give every step that never ran a final state.
    fn skip_unreached(&mut self, cleanup_too: bool) {
        let steps = self.offer.spec.steps.clone();
        for step in &steps {
            let wanted = cleanup_too || step.kind != StepKind::Cleanup;
            if wanted && !self.states.contains_key(&step.name) {
                let _ = self.set_step(&step.name, StepState::Skipped, None);
            }
        }
    }

    fn step_output_bytes(&self, step: &str) -> u64 {
        self.logs
            .as_ref()
            .map_or(0, |logs| logs.step_output_bytes(step))
    }

    fn sample_scope_cpu_ms(&self, blocking: bool, max_age: Duration) -> Option<u64> {
        if !blocking {
            let (cached_cpu, sampled_at) = self.handle.cached_cpu_time_ms();
            if let Some(at) = sampled_at
                && self.core.clock.now().since(at) <= max_age
            {
                return Some(cached_cpu);
            }
        }
        let guard = if blocking {
            self.handle
                .scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        } else {
            self.handle.scope.try_lock().ok()?
        };
        let scope = guard.as_ref()?;
        scope.usage().ok().map(|usage| usage.cpu_time_ms)
    }

    /// Wait for a foreground process. `budget` is the end of the cleanup
    /// phase when this is a cleanup step, which ignores stop requests.
    ///
    /// A job that passes its time limit has used all that time for what it
    /// did, and stopping it throws that away. So a limit alone stops
    /// nothing; only a step that is past it and has neither printed anything
    /// nor used CPU for a while is taken to hang.
    fn wait(&mut self, process: &mut StepProcess, step: &StepSpec, budget: Option<Instant>) -> End {
        let started = Instant::now();
        let poll = self.core.tuning.poll_interval;
        if let Some(end) = budget {
            loop {
                match process.try_poll(self.handle) {
                    Ok(ProcessPoll::Exited {
                        exit,
                        shim_exit,
                        vanished,
                    }) => {
                        return End::Exit {
                            exit,
                            shim_exit,
                            vanished,
                        };
                    }
                    Ok(ProcessPoll::Running) => {}
                    Err(error) => return End::WaitFailed(error),
                }
                let now = Instant::now();
                if let Some(limit) = step.timeout_secs
                    && now >= started + Duration::from_secs(limit)
                {
                    return End::CleanupTimeout(limit);
                }
                if now >= end {
                    return End::CleanupTimeout(self.offer.spec.cleanup_timeout_secs);
                }
                std::thread::sleep(poll);
            }
        }

        let name = step.name.as_str();
        let step_limit = step
            .timeout_secs
            .map(|secs| (started + Duration::from_secs(secs), secs));
        // Zero turns off only the warning: a step past its limit has to
        // count as hanging at some point.
        let declared = step
            .no_output_timeout_secs
            .or(self.offer.spec.no_output_timeout_secs);
        let idle_secs = declared
            .filter(|secs| *secs > 0)
            .unwrap_or(bella_core::defaults::NO_OUTPUT_TIMEOUT.as_secs());
        let idle_limit = Duration::from_secs(idle_secs);
        let mut warn_idle = declared != Some(0);
        let mut warn_late = true;
        let sample_every =
            (idle_limit / 4).clamp(NO_OUTPUT_CPU_SAMPLE_MIN, NO_OUTPUT_CPU_SAMPLE_MAX);

        let mut last_activity = started;
        let mut last_output_bytes = self.step_output_bytes(name);
        let mut last_sample = self
            .sample_scope_cpu_ms(false, sample_every)
            .map(|cpu| (started, cpu));
        let mut next_sample = started + sample_every;
        let mut recent_cpu_milli: u64 = 0;
        let steady_poll = poll.max(Duration::from_millis(100));
        loop {
            match process.try_poll(self.handle) {
                Ok(ProcessPoll::Exited {
                    exit,
                    shim_exit,
                    vanished,
                }) => {
                    return End::Exit {
                        exit,
                        shim_exit,
                        vanished,
                    };
                }
                Ok(ProcessPoll::Running) => {}
                Err(error) => return End::WaitFailed(error),
            }
            if self.stopped() {
                return End::Stop;
            }
            let now = Instant::now();
            if now >= next_sample
                && let Some(activity_path) = process.activity_path()
                && let Some((out_recv, err_recv)) = shim::read_activity(activity_path)
                && let Some(logs) = &self.logs
            {
                logs.note_external_received(name, LogStream::Stdout, out_recv);
                logs.note_external_received(name, LogStream::Stderr, err_recv);
            }
            let output_bytes = self.step_output_bytes(name);
            if output_bytes > last_output_bytes || self.handle.is_paused() {
                last_output_bytes = output_bytes;
                last_activity = now;
            }
            let looks_idle = now >= last_activity + idle_limit;
            if now >= next_sample || looks_idle {
                next_sample = now + sample_every;
                if let Some(cpu_ms) = self.sample_scope_cpu_ms(looks_idle, sample_every) {
                    if let Some((at, before)) = last_sample {
                        let elapsed_ms = now.saturating_duration_since(at).as_millis() as u64;
                        let used_ms = cpu_ms.saturating_sub(before);
                        if let Some(milli) = used_ms.saturating_mul(1000).checked_div(elapsed_ms) {
                            recent_cpu_milli = milli;
                            if milli >= NO_OUTPUT_ACTIVE_CPU_MILLI {
                                last_activity = now;
                            }
                        }
                    }
                    last_sample = Some((now, cpu_ms));
                }
            }

            let step_late = step_limit.filter(|(at, _)| now >= *at);
            let job_late = now >= self.job_deadline;
            if warn_late && let Some((_, limit)) = step_late {
                warn_late = false;
                self.note(name, &past_limit("the step", limit));
            }
            if job_late && !self.late {
                self.late = true;
                self.note(name, &past_limit("the job", self.offer.spec.timeout_secs));
            }
            let idle = now.saturating_duration_since(last_activity);
            let told = if idle >= IDLE_REPORTED && declared != Some(0) {
                idle.as_millis() as u64
            } else {
                0
            };
            self.handle.idle_ms.store(told, Ordering::SeqCst);
            if idle >= idle_limit {
                if step_late.is_some() || job_late {
                    return End::Hung {
                        idle_secs,
                        recent_cpu_milli,
                    };
                }
                if warn_idle {
                    warn_idle = false;
                    self.note(
                        name,
                        &format!(
                            "step `{name}` has printed nothing and used almost no CPU for \
                             {idle_secs} s. It keeps running, but if it is still like this at its \
                             time limit it is stopped. If it waits on purpose, say so with \
                             `no_output_timeout` in builderella.toml."
                        ),
                    );
                }
            }
            // Fast poll for short steps, then relax to 100 ms once steady;
            // `handle.sleep` wakes immediately on stop/cancel.
            let sleep_for = if poll < steady_poll
                && now.saturating_duration_since(started) >= Duration::from_secs(2)
            {
                steady_poll
            } else {
                poll
            };
            self.handle.sleep(sleep_for);
        }
    }

    /// Run a task, test or cleanup step to completion.
    fn run_task(&mut self, step: &StepSpec, budget: Option<Instant>) {
        if self.set_step(&step.name, StepState::Running, None).is_err() {
            return;
        }
        self.start_task_process(step, budget);
    }

    fn start_task_process(&mut self, step: &StepSpec, budget: Option<Instant>) {
        let name = step.name.as_str();
        let use_shim = budget.is_none();
        let mut process = match self.spawn(step, &step.command, true, use_shim, None) {
            Ok(process) => process,
            Err(reason) => {
                self.note(name, &format!("the step could not be started: {reason}"));
                let _ = self.set_step(name, StepState::Failed, None);
                if budget.is_none() {
                    self.fail(Outcome::Failed {
                        step: Some(name.to_string()),
                        exit_code: None,
                    });
                }
                return;
            }
        };
        self.finish_task(step, &mut process, budget);
    }

    fn finish_task(&mut self, step: &StepSpec, process: &mut StepProcess, budget: Option<Instant>) {
        let name = step.name.as_str();
        let end = self.wait(process, step, budget);
        self.handle.idle_ms.store(0, Ordering::SeqCst);
        match end {
            End::Exit {
                exit,
                shim_exit,
                vanished,
            } => {
                self.finish_process_pumps(process, shim_exit.as_ref());
                if let Some(error) = shim_exit.as_ref().and_then(|s| s.spawn_error.as_deref()) {
                    self.note(name, &format!("the step could not be started: {error}"));
                    let _ = self.set_step(name, StepState::Failed, None);
                    if budget.is_none() {
                        self.fail(Outcome::Failed {
                            step: Some(name.to_string()),
                            exit_code: None,
                        });
                    }
                    return;
                }
                if shim_exit.as_ref().is_some_and(|s| s.deadline_stopped) {
                    let reason = self.authority_reason();
                    self.handle.request_stop(reason, None);
                    self.stop_scope(self.grace());
                    let _ = self.set_step(name, StepState::Stopped, None);
                    return;
                }
                if vanished {
                    self.note(
                        name,
                        "the step's supervisor exited unexpectedly without recording an exit status",
                    );
                }
                let code = exit_code(&exit);
                if exit.success() {
                    let _ = self.set_step(name, StepState::Succeeded, code);
                } else {
                    let _ = self.set_step(name, StepState::Failed, code);
                    if budget.is_none() {
                        self.fail(Outcome::Failed {
                            step: Some(name.to_string()),
                            exit_code: code,
                        });
                    }
                }
            }
            End::CleanupTimeout(limit) => {
                self.note(
                    name,
                    &format!("the cleanup step was stopped after {limit} s"),
                );
                self.stop_scope(self.grace());
                process.reap();
                self.finish_process_pumps(process, None);
                let _ = self.set_step(name, StepState::TimedOut, None);
            }
            End::Hung {
                idle_secs,
                recent_cpu_milli,
            } => {
                self.note(
                    name,
                    &format!(
                        "step `{name}` is past its time limit, and for {idle_secs} s it printed \
                         nothing and used almost no CPU ({:.1}% of one core), so it hangs; \
                         stopping every process of the attempt. If it was waiting on purpose, \
                         raise `timeout` or `no_output_timeout` in builderella.toml.",
                        recent_cpu_milli as f64 / 10.0
                    ),
                );
                self.stop_scope(self.grace());
                process.reap();
                self.finish_process_pumps(process, None);
                let _ = self.set_step(name, StepState::TimedOut, None);
                self.fail(Outcome::TimedOut {
                    step: Some(name.to_string()),
                });
            }
            End::Stop => {
                if self.is_detaching() {
                    return;
                }
                self.stop_scope(self.grace());
                process.reap();
                self.finish_process_pumps(process, None);
                let _ = self.set_step(name, StepState::Stopped, None);
            }
            End::WaitFailed(error) => {
                self.note(
                    name,
                    &format!("the step's process could not be waited for: {error}"),
                );
                self.stop_scope(self.grace());
                self.finish_process_pumps(process, None);
                let _ = self.set_step(name, StepState::Failed, None);
                if budget.is_none() {
                    self.fail(Outcome::Failed {
                        step: Some(name.to_string()),
                        exit_code: None,
                    });
                }
            }
        }
    }

    /// Start a service and wait for its readiness probe.
    fn start_service(&mut self, step: &StepSpec) {
        if self.set_step(&step.name, StepState::Running, None).is_err() {
            return;
        }
        self.start_service_process(step);
    }

    fn start_service_process(&mut self, step: &StepSpec) {
        let name = step.name.as_str();
        let found = Arc::new(AtomicBool::new(false));
        let watch = match step.readiness.as_ref().map(|readiness| &readiness.probe) {
            Some(ReadinessProbe::LogLine { contains }) => Some((contains.as_str(), &found)),
            _ => None,
        };
        let process = match self.spawn(step, &step.command, true, true, watch) {
            Ok(process) => process,
            Err(reason) => {
                self.note(name, &format!("the service could not be started: {reason}"));
                let _ = self.set_step(name, StepState::Failed, None);
                self.fail(Outcome::Failed {
                    step: Some(name.to_string()),
                    exit_code: None,
                });
                return;
            }
        };
        self.await_service_readiness(step, process, found);
    }

    fn await_service_readiness(
        &mut self,
        step: &StepSpec,
        mut process: StepProcess,
        found: Arc<AtomicBool>,
    ) {
        let name = step.name.as_str();
        if let Some(readiness) = &step.readiness {
            let mut deadline = Instant::now() + Duration::from_secs(readiness.timeout_secs);
            let interval = Duration::from_millis(readiness.interval_ms.max(10));
            loop {
                if let Ok(ProcessPoll::Exited {
                    exit, shim_exit, ..
                }) = process.try_poll(self.handle)
                {
                    self.finish_process_pumps(&process, shim_exit.as_ref());
                    let code = exit_code(&exit);
                    self.note(name, "the service exited before it became ready");
                    let _ = self.set_step(name, StepState::Failed, code);
                    self.fail(Outcome::Failed {
                        step: Some(name.to_string()),
                        exit_code: code,
                    });
                    return;
                }
                if self.handle.is_paused() && !self.stopped() {
                    // A held service cannot become ready.
                    self.handle.sleep(interval);
                    deadline += interval;
                    continue;
                }
                let ready = match &readiness.probe {
                    ReadinessProbe::Tcp { port } => readiness::tcp_ready(*port),
                    ReadinessProbe::Http { port, path, status } => {
                        readiness::http_ready(*port, path, *status)
                    }
                    ReadinessProbe::LogLine { .. } => found.load(Ordering::SeqCst),
                    ReadinessProbe::Command { command } => {
                        self.probe_command(step, command, deadline)
                    }
                };
                if ready {
                    break;
                }
                if self.stopped() {
                    if self.is_detaching() {
                        return;
                    }
                    self.stop_scope(self.grace());
                    process.reap();
                    self.finish_process_pumps(&process, None);
                    let _ = self.set_step(name, StepState::Stopped, None);
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    self.note(
                        name,
                        &format!(
                            "the service was not ready within {} s; stopping every process of the attempt",
                            readiness.timeout_secs
                        ),
                    );
                    self.stop_scope(self.grace());
                    process.reap();
                    self.finish_process_pumps(&process, None);
                    let _ = self.set_step(name, StepState::TimedOut, None);
                    self.fail(Outcome::TimedOut {
                        step: Some(name.to_string()),
                    });
                    return;
                }
                self.handle.sleep(interval.min(deadline - now));
            }
        }
        if self.set_step(name, StepState::Ready, None).is_ok() {
            self.services.push(Service {
                name: name.to_string(),
                process,
                alive: true,
            });
        } else {
            // A stop arrived; the scope is stopped by the caller's path.
            self.services.push(Service {
                name: name.to_string(),
                process,
                alive: true,
            });
        }
    }

    /// Run a readiness command inside the scope. Ready means exit status 0.
    fn probe_command(&mut self, step: &StepSpec, command: &CommandSpec, deadline: Instant) -> bool {
        let Ok(mut process) = self.spawn(step, command, false, false, None) else {
            return false;
        };
        let end = deadline.min(Instant::now() + PROBE_COMMAND_LIMIT);
        loop {
            match process.try_poll(self.handle) {
                Ok(ProcessPoll::Exited { exit, .. }) => return exit.success(),
                Ok(ProcessPoll::Running) => {}
                Err(_) => return false,
            }
            if self.stopped() || Instant::now() >= end {
                // It ends with the scope; it is not waited for further.
                return false;
            }
            self.handle.sleep(self.core.tuning.poll_interval);
        }
    }

    // --------------------------------------------------------- environment

    /// Keep the services alive as an environment until it is finished,
    /// cancelled, loses its authority or a service ends.
    fn hold_environment(&mut self) {
        let hold = self.offer.spec.environment.is_some()
            && self.failure.is_none()
            && !self.stopped()
            && self.services.iter().any(|service| service.alive);
        if !hold {
            return;
        }
        let steps = &self.offer.spec.steps;
        let endpoints: Vec<Endpoint> = self
            .services
            .iter()
            .filter(|service| service.alive)
            .filter_map(|service| steps.iter().find(|step| step.name == service.name))
            .flat_map(|step| {
                step.ports.iter().map(|port| Endpoint {
                    step: step.name.clone(),
                    host: "127.0.0.1".to_string(),
                    port: *port,
                })
            })
            .collect();
        if self
            .set_state(
                LocalAttemptState::EnvironmentHeld,
                AttemptEvent::EnvironmentReady { endpoints },
            )
            .is_err()
        {
            return;
        }
        self.wait_environment_held();
    }

    fn wait_environment_held(&mut self) {
        let poll = self.core.tuning.poll_interval * 4;
        while !self.stopped() && !self.handle.environment_finished() {
            self.poll_services();
            if self.failure.is_some() {
                break;
            }
            self.handle.sleep(poll);
        }
    }

    /// Re-attach all background services already marked `Ready` in the journal
    /// so we keep monitoring their shims and tailing their logs after restart.
    fn reattach_ready_services(&mut self) {
        let spool_dir = self.spool_dir();
        let ready_steps: Vec<String> = self
            .offer
            .spec
            .steps
            .iter()
            .filter(|step| {
                step.kind == StepKind::Service
                    && self.states.get(&step.name) == Some(&StepState::Ready)
            })
            .map(|step| step.name.clone())
            .collect();
        for step_name in ready_steps {
            if let Some(meta) = shim::load_step_meta(&spool_dir, &step_name) {
                let process = self.reattach_shimmed(meta, None);
                self.services.push(Service {
                    name: step_name,
                    process,
                    alive: true,
                });
            }
        }
    }

    // ------------------------------------------------------------- collect

    /// Upload the declared outputs concurrently, then announce each one in
    /// batched journal transactions. An upload that fails is noted in the log
    /// and changes nothing else.
    fn collect(&mut self) {
        if self
            .set_state(LocalAttemptState::Collecting, AttemptEvent::Collecting)
            .is_err()
        {
            return;
        }
        self.collect_outputs();
    }

    fn collect_outputs(&mut self) {
        let outputs = self.offer.spec.outputs.clone();
        let mut planned_used = 0u64;
        // Unique files to upload (indexed by order of first discovery), plus
        // the deterministic list of `(kind, rel, upload_idx)` announcements.
        let mut unique_files: Vec<(String, PathBuf)> = Vec::new();
        let mut by_rel: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut announcements: Vec<(ArtifactKind, String, usize)> = Vec::new();
        let kinds = [
            (ArtifactKind::Artifact, &outputs.artifacts),
            (ArtifactKind::TestReport, &outputs.test_reports),
        ];
        for (kind, patterns) in kinds {
            let (found, errors) = collect::expand(&self.src, patterns, MAX_COLLECTED_FILES);
            for error in errors {
                self.note(
                    SYSTEM_STEP,
                    &format!(
                        "output pattern `{}` was ignored: it {}",
                        error.pattern, error.reason
                    ),
                );
            }
            if found.len() >= MAX_COLLECTED_FILES {
                self.note(
                    SYSTEM_STEP,
                    &format!("only the first {MAX_COLLECTED_FILES} matching files are collected"),
                );
            }
            for file in found {
                if let Some(&idx) = by_rel.get(&file.rel) {
                    announcements.push((kind, file.rel, idx));
                    continue;
                }
                if planned_used.saturating_add(file.size) > outputs.max_artifact_bytes {
                    self.note(
                        SYSTEM_STEP,
                        &format!(
                            "`{}` ({} bytes) was not collected: the attempt's artifact allowance of {} bytes would be exceeded",
                            file.rel, file.size, outputs.max_artifact_bytes
                        ),
                    );
                    continue;
                }
                planned_used = planned_used.saturating_add(file.size);
                let idx = unique_files.len();
                by_rel.insert(file.rel.clone(), idx);
                unique_files.push((file.rel.clone(), file.path));
                announcements.push((kind, file.rel, idx));
            }
        }
        if unique_files.is_empty() {
            return;
        }

        // Upload unique files concurrently (up to 8 in flight).
        type UploadResult = Result<(Digest, u64), String>;
        let results: Vec<Option<UploadResult>> = if unique_files.len() == 1 {
            if self.stopped() {
                return;
            }
            vec![Some(upload(self.core, &unique_files[0].1))]
        } else {
            use std::sync::Mutex;
            use std::sync::atomic::AtomicUsize;
            let concurrency = unique_files.len().min(8);
            let next = AtomicUsize::new(0);
            let slots: Vec<Mutex<Option<UploadResult>>> =
                (0..unique_files.len()).map(|_| Mutex::new(None)).collect();
            let core = self.core;
            let handle = self.handle;
            let files_ref = &unique_files;
            std::thread::scope(|scope| {
                for _ in 0..concurrency {
                    let next = &next;
                    let slots = &slots;
                    scope.spawn(move || {
                        loop {
                            if handle.stop_reason().is_some() {
                                break;
                            }
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            if idx >= files_ref.len() {
                                break;
                            }
                            let res = upload(core, &files_ref[idx].1);
                            if let Ok(mut guard) = slots[idx].lock() {
                                *guard = Some(res);
                            }
                        }
                    });
                }
            });
            slots
                .into_iter()
                .map(|slot| slot.into_inner().ok().flatten())
                .collect()
        };

        // Report upload failures once per unique file, then journal all
        // successful announcements in batched transactions.
        let mut stored_by_idx: Vec<Option<(Digest, u64)>> = vec![None; unique_files.len()];
        for (idx, ((rel, _), res)) in unique_files.iter().zip(results).enumerate() {
            match res {
                Some(Ok(stored)) => stored_by_idx[idx] = Some(stored),
                Some(Err(error)) => {
                    self.note(
                        SYSTEM_STEP,
                        &format!("`{rel}` could not be uploaded: {error}"),
                    );
                }
                None => {}
            }
        }
        if self.stopped() {
            return;
        }
        let mut events: Vec<AttemptEvent> = Vec::with_capacity(announcements.len());
        for (kind, rel, idx) in announcements {
            if let Some((digest, size)) = &stored_by_idx[idx] {
                events.push(AttemptEvent::ArtifactPublished {
                    path: rel,
                    kind,
                    digest: digest.clone(),
                    size: *size,
                });
            }
        }
        // Announced only now that the objects are in the store, batched to
        // avoid one journal fsync per artifact.
        for chunk in events.chunks(64) {
            if self.stopped() {
                return;
            }
            let attempt = &self.attempt;
            let _ = self.core.tx(|tx| {
                for event in chunk {
                    tx.append_event(attempt, event.clone())?;
                }
                Ok(())
            });
            self.core.events_pending(&attempt.attempt_id);
        }
    }

    // ------------------------------------------------------------- the run

    /// Prepare, run the steps, hold the environment and collect outputs.
    /// Returns the attempt's outcome.
    fn execute(&mut self) -> Outcome {
        if let Err(outcome) = self.prepare() {
            return outcome;
        }
        if self.is_detaching() {
            return Outcome::Succeeded;
        }
        self.run_steps();
        if self.is_detaching() {
            return Outcome::Succeeded;
        }
        self.hold_environment();
        if self.is_detaching() {
            return Outcome::Succeeded;
        }
        self.finish_after_steps()
    }

    /// Continue a resumed attempt from the journal state it was in before
    /// the worker daemon restarted.
    fn execute_resumed(&mut self, state: LocalAttemptState) -> Outcome {
        self.note(
            SYSTEM_STEP,
            "worker restarted; re-attached to running attempt seamlessly",
        );
        self.monitor = spawn_monitor(self.core, self.handle, &self.workspace);
        match state {
            LocalAttemptState::StartAuthorized | LocalAttemptState::Preparing => {
                if !self.materialized {
                    if let Err(outcome) = self.finish_preparing_after_restart() {
                        return outcome;
                    }
                    if self.is_detaching() {
                        return Outcome::Succeeded;
                    }
                }
                self.run_steps();
                if self.is_detaching() {
                    return Outcome::Succeeded;
                }
                self.hold_environment();
                if self.is_detaching() {
                    return Outcome::Succeeded;
                }
                self.finish_after_steps()
            }
            LocalAttemptState::Running => {
                self.reattach_ready_services();
                self.run_remaining_steps();
                if self.is_detaching() {
                    return Outcome::Succeeded;
                }
                self.skip_unreached(false);
                self.hold_environment();
                if self.is_detaching() {
                    return Outcome::Succeeded;
                }
                self.finish_after_steps()
            }
            LocalAttemptState::EnvironmentHeld => {
                self.reattach_ready_services();
                self.wait_environment_held();
                if self.is_detaching() {
                    return Outcome::Succeeded;
                }
                self.finish_after_steps()
            }
            LocalAttemptState::Collecting => {
                let outcome = match self.handle.stop_reason() {
                    Some(reason) => reason.outcome(),
                    None => self.failure.clone().unwrap_or(Outcome::Succeeded),
                };
                self.stop_scope(self.grace());
                if !self.stopped() {
                    self.collect_outputs();
                }
                outcome
            }
            _ => self.failure.clone().unwrap_or(Outcome::Succeeded),
        }
    }

    /// Continue an unspawned attempt (`StartAuthorized` or `Preparing` before
    /// any scope existed) after a worker restart.
    fn execute_resumed_unspawned(&mut self, state: LocalAttemptState) -> Outcome {
        if state == LocalAttemptState::StartAuthorized {
            return self.execute();
        }
        // Already in `Preparing` in the journal: reopen/create spool, clean any
        // partial workspace, create scope, materialize, and continue normally.
        let outputs = &self.offer.spec.outputs;
        self.logs = Some(self.core.logs.open_live(
            &self.attempt,
            &self.core.journal,
            outputs.max_log_bytes,
        ));
        self.note(
            SYSTEM_STEP,
            "worker restarted while preparing; resuming attempt seamlessly",
        );
        if let Err(detail) = self.check_spec() {
            return Outcome::Rejected { detail };
        }
        if let Err(outcome) = self.finish_preparing_after_restart() {
            return outcome;
        }
        if self.is_detaching() {
            return Outcome::Succeeded;
        }
        self.run_steps();
        if self.is_detaching() {
            return Outcome::Succeeded;
        }
        self.hold_environment();
        if self.is_detaching() {
            return Outcome::Succeeded;
        }
        self.finish_after_steps()
    }

    fn finish_preparing_after_restart(&mut self) -> Result<(), Outcome> {
        let stop_outcome = |handle: &AttemptHandle| {
            handle
                .stop_reason()
                .map(|reason| reason.outcome())
                .unwrap_or(Outcome::Cancelled)
        };
        if self.workspace.exists() {
            let _ = bella_materialize::remove_tree(&self.workspace);
        }
        let workspace = self.workspace.to_string_lossy().into_owned();
        let id = self.id().clone();
        if self
            .journal(|tx| tx.set_workspace(&id, &workspace))
            .is_err()
        {
            return Err(stop_outcome(self.handle));
        }
        if let Err(error) = std::fs::create_dir_all(&self.tmp) {
            return Err(Outcome::InfraInterrupted {
                detail: format!("the workspace could not be created: {error}"),
            });
        }
        if let Err(detail) = self.ensure_scope() {
            return Err(Outcome::InfraInterrupted { detail });
        }
        self.handle.mark_started(self.core.clock.now());
        self.save_resume_state();
        if let Err(outcome) = self.materialize() {
            return Err(if self.stopped() {
                stop_outcome(self.handle)
            } else {
                outcome
            });
        }
        self.mount_caches();
        if self.monitor.is_none() {
            self.monitor = spawn_monitor(self.core, self.handle, &self.workspace);
        }
        self.save_resume_state();
        if self.stopped() {
            return Err(stop_outcome(self.handle));
        }
        Ok(())
    }

    fn finish_after_steps(&mut self) -> Outcome {
        self.handle.observations().end(self.core.clock.now());
        // The outcome is decided by what the steps did, or by what stopped
        // them. Nothing after this point changes it.
        let outcome = match self.handle.stop_reason() {
            Some(reason) => reason.outcome(),
            None => self.failure.clone().unwrap_or(Outcome::Succeeded),
        };
        // Services and anything a step left in the background end here.
        self.stop_scope(self.grace());
        if !self.stopped() {
            self.collect();
        }
        outcome
    }

    fn measure(&self) -> (UsageSummary, Option<LimitHits>) {
        let guard = self
            .handle
            .scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let measured = guard.as_ref().and_then(|scope| scope.usage().ok());
        let hits = guard
            .as_ref()
            .and_then(|scope| scope.limit_hits().ok().flatten());
        let complete = measured.is_some();
        if let Some(usage) = measured {
            self.handle.record_usage(usage, self.core.clock.now());
        }
        drop(guard);
        let mut usage = self.handle.usage();
        if !complete {
            usage.coverage =
                Some(MeasurementCoverage::Unavailable.with_observation(usage.coverage));
        }
        (usage, hits)
    }

    /// Report the outcome, run the cleanup steps and release or quarantine
    /// the attempt.
    fn conclude(&mut self, mut outcome: Outcome) {
        self.handle.resumable.store(false, Ordering::SeqCst);
        let (mut usage, hits) = self.measure();
        if matches!(outcome, Outcome::Failed { .. })
            && let Some(hits) = hits
            && (hits.memory > 0 || hits.processes > 0)
        {
            // A limit ended it, not the job's own logic.
            let detail = if hits.memory > 0 {
                let reserved = self.offer.reservation.memory_bytes;
                usage.exhausted_memory_limit_bytes = self.limits().memory_bytes;
                let limit = usage.exhausted_memory_limit_bytes.map_or_else(
                    || "with an unknown limit".to_string(),
                    |bytes| format!("against a limit of {bytes} bytes"),
                );
                format!(
                    "the attempt hit its memory limit {} time(s): peak {} bytes {limit} ({reserved} bytes reserved)",
                    hits.memory, usage.memory_peak_bytes
                )
            } else {
                format!(
                    "the attempt hit its process limit {} time(s) with {} process(es) running",
                    hits.processes, usage.processes
                )
            };
            self.note(SYSTEM_STEP, &detail);
            outcome = Outcome::ResourceExhausted { detail };
        }
        if let Outcome::Rejected { detail }
        | Outcome::InfraInterrupted { detail }
        | Outcome::ResourceExhausted { detail } = &outcome
        {
            self.note(SYSTEM_STEP, detail);
        }
        if self.logs.as_ref().is_some_and(|logs| logs.truncated()) {
            tracing::info!(attempt = %self.id(), "the attempt's log was truncated at its allowance");
        }

        let (id, attempt) = (self.id().clone(), self.attempt.clone());
        let journaled = self.core.tx(|tx| {
            if tx.record_outcome(&id, &outcome, &usage)? {
                tx.append_event(
                    &attempt,
                    AttemptEvent::Exited {
                        outcome: outcome.clone(),
                        usage: usage.clone(),
                    },
                )?;
            }
            tx.set_state(&id, LocalAttemptState::Cleaning)?;
            tx.append_event(
                &attempt,
                AttemptEvent::Cleanup {
                    state: CleanupState::WorkerAcknowledged,
                    detail: "cleanup started".to_string(),
                },
            )?;
            Ok(())
        });
        if let Err(error) = journaled {
            tracing::error!(attempt = %id, %error, "could not journal the end of an attempt");
        }
        self.handle.set_state(LocalAttemptState::Cleaning);
        self.core.events_pending(&id);
        self.core.heartbeat_wake.notify_one();

        self.run_cleanup_steps();
        self.skip_unreached(true);

        self.handle.mark_done();
        if let Some(monitor) = self.monitor.take() {
            let _ = monitor.join();
        }
        let pumps = std::mem::take(&mut self.pumps);
        finish_cleanup(self.core, self.handle, &pumps, None);
    }

    /// Cleanup steps always run, whatever ended the attempt, within the
    /// job's cleanup timeout.
    fn run_cleanup_steps(&mut self) {
        let steps: Vec<StepSpec> = self
            .offer
            .spec
            .steps
            .iter()
            .filter(|step| step.kind == StepKind::Cleanup)
            .cloned()
            .collect();
        if steps.is_empty() || !self.materialized {
            return;
        }
        let budget = Instant::now() + Duration::from_secs(self.offer.spec.cleanup_timeout_secs);
        for step in &steps {
            if Instant::now() >= budget {
                self.note(
                    &step.name,
                    "the cleanup step was skipped: the job's cleanup timeout was used up",
                );
                break;
            }
            self.run_task(step, Some(budget));
        }
    }
}

fn past_limit(what: &str, secs: u64) -> String {
    format!(
        "{what} has passed its time limit of {secs} s. It keeps running for as long as it prints \
         something or uses CPU. If it always takes this long, raise `timeout` in builderella.toml."
    )
}

/// Collect the exit status of a process whose scope was just stopped.
fn reap(child: &mut dyn Child) {
    let deadline = Instant::now() + REAP_LIMIT;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            _ => return,
        }
    }
}

/// Store one regular file in the controller's object store.
fn upload(core: &Core, path: &Path) -> Result<(Digest, u64), String> {
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let regular = file.metadata().map(|meta| meta.is_file()).unwrap_or(false);
    if !regular {
        return Err("it is not a regular file".to_string());
    }
    core.cache
        .remote()
        .put(&mut file, None)
        .map_err(|error| error.to_string())
}

/// The object a materialization error blames, when it blames one.
fn damaged_object(error: &MaterializeError) -> Option<&Digest> {
    match error {
        MaterializeError::DigestMismatch { digest, .. }
        | MaterializeError::ObjectTooLong { digest, .. }
        | MaterializeError::ObjectTooShort { digest, .. }
        | MaterializeError::Store { digest, .. } => Some(digest),
        _ => None,
    }
}

/// Is the error about the snapshot itself, so that no machine like this
/// one could run it, rather than about missing objects or local I/O?
fn cannot_run_as_specified(error: &MaterializeError) -> bool {
    matches!(
        error,
        MaterializeError::InvalidManifest(_)
            | MaterializeError::TooManyEntries { .. }
            | MaterializeError::TooManyBytes { .. }
            | MaterializeError::LinkInPath { .. }
            | MaterializeError::Conflict { .. }
            | MaterializeError::SymlinkEscapes { .. }
            | MaterializeError::SymlinksTooComplex { .. }
            | MaterializeError::UnsafePath { .. }
            | MaterializeError::Incompatible(_)
            | MaterializeError::SymlinksUnsupported { .. }
    )
}

/// Measure the workspace until the attempt is done. What it uses beyond its
/// scratch disk reservation is charged to it and reported.
///
/// An attempt that reserves no disk is not measured: with some 100 000 files
/// the listing alone would cost more than it tells.
fn spawn_monitor(
    core: &Arc<Core>,
    handle: &Arc<AttemptHandle>,
    workspace: &Path,
) -> Option<JoinHandle<()>> {
    if handle.offer.reservation.disk_bytes == 0 {
        return None;
    }
    let interval = core.tuning.disk_check_interval;
    let handle = handle.clone();
    let workspace = workspace.to_path_buf();
    std::thread::Builder::new()
        .name(format!("bella-disk-{}", short_id(handle.id())))
        .spawn(move || {
            while !handle.is_done() {
                let excluded = handle.mounted_cache_paths();
                let started = Instant::now();
                let used = collect::tree_bytes_excluding(&workspace, &excluded);
                handle.disk_bytes.store(used, Ordering::SeqCst);
                handle.sleep_until_done(interval.max(started.elapsed() * DISK_CHECK_REST));
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct DelayedExitChild {
        polls_until_exit: Arc<AtomicUsize>,
        reaped: Arc<AtomicBool>,
    }

    impl Child for DelayedExitChild {
        fn pid(&self) -> u32 {
            42
        }

        fn wait(&mut self) -> std::io::Result<ExitInfo> {
            self.reaped.store(true, Ordering::SeqCst);
            Ok(ExitInfo {
                code: Some(0),
                signal: None,
            })
        }

        fn try_wait(&mut self) -> std::io::Result<Option<ExitInfo>> {
            let cur = self.polls_until_exit.load(Ordering::SeqCst);
            if cur == 0 {
                self.reaped.store(true, Ordering::SeqCst);
                Ok(Some(ExitInfo {
                    code: Some(0),
                    signal: None,
                }))
            } else {
                self.polls_until_exit.store(cur - 1, Ordering::SeqCst);
                Ok(None)
            }
        }
    }

    fn dummy_meta() -> StepShimMeta {
        StepShimMeta {
            step: "build".into(),
            is_service: false,
            shim_pid: 42,
            stdout_path: PathBuf::from("out"),
            stderr_path: PathBuf::from("err"),
            exit_path: PathBuf::from("exit"),
            activity_path: PathBuf::from("activity"),
            started_at_ms: 0,
        }
    }

    #[test]
    fn reap_exited_child_waits_briefly_and_clears_slot() {
        let reaped = Arc::new(AtomicBool::new(false));
        let mut slot: Option<Box<dyn Child>> = Some(Box::new(DelayedExitChild {
            polls_until_exit: Arc::new(AtomicUsize::new(3)),
            reaped: reaped.clone(),
        }));
        reap_exited_child(&mut slot);
        assert!(reaped.load(Ordering::SeqCst));
        assert!(slot.is_none());
    }

    #[test]
    fn shimmed_process_drop_reaps_exited_but_never_touches_detached_child() {
        // Detached live shim (`exited: None`): Drop must leave it untouched.
        let detached_reaped = Arc::new(AtomicBool::new(false));
        let detached = ShimmedProcess {
            meta: dummy_meta(),
            direct_child: Some(Box::new(DelayedExitChild {
                polls_until_exit: Arc::new(AtomicUsize::new(0)),
                reaped: detached_reaped.clone(),
            })),
            stdout_pump: 0,
            stderr_pump: 0,
            exited: None,
            missing_since: None,
        };
        drop(detached);
        assert!(
            !detached_reaped.load(Ordering::SeqCst),
            "detached live shim must not be waited on during shutdown"
        );

        // Finished shim (`exited: Some(..)`): Drop must reap lingering child.
        let exited_reaped = Arc::new(AtomicBool::new(false));
        let finished = ShimmedProcess {
            meta: dummy_meta(),
            direct_child: Some(Box::new(DelayedExitChild {
                polls_until_exit: Arc::new(AtomicUsize::new(0)),
                reaped: exited_reaped.clone(),
            })),
            stdout_pump: 0,
            stderr_pump: 0,
            exited: Some(ShimExit {
                code: Some(0),
                signal: None,
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_received: 0,
                stderr_received: 0,
                stdout_truncated: false,
                stderr_truncated: false,
                finished_at_ms: 0,
                spawn_error: None,
                deadline_stopped: false,
            }),
            missing_since: None,
        };
        drop(finished);
        assert!(
            exited_reaped.load(Ordering::SeqCst),
            "exited shim must be reaped to prevent Linux zombies"
        );
    }

    struct CountingContainsScope {
        contains_calls: Arc<AtomicUsize>,
        contains_result: bool,
    }

    impl Scope for CountingContainsScope {
        fn identity(&self) -> bella_core::protocol::ScopeIdentity {
            bella_core::protocol::ScopeIdentity {
                kind: bella_core::protocol::ScopeKind::UnixProcessGroup,
                name: "test".into(),
                detail: String::new(),
            }
        }

        fn spawn(
            &mut self,
            _spec: &bella_contain::ProcessSpec,
        ) -> Result<bella_contain::Spawned, bella_contain::ContainError> {
            Err(bella_contain::ContainError::Unsupported("mock"))
        }

        fn usage(&self) -> Result<bella_core::protocol::UsageSummary, bella_contain::ContainError> {
            Ok(bella_core::protocol::UsageSummary::default())
        }

        fn members(&self) -> Result<bella_contain::Membership, bella_contain::ContainError> {
            Ok(bella_contain::Membership::Empty)
        }

        fn contains_pid(&self, _pid: u32) -> Result<bool, bella_contain::ContainError> {
            self.contains_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.contains_result)
        }

        fn set_limits(&mut self, _limits: &Limits) -> Result<(), bella_contain::ContainError> {
            Ok(())
        }

        fn pause(&mut self) -> Result<(), bella_contain::ContainError> {
            Ok(())
        }

        fn resume(&mut self) -> Result<(), bella_contain::ContainError> {
            Ok(())
        }

        fn terminate(&mut self) -> Result<(), bella_contain::ContainError> {
            Ok(())
        }

        fn kill(&mut self) -> Result<(), bella_contain::ContainError> {
            Ok(())
        }

        fn destroy(self: Box<Self>) -> Result<String, bella_contain::ContainError> {
            Ok(String::new())
        }
    }

    #[test]
    fn shimmed_poll_skips_scope_contains_pid_while_direct_child_is_alive() {
        let dir = tempfile::tempdir().unwrap();
        let mut meta = dummy_meta();
        meta.exit_path = dir.path().join("exit.json");

        let contains_calls = Arc::new(AtomicUsize::new(0));
        let scope: Mutex<Option<Box<dyn Scope>>> =
            Mutex::new(Some(Box::new(CountingContainsScope {
                contains_calls: contains_calls.clone(),
                contains_result: true,
            })));

        let polls_left = Arc::new(AtomicUsize::new(2));
        let reaped = Arc::new(AtomicBool::new(false));
        let mut proc = StepProcess::Shimmed(Box::new(ShimmedProcess {
            meta,
            direct_child: Some(Box::new(DelayedExitChild {
                polls_until_exit: polls_left,
                reaped,
            })),
            stdout_pump: 0,
            stderr_pump: 0,
            exited: None,
            missing_since: None,
        }));

        // First two polls: direct child is still alive, so scope.contains_pid is never called.
        assert!(matches!(
            proc.try_poll_with_scope(&scope).unwrap(),
            ProcessPoll::Running
        ));
        assert!(matches!(
            proc.try_poll_with_scope(&scope).unwrap(),
            ProcessPoll::Running
        ));
        assert_eq!(contains_calls.load(Ordering::SeqCst), 0);

        // Third poll: direct child exits without exit.json, so poll falls back to scope.contains_pid.
        assert!(matches!(
            proc.try_poll_with_scope(&scope).unwrap(),
            ProcessPoll::Running
        ));
        assert_eq!(contains_calls.load(Ordering::SeqCst), 1);
    }
}
