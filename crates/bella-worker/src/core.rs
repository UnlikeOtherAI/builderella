//! The daemon's shared state: startup and recovery, the protection loop and
//! the handling of controller messages. Everything here is synchronous and
//! runs on blocking threads.

use crate::cache::ObjectCache;
use crate::lock::InstanceLock;
use crate::observations::Observations;
use crate::runner;
use crate::spool::LogHub;
use crate::workspace_cache::WorkspaceCachePool;
use crate::{CACHE_DIR, JOURNAL_FILE, SPOOL_DIR, Tuning, WorkerConfig};
use bella_contain::{ContainError, Containment, Limits, Scope};
use bella_core::job::{Outcome, QueueReasonCode};
use bella_core::machine::{
    AvailabilityFlag, Hardware, Inventory, LocalControl, MachinePolicy, Telemetry,
};
use bella_core::platform::Os;
use bella_core::protocol::{
    AttemptEvent, AttemptRef, CommandEnvelope, CommandResult, ControllerCommand, ControllerMsg,
    ExecutionAuthority, Heartbeat, LocalAttemptState, Offer, OfferDecision, PROTOCOL_VERSION,
    ReconcileAction, ReconcileVerdict, RejectCode, StepState, UsageSummary, WorkerMsg,
};
use bella_core::resources::ResourceVector;
use bella_core::snapshot::Manifest;
use bella_core::store::StoreError;
use bella_core::{AttemptId, BootId, Clock, CommandId, FleetId, MachineId, UnixMillis};
use bella_journal::{
    ExpiryReason, HoldOutcome, Journal, JournalError, JournalTx, RecoveredAttempt, RecoveryAction,
    RevokeOutcome, StartDecision,
};
use bella_probe::{ManagedUsage, Sampler};
use bella_protect::{Action, Budget, Grant, History, Input};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Extra free space above the machine policy's disk floor aimed for when
/// evicting idle caches under disk pressure, so the worker does not immediately
/// flap back into `disk_low` on the next job.
const DISK_PRESSURE_RECOVERY_HEADROOM_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Minimum delay between consecutive disk-pressure cache eviction passes when
/// an eviction pass reclaimed space. If nothing was evictable, the worker backs
/// off to `tuning.cache_gc_interval` so non-worker disk usage does not cause
/// repeated scans.
const DISK_PRESSURE_GC_COOLDOWN: Duration = Duration::from_secs(60);

/// Compute the target free-space threshold for disk-pressure cache eviction,
/// or `None` when the work volume is safely above the policy floor.
fn disk_pressure_target_free(
    policy: &MachinePolicy,
    telemetry: Option<&Telemetry>,
    disk_full: bool,
) -> Option<u64> {
    let sample = telemetry?;
    if sample.disk_total_bytes == 0 {
        return None;
    }
    let floor = policy.disk_floor_bytes(sample.disk_total_bytes);
    if !disk_full && (floor == 0 || sample.disk_free_bytes >= floor) {
        return None;
    }
    Some(
        floor
            .saturating_add(DISK_PRESSURE_RECOVERY_HEADROOM_BYTES)
            .min(sample.disk_total_bytes),
    )
}

/// The daemon could not start or had to stop.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    /// Another daemon holds the lock of this data directory.
    #[error("another worker is already running on {}", path.display())]
    AlreadyRunning { path: PathBuf },
    /// The journal holds no enrollment; see `store_enrollment`.
    #[error("this machine is not enrolled: the journal holds no enrollment")]
    NotEnrolled,
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error("containment: {0}")]
    Contain(#[from] ContainError),
    #[error("object cache: {0}")]
    Store(#[from] StoreError),
    #[error("could not {action} {}: {source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Internal(String),
}

impl WorkerError {
    pub(crate) fn io(action: &'static str, path: &Path, source: std::io::Error) -> Self {
        WorkerError::Io {
            action,
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Where the protection loop gets its observations.
///
/// The daemon stamps each sample with its own clock, so an implementation
/// does not have to fill `sampled_at`.
pub trait TelemetrySource: Send {
    /// One observation of the host. `managed` is what the daemon's scopes
    /// are using.
    fn sample(&mut self, managed: ManagedUsage) -> Telemetry;
}

struct ProbeSource(Sampler);

impl TelemetrySource for ProbeSource {
    fn sample(&mut self, managed: ManagedUsage) -> Telemetry {
        self.0.sample(managed)
    }
}

/// Why an attempt is being stopped before its steps finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// The controller cancelled it, or disowned it during reconciliation.
    Cancelled,
    /// `valid_until` plus the permitted disconnected time passed.
    AuthorityLapsed,
    /// The attempt's absolute deadline passed.
    HardDeadline,
    /// The daemon is shutting down and stopping non-resumable work.
    Shutdown,
    /// The daemon is restarting/upgrading cleanly: detach from resumable
    /// attempts without stopping their containment scopes or workspaces so the
    /// next daemon process re-adopts and finishes them seamlessly.
    Detach,
    /// The journal could not record a step, so nothing more may run.
    JournalFailure(String),
}

impl StopReason {
    pub(crate) fn outcome(&self) -> Outcome {
        match self {
            StopReason::Cancelled => Outcome::Cancelled,
            StopReason::AuthorityLapsed => Outcome::InfraInterrupted {
                detail: "the execution authority lapsed without controller contact; the worker stopped the attempt on its own".to_string(),
            },
            StopReason::HardDeadline => Outcome::TimedOut { step: None },
            StopReason::Shutdown | StopReason::Detach => Outcome::InfraInterrupted {
                detail: "the worker was shut down while the attempt was running".to_string(),
            },
            StopReason::JournalFailure(error) => Outcome::InfraInterrupted {
                detail: format!("the worker's journal failed: {error}"),
            },
        }
    }
}

#[derive(Default)]
struct StopState {
    reason: Option<StopReason>,
    /// Grace between the polite stop and the kill, when the request named one.
    grace: Option<Duration>,
    finish_environment: bool,
    /// The attempt's threads have nothing left to wait for.
    done: bool,
}

/// What the daemon keeps in memory about one attempt that holds resources.
pub(crate) struct AttemptHandle {
    pub attempt: AttemptRef,
    pub offer: Arc<Offer>,
    stop: Mutex<StopState>,
    stop_changed: Condvar,
    /// The scope that owns the attempt's processes, once created.
    pub scope: Mutex<Option<Box<dyn Scope>>>,
    observations: Mutex<Observations>,
    pub disk_bytes: AtomicU64,
    /// The protection loop holds the processes where they are. Changed only
    /// under the lock of `scope`.
    paused: AtomicBool,
    /// How long the running step has done nothing.
    pub idle_ms: AtomicU64,
    /// Processes may exist.
    pub started: AtomicBool,
    started_at: Mutex<Option<UnixMillis>>,
    state: Mutex<LocalAttemptState>,
    /// A runner or cleanup thread is working on the attempt.
    pub busy: AtomicBool,
    /// True when the attempt uses detached step shims and can survive a daemon
    /// restart without interrupting running steps.
    pub resumable: AtomicBool,
    /// Why the last cleanup pass could not release the attempt.
    quarantine: Mutex<Option<String>>,
    /// Consecutive cleanup retries that failed with the same quarantine reason.
    quarantine_retries: AtomicU32,
    last_cleanup_try: Mutex<Option<Instant>>,
}

impl AttemptHandle {
    pub(crate) fn new(offer: Offer, state: LocalAttemptState) -> Arc<Self> {
        Arc::new(Self {
            attempt: offer.attempt.clone(),
            offer: Arc::new(offer),
            stop: Mutex::new(StopState::default()),
            stop_changed: Condvar::new(),
            scope: Mutex::new(None),
            observations: Mutex::default(),
            disk_bytes: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            idle_ms: AtomicU64::new(0),
            started: AtomicBool::new(false),
            started_at: Mutex::new(None),
            state: Mutex::new(state),
            busy: AtomicBool::new(false),
            resumable: AtomicBool::new(false),
            quarantine: Mutex::new(None),
            quarantine_retries: AtomicU32::new(0),
            last_cleanup_try: Mutex::new(None),
        })
    }

    pub(crate) fn observations(&self) -> MutexGuard<'_, Observations> {
        self.observations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn mounted_cache_paths(&self) -> Vec<PathBuf> {
        self.observations().paths()
    }

    pub(crate) fn id(&self) -> &AttemptId {
        &self.attempt.attempt_id
    }

    fn stop_state(&self) -> MutexGuard<'_, StopState> {
        self.stop.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask the attempt to stop. The first reason stands; a later request
    /// can only shorten the grace. Returns whether this call set the reason.
    pub(crate) fn request_stop(&self, reason: StopReason, grace: Option<Duration>) -> bool {
        let mut stop = self.stop_state();
        let first = stop.reason.is_none();
        if first {
            stop.reason = Some(reason);
        }
        if let Some(grace) = grace {
            stop.grace = Some(stop.grace.map_or(grace, |current| current.min(grace)));
        }
        drop(stop);
        self.stop_changed.notify_all();
        first
    }

    pub(crate) fn stop_reason(&self) -> Option<StopReason> {
        self.stop_state().reason.clone()
    }

    pub(crate) fn is_detaching(&self) -> bool {
        self.stop_state().reason == Some(StopReason::Detach)
    }

    pub(crate) fn stop_grace(&self) -> Option<Duration> {
        self.stop_state().grace
    }

    pub(crate) fn finish_environment(&self) {
        self.stop_state().finish_environment = true;
        self.stop_changed.notify_all();
    }

    pub(crate) fn environment_finished(&self) -> bool {
        self.stop_state().finish_environment
    }

    /// Tell the attempt's helper threads that nothing is left to do.
    pub(crate) fn mark_done(&self) {
        self.stop_state().done = true;
        self.stop_changed.notify_all();
    }

    pub(crate) fn is_done(&self) -> bool {
        self.stop_state().done
    }

    /// Sleep for `limit`, waking early when a stop or the end of an
    /// environment is requested or the attempt is done.
    pub(crate) fn sleep(&self, limit: Duration) {
        let stop = self.stop_state();
        if stop.reason.is_some() || stop.done {
            // The caller is already reacting; do not spin without pause.
            drop(stop);
            std::thread::sleep(limit.min(Duration::from_millis(5)));
            return;
        }
        let _ = self
            .stop_changed
            .wait_timeout(stop, limit)
            .unwrap_or_else(PoisonError::into_inner);
    }

    /// Sleep for `limit` unless the attempt is done first.
    pub(crate) fn sleep_until_done(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut stop = self.stop_state();
        while !stop.done {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, _) = self
                .stop_changed
                .wait_timeout(stop, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            stop = guard;
        }
    }

    pub(crate) fn state(&self) -> LocalAttemptState {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_state(&self, state: LocalAttemptState) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }

    pub(crate) fn usage(&self) -> UsageSummary {
        self.sampled_usage().0
    }

    fn sampled_usage(&self) -> (UsageSummary, Option<UnixMillis>) {
        let (mut usage, sampled_at) = self.observations().snapshot();
        usage.disk_bytes = self.disk_bytes.load(Ordering::SeqCst);
        usage.paused = self.is_paused();
        usage.idle_ms = self.idle_ms.load(Ordering::SeqCst);
        (usage, sampled_at)
    }

    pub(crate) fn record_usage(&self, measured: UsageSummary, now: UnixMillis) {
        self.observations().record(measured, now);
    }

    /// Protection needs the current counters even while the scope is preparing.
    fn refresh_and_read_cpu_mem(&self, now: UnixMillis) -> (u64, u64) {
        if let Ok(guard) = self.scope.try_lock()
            && let Some(measured) = guard.as_ref().and_then(|scope| scope.usage().ok())
        {
            self.record_usage(measured, now);
        }
        self.observations().cpu_memory()
    }

    pub(crate) fn cached_cpu_time_ms(&self) -> (u64, Option<UnixMillis>) {
        self.observations().cpu()
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Hold the processes in `scope`, which is this attempt's, or let them
    /// go on.
    pub(crate) fn hold(&self, scope: &mut dyn Scope, paused: bool) -> Result<(), ContainError> {
        if paused {
            // Some of them may be held even if this fails.
            self.paused.store(true, Ordering::SeqCst);
            scope.pause().inspect_err(|_| {
                if scope.resume().is_ok() {
                    self.paused.store(false, Ordering::SeqCst);
                }
            })
        } else {
            scope.resume()?;
            self.paused.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    /// The scope was stopped, which lets held processes go first.
    pub(crate) fn scope_stopped(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub(crate) fn mark_started(&self, now: UnixMillis) {
        self.started.store(true, Ordering::SeqCst);
        *self
            .started_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(now);
    }

    pub(crate) fn started_at(&self) -> Option<UnixMillis> {
        *self
            .started_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn clear_quarantine(&self) {
        *self
            .quarantine
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.quarantine_retries.store(0, Ordering::SeqCst);
        *self
            .last_cleanup_try
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    /// Record a failed cleanup pass. Returns `(reason_changed, consecutive_count)`.
    pub(crate) fn record_quarantine_failure(&self, reason: String) -> (bool, u32) {
        let mut guard = self
            .quarantine
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let changed = guard.as_deref() != Some(reason.as_str());
        *guard = Some(reason);
        let count = if changed {
            self.quarantine_retries.store(1, Ordering::SeqCst);
            1
        } else {
            self.quarantine_retries
                .fetch_add(1, Ordering::SeqCst)
                .saturating_add(1)
        };
        drop(guard);
        *self
            .last_cleanup_try
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        (changed, count)
    }

    fn cleanup_retry_due(&self, interval: Duration) -> bool {
        self.last_cleanup_try
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none_or(|at| at.elapsed() >= interval)
    }

    fn grant(&self) -> Grant {
        let started = self.started.load(Ordering::SeqCst);
        let usage = self.usage();
        Grant {
            attempt_id: self.id().clone(),
            reserved: self.offer.reservation.clone(),
            memory_used_bytes: started.then_some(usage.memory_current_bytes),
            memory_peak_bytes: started.then_some(usage.memory_peak_bytes),
            cpu_used_milli: None,
            disk_used_bytes: started.then_some(usage.disk_bytes),
            started,
            priority: self.offer.spec.priority,
            retry_class: self.offer.spec.retry_class,
            started_at: *self
                .started_at
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            paused: self.is_paused(),
            working: self.offer.spec.environment.is_none()
                && matches!(
                    self.state(),
                    LocalAttemptState::Preparing | LocalAttemptState::Running
                ),
        }
    }
}

/// What changes with every pass of the protection loop or every command.
struct State {
    policy: MachinePolicy,
    control: LocalControl,
    /// Drain requested by the controller, on top of the owner's own.
    controller_drain: bool,
    attempts: BTreeMap<AttemptId, Arc<AttemptHandle>>,
    history: History,
    telemetry: Option<Telemetry>,
    managed: ManagedUsage,
    budget: Option<Budget>,
    admitting: bool,
    flags: Vec<AvailabilityFlag>,
    /// A journal write failed for lack of space and the reserve was released.
    disk_full: bool,
    last_applied_command: Option<CommandId>,
    last_cache_gc: Instant,
    next_disk_pressure_gc: Option<Instant>,
    last_journal_gc: Instant,
}

/// State of the current control connection.
#[derive(Default)]
struct ConnState {
    connected: bool,
    generation: u64,
    heartbeat_seq: u64,
    /// `Reconcile` was applied; commands are accepted and the outbox flows.
    reconciled: bool,
    /// Highest event sequence handed to this connection, per attempt.
    event_sent: HashMap<AttemptId, u64>,
    /// When unacknowledged in-flight events last made progress, per attempt.
    event_in_flight_since: HashMap<AttemptId, UnixMillis>,
    /// Coalesces bursts of duplicate `EventsAcked` replies from a sequence gap.
    event_last_rewind: HashMap<AttemptId, (u64, UnixMillis)>,
}

/// The daemon.
pub(crate) struct Core {
    pub work_root: PathBuf,
    pub tuning: Tuning,
    pub clock: Arc<dyn Clock>,
    pub journal: Journal,
    pub containment: Box<dyn Containment>,
    pub cache: Arc<ObjectCache>,
    pub workspace_caches: Arc<WorkspaceCachePool>,
    pub logs: LogHub,
    /// Events or log bytes are waiting for the connection.
    pub wake: Arc<Notify>,
    /// A heartbeat should go out now.
    pub heartbeat_wake: Arc<Notify>,
    pub machine_id: MachineId,
    pub fleet_id: FleetId,
    pub boot_id: BootId,
    pub inventory: tokio::sync::watch::Sender<Inventory>,
    /// Capabilities that were previously `Installed` and timed out during
    /// startup probing, seeded into periodic refresh hysteresis at strike 1.
    pub startup_suspect_capabilities: BTreeSet<String>,
    pub system_env: BTreeMap<String, String>,
    /// Command prefix for detached step shims (`[exe, "__step-shim"]`), if enabled.
    pub shim_command: Option<Vec<String>>,
    /// Set as soon as graceful shutdown starts so new offers are declined.
    shutting_down: AtomicBool,
    state: Mutex<State>,
    conn: Mutex<ConnState>,
    /// Serializes outbound collection, connection resets, and delivery
    /// acknowledgements so an orphaned `spawn_blocking` call from a dropped
    /// connection can never advance `sent` cursors after a new connection
    /// calls `reset_sent()`.
    outbound_lock: Mutex<()>,
    sampler: Mutex<Box<dyn TelemetrySource>>,
    /// Attempts with events the connection has not been handed yet.
    pending_events: Mutex<BTreeSet<AttemptId>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// CPU time of scopes that are gone, so the managed total only grows.
    finished_cpu_ms: AtomicU64,
    /// Prevents overlapping background cache GC passes.
    cache_gc_running: Arc<AtomicBool>,
    /// Cached case-sensitivity of `work_root` (avoids probe file create/unlink per offer/attempt).
    work_root_case_sensitive: OnceLock<bool>,
    stopping: Mutex<bool>,
    stopping_changed: Condvar,
    _lock: InstanceLock,
}

fn create_dir(path: &Path) -> Result<(), WorkerError> {
    std::fs::create_dir_all(path)
        .map_err(|source| WorkerError::io("create the directory", path, source))
}

impl Core {
    /// Open the data directory, recover the journal against the current
    /// boot and settle every attempt it holds. Returns once the daemon is
    /// ready to connect.
    pub(crate) fn start(config: WorkerConfig) -> Result<Arc<Self>, WorkerError> {
        let WorkerConfig {
            data_dir,
            work_root,
            remote,
            connector: _,
            containment,
            clock,
            tuning,
            worker_version,
            hooks,
        } = config;
        create_dir(&data_dir)?;
        let lock = InstanceLock::acquire(&data_dir)?;
        create_dir(&work_root)?;
        let spool_root = data_dir.join(SPOOL_DIR);
        create_dir(&spool_root)?;

        let journal = Journal::open(data_dir.join(JOURNAL_FILE), clock.clone())?;
        let enrollment = journal.enrollment()?.ok_or(WorkerError::NotEnrolled)?;
        let boot_id = hooks.boot_id.unwrap_or_else(bella_probe::boot_id);
        let recovered = journal.recover(&boot_id)?;
        let now = clock.now();
        if let Err(error) = journal.expire(now) {
            tracing::warn!(%error, "could not expire journaled attempts at startup");
        }

        let containment = match containment {
            Some(containment) => containment,
            None => bella_contain::native()?,
        };
        let cache = Arc::new(ObjectCache::open(&data_dir.join(CACHE_DIR), remote)?);
        let workspace_caches = Arc::new(WorkspaceCachePool::new(&work_root));
        let (inventory, startup_suspect_capabilities) = match hooks.inventory {
            Some(inventory) => (inventory, BTreeSet::new()),
            None => {
                let built =
                    crate::inventory::build(&data_dir, containment.as_ref(), &worker_version);
                (built.inventory, built.startup_suspects)
            }
        };
        let sampler: Box<dyn TelemetrySource> = match hooks.telemetry {
            Some(source) => source,
            None => Box::new(ProbeSource(Sampler::with_clock(&work_root, clock.clone()))),
        };
        let wake = Arc::new(Notify::new());
        let logs = LogHub::new_with_coalescing(
            spool_root,
            tuning.spool_segment_bytes,
            tuning.log_coalesce_window,
            tuning.log_coalesce_bytes,
            wake.clone(),
        );
        let control = journal.local_control()?;

        let shim_command = hooks.shim_command;
        let core = Arc::new(Self {
            work_root,
            tuning,
            clock,
            journal,
            containment,
            cache,
            workspace_caches,
            logs,
            wake,
            heartbeat_wake: Arc::new(Notify::new()),
            machine_id: enrollment.machine_id,
            fleet_id: enrollment.fleet_id,
            boot_id,
            inventory: tokio::sync::watch::Sender::new(inventory),
            startup_suspect_capabilities,
            system_env: crate::env::system_env(),
            shim_command,
            shutting_down: AtomicBool::new(false),
            state: Mutex::new(State {
                policy: enrollment.policy,
                control,
                controller_drain: false,
                attempts: BTreeMap::new(),
                history: History::new(),
                telemetry: None,
                managed: ManagedUsage::default(),
                budget: None,
                admitting: false,
                flags: Vec::new(),
                disk_full: false,
                last_applied_command: None,
                last_cache_gc: Instant::now(),
                next_disk_pressure_gc: None,
                last_journal_gc: Instant::now(),
            }),
            conn: Mutex::new(ConnState::default()),
            outbound_lock: Mutex::new(()),
            sampler: Mutex::new(sampler),
            pending_events: Mutex::new(BTreeSet::new()),
            threads: Mutex::new(Vec::new()),
            finished_cpu_ms: AtomicU64::new(0),
            cache_gc_running: Arc::new(AtomicBool::new(false)),
            work_root_case_sensitive: OnceLock::new(),
            stopping: Mutex::new(false),
            stopping_changed: Condvar::new(),
            _lock: lock,
        });
        core.recover_attempts(recovered);
        core.spawn_orphan_workspace_sweep(Duration::ZERO);
        Ok(core)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn conn(&self) -> MutexGuard<'_, ConnState> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn policy(&self) -> MachinePolicy {
        self.state().policy.clone()
    }

    pub(crate) fn handle(&self, attempt: &AttemptId) -> Option<Arc<AttemptHandle>> {
        self.state().attempts.get(attempt).cloned()
    }

    fn handles(&self) -> Vec<Arc<AttemptHandle>> {
        self.state().attempts.values().cloned().collect()
    }

    /// The operating system this daemon runs on, for platform checks.
    pub(crate) fn os(&self) -> Os {
        self.inventory.borrow().os.platform.os
    }

    /// Whether `work_root` resides on a case-sensitive filesystem, probed once.
    pub(crate) fn work_root_case_sensitive(&self) -> bool {
        *self
            .work_root_case_sensitive
            .get_or_init(|| bella_materialize::is_case_sensitive(&self.work_root).unwrap_or(true))
    }

    /// Run journal operations as one transaction. When the volume is full
    /// the journal's reserve is released, admission closes and the
    /// transaction is tried once more, so stop, cleanup and release records
    /// can still be written.
    pub(crate) fn tx<T>(
        &self,
        work: impl Fn(&JournalTx<'_>) -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        match self.journal.with_transaction(&work) {
            Err(error) if error.is_disk_full() => {
                tracing::error!(%error, "the journal's volume is full; releasing the reserve");
                let _ = self.journal.release_reserve();
                self.state().disk_full = true;
                self.heartbeat_wake.notify_one();
                self.journal.with_transaction(&work)
            }
            other => other,
        }
    }

    /// Note that `attempt` has events for the controller and wake the
    /// connection.
    pub(crate) fn events_pending(&self, attempt: &AttemptId) {
        self.pending_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(attempt.clone());
        self.wake.notify_one();
    }

    /// Journal one event of an attempt and queue it for the controller.
    pub(crate) fn emit(
        &self,
        attempt: &AttemptRef,
        event: AttemptEvent,
    ) -> Result<(), JournalError> {
        self.tx(|tx| tx.append_event(attempt, event.clone()))?;
        self.events_pending(&attempt.attempt_id);
        Ok(())
    }

    /// Whether the worker clock tracks real wall time (false under synthetic
    /// `ManualClock` tests, where the shim should not enforce wall-clock deadlines).
    pub(crate) fn uses_wall_clock(&self) -> bool {
        let wall_ms = UnixMillis::now().0;
        self.clock.now().0.abs_diff(wall_ms) < 60_000
    }

    /// Persist the current `local_stop_deadline` for a shimmed attempt so its
    /// detached shim enforces A17 authority expiry even if the daemon stays down.
    pub(crate) fn sync_shim_deadline(
        &self,
        attempt_id: &AttemptId,
        authority: &ExecutionAuthority,
    ) {
        if self.shim_command.is_none() || !self.uses_wall_clock() {
            return;
        }
        let policy = self.policy();
        let deadline =
            bella_journal::local_stop_deadline(authority, Some(policy.max_disconnected_secs));
        crate::shim::write_deadline(&self.logs.attempt_dir(attempt_id), deadline.0);
    }

    /// Keep a thread to join at shutdown.
    pub(crate) fn adopt_thread(&self, thread: JoinHandle<()>) {
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        threads.retain(|thread| !thread.is_finished());
        threads.push(thread);
    }

    // ------------------------------------------------------------ recovery

    fn recover_attempts(self: &Arc<Self>, recovered: Vec<RecoveredAttempt>) {
        let known: BTreeSet<String> = self
            .journal
            .attempts()
            .unwrap_or_default()
            .into_iter()
            .map(|record| record.attempt.attempt_id.as_str().to_string())
            .collect();
        self.logs.remove_orphans(&|name| known.contains(name));

        for found in recovered {
            let record = found.record;
            match found.action {
                RecoveryAction::DropOffer => {}
                RecoveryAction::KeepOffer => {
                    let handle = AttemptHandle::new(record.offer, LocalAttemptState::OfferHeld);
                    self.cache
                        .pin(handle.id(), [handle.offer.manifest_digest.clone()]);
                    self.state().attempts.insert(handle.id().clone(), handle);
                }
                RecoveryAction::CleanUpAfterReboot => runner::recover(
                    self,
                    record,
                    "the machine restarted while the attempt was running",
                    Some(
                        "machine rebooted: the boot id changed, so no process of the attempt can have survived",
                    ),
                ),
                RecoveryAction::ResumeUnspawned => {
                    let can_resume = self.shim_command.is_some()
                        && record.outcome.is_none()
                        && record.cancel.is_none()
                        && matches!(
                            record.state,
                            LocalAttemptState::StartAuthorized | LocalAttemptState::Preparing
                        );
                    if can_resume {
                        runner::resume_unspawned(self, record);
                    } else {
                        runner::recover(
                            self,
                            record,
                            "the worker restarted before the attempt started any process",
                            Some(
                                "no containment scope was created for the attempt, so it never had a process",
                            ),
                        );
                    }
                }
                RecoveryAction::Readopt => {
                    let spool_dir = self.logs.attempt_dir(&record.attempt.attempt_id);
                    let resumable_state = (record.outcome.is_none()
                        && record.cancel.is_none()
                        && matches!(
                            record.state,
                            LocalAttemptState::Preparing
                                | LocalAttemptState::Running
                                | LocalAttemptState::EnvironmentHeld
                                | LocalAttemptState::Collecting
                        ))
                    .then(|| crate::shim::load_attempt_state(&spool_dir))
                    .flatten();
                    if let Some(resume_state) = resumable_state {
                        runner::resume(self, record, resume_state);
                    } else {
                        runner::recover(
                            self,
                            record,
                            "the worker restarted while the attempt was running; its output could not be re-attached, so it was stopped",
                            None,
                        );
                    }
                }
            }
        }
        // Released attempts whose events or logs are still owed.
        for record in self.journal.attempts().unwrap_or_default() {
            if record.state == LocalAttemptState::Released
                && record.last_event_seq > record.acked_event_seq
            {
                self.events_pending(&record.attempt.attempt_id);
                self.logs.open(&record.attempt, &self.journal).close();
            }
        }
    }

    /// Track an attempt that holds resources.
    pub(crate) fn insert_handle(&self, handle: Arc<AttemptHandle>) {
        self.state().attempts.insert(handle.id().clone(), handle);
    }

    /// Recompute `state.budget`, `state.admitting`, and `state.flags` from the
    /// live attempts, telemetry, policy, and controls. Returns whether
    /// `admitting` or `flags` changed.
    fn refresh_budget_locked(&self, state: &mut State, now: UnixMillis) -> bool {
        let grants: Vec<Grant> = state.attempts.values().map(|h| h.grant()).collect();
        let mut control = state.control;
        control.draining |= state.controller_drain;
        let hardware = self.inventory.borrow();
        let input = Input {
            policy: &state.policy,
            hardware: &hardware.hardware,
            telemetry: state.telemetry.as_ref(),
            now,
            grants: &grants,
            control,
            config: &self.tuning.protect,
        };
        let budget = bella_protect::budget(&input);
        let stopped = state.history.admission_stopped().is_some();
        let mut flags = budget.flags.clone();
        if stopped {
            flags.push(AvailabilityFlag::PressureLimited);
        }
        if state.disk_full {
            flags.push(AvailabilityFlag::DiskLow);
        }
        if state
            .attempts
            .values()
            .any(|h| h.state() == LocalAttemptState::Quarantined)
        {
            flags.push(AvailabilityFlag::Quarantined);
        }
        flags.sort();
        flags.dedup();
        let admitting = budget.admitting && !stopped && !state.disk_full;
        let changed = admitting != state.admitting || flags != state.flags;
        state.admitting = admitting;
        state.flags = flags;
        state.budget = Some(budget);
        changed
    }

    /// The attempt was released: forget its handle and what it pinned.
    pub(crate) fn released(&self, handle: &AttemptHandle) {
        let usage = handle.usage();
        self.finished_cpu_ms
            .fetch_add(usage.cpu_time_ms, Ordering::SeqCst);
        let remaining: Vec<Arc<AttemptHandle>> = {
            let mut state = self.state();
            state.attempts.remove(handle.id());
            state.attempts.values().cloned().collect()
        };
        let mut managed = ManagedUsage {
            cpu_time_ms_total: self.finished_cpu_ms.load(Ordering::SeqCst),
            memory_bytes: 0,
        };
        for other in &remaining {
            managed.memory_bytes = managed
                .memory_bytes
                .saturating_add(other.usage().memory_current_bytes);
        }
        let sample = self.sample(managed);
        {
            let mut state = self.state();
            state.telemetry = Some(sample);
            state.managed = managed;
            self.refresh_budget_locked(&mut state, self.clock.now());
        }
        self.cache.unpin(handle.id());
        if let Some(logs) = self.logs.get(handle.id()) {
            logs.close();
        }
        handle.set_state(LocalAttemptState::Released);
        handle.mark_done();
        self.events_pending(handle.id());
        self.heartbeat_wake.notify_one();
    }

    /// Drop an offer that never started: it holds nothing any more.
    fn drop_offer(&self, attempt: &AttemptId) {
        let removed = {
            let mut state = self.state();
            let removed = state.attempts.remove(attempt);
            self.refresh_budget_locked(&mut state, self.clock.now());
            removed
        };
        if let Some(handle) = removed {
            handle.mark_done();
        }
        self.cache.unpin(attempt);
        self.heartbeat_wake.notify_one();
    }

    // ----------------------------------------------------- protection loop

    /// Run the protection loop on its own thread until [`Core::shutdown`].
    ///
    /// When the machine is completely idle (no held attempts, admitting work,
    /// disk healthy) and `protection_interval` is the production 1 s cadence,
    /// stretch the sleep to 3 s (still well under the 5 s heartbeat interval)
    /// and wake immediately whenever a command or offer arrives, cutting idle
    /// wakeups and telemetry probes by ~67%.
    pub(crate) fn spawn_protection_loop(self: &Arc<Self>) -> Result<(), WorkerError> {
        let core = self.clone();
        let thread = std::thread::Builder::new()
            .name("bella-protect".to_string())
            .spawn(move || {
                loop {
                    core.tick();
                    let sleep_for = {
                        let state = core.state();
                        if state.attempts.is_empty()
                            && state.admitting
                            && !state.disk_full
                            && core.tuning.protection_interval >= Duration::from_secs(1)
                        {
                            Duration::from_secs(3).max(core.tuning.protection_interval)
                        } else {
                            core.tuning.protection_interval
                        }
                    };
                    let stopping = core.stopping.lock().unwrap_or_else(PoisonError::into_inner);
                    if *stopping {
                        return;
                    }
                    let (stopping, _) = core
                        .stopping_changed
                        .wait_timeout(stopping, sleep_for)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *stopping {
                        return;
                    }
                }
            })
            .map_err(|error| WorkerError::Internal(format!("could not start a thread: {error}")))?;
        self.adopt_thread(thread);
        Ok(())
    }

    fn sample(&self, managed: ManagedUsage) -> Telemetry {
        let mut sample = self
            .sampler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sample(managed);
        sample.sampled_at = self.clock.now();
        sample
    }

    /// Stop every attempt whose execution authority ended and drop every
    /// offer that expired, as of `now`. Runs first on every protection pass
    /// and before every command, so that after a sleep or a clock jump no
    /// command (a renewal included) is applied before stale work is
    /// stopped.
    fn enforce_authority(&self, now: UnixMillis) {
        match self.journal.expire(now) {
            Ok(report) => {
                for offer in report.released_offers {
                    self.drop_offer(&offer.attempt_id);
                }
                for expired in report.stop {
                    if let Some(handle) = self.handle(&expired.attempt.attempt_id) {
                        let reason = match expired.reason {
                            ExpiryReason::HardDeadline => StopReason::HardDeadline,
                            ExpiryReason::AuthorityLapsed => StopReason::AuthorityLapsed,
                        };
                        if handle.request_stop(reason, None) {
                            tracing::warn!(attempt = %handle.id(), reason = ?expired.reason, "stopping an attempt whose authority ended");
                        }
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "could not check execution authorities"),
        }
    }

    /// One pass of the local protection loop. It needs no controller.
    pub(crate) fn tick(self: &Arc<Self>) {
        let now = self.clock.now();
        self.enforce_authority(now);
        let mut control = self.journal.local_control().ok();
        let mut boost_cleared = false;
        if let Some(ref mut local) = control
            && local.boost_until.is_some_and(|until| until <= now)
        {
            local.boost_until = None;
            if let Err(error) = self.journal.set_local_control(*local) {
                tracing::warn!(%error, "could not clear expired boost_until");
            } else {
                boost_cleared = true;
                tracing::info!("cleared expired local boost window");
            }
        }

        let handles = self.handles();
        let mut managed = ManagedUsage {
            cpu_time_ms_total: self.finished_cpu_ms.load(Ordering::SeqCst),
            memory_bytes: 0,
        };
        for handle in &handles {
            let (cpu_ms, mem_bytes) = handle.refresh_and_read_cpu_mem(now);
            managed.cpu_time_ms_total = managed.cpu_time_ms_total.saturating_add(cpu_ms);
            managed.memory_bytes = managed.memory_bytes.saturating_add(mem_bytes);
        }
        let telemetry = self.sample(managed);

        let mut told = Vec::new();
        let changed = {
            let mut guard = self.state();
            let state = &mut *guard;
            if let Some(control) = control {
                state.control = control;
            }
            state.telemetry = Some(telemetry);
            state.managed = managed;
            let grants: Vec<Grant> = state.attempts.values().map(|h| h.grant()).collect();
            let mut effective = state.control;
            effective.draining |= state.controller_drain;
            let input = Input {
                policy: &state.policy,
                hardware: &self.inventory.borrow().hardware,
                telemetry: state.telemetry.as_ref(),
                now,
                grants: &grants,
                control: effective,
                config: &self.tuning.protect,
            };
            state.history.observe(&input);
            let proposed = bella_protect::actions(&input, &state.history);
            let mut applied = Vec::with_capacity(proposed.len());
            for action in proposed {
                match &action {
                    Action::StopAdmission { reason } => {
                        tracing::warn!(%reason, "admission stopped by the protection loop");
                        applied.push(action);
                    }
                    Action::ResumeAdmission => {
                        tracing::info!("admission resumed by the protection loop");
                        applied.push(action);
                    }
                    Action::SetCpuLimit {
                        attempt_id,
                        cpu_milli,
                    } => {
                        let done = state.attempts.get(attempt_id).is_some_and(|handle| {
                            set_cpu_limit(handle, &state.policy, input.hardware, *cpu_milli)
                        });
                        if done {
                            applied.push(action);
                        }
                    }
                    Action::Pause { attempt_id, reason } => {
                        let Some(handle) = state.attempts.get(attempt_id) else {
                            continue;
                        };
                        if let Some(held) = hold(handle, true) {
                            if held {
                                told.push((handle.clone(), format!(
                                    "paused: {reason}. It goes on by itself when the machine has recovered or nothing else runs there."
                                )));
                            }
                            applied.push(action);
                        }
                    }
                    Action::Resume { attempt_id } => {
                        let Some(handle) = state.attempts.get(attempt_id) else {
                            continue;
                        };
                        if hold(handle, false) == Some(true) {
                            told.push((handle.clone(), "going on after a pause".to_string()));
                            applied.push(action);
                        }
                    }
                }
            }
            state.history.record(&applied, now);
            self.refresh_budget_locked(state, now)
        };
        let changed = changed || !told.is_empty() || boost_cleared;
        for (handle, text) in told {
            tracing::warn!(attempt = %handle.id(), "{text}");
            if let Some(logs) = self.logs.get(handle.id()) {
                logs.system(crate::SYSTEM_STEP, &format!("[builderella] {text}"));
            }
        }
        if changed {
            self.heartbeat_wake.notify_one();
        }
        self.housekeeping(now);
        self.recover_stalled_delivery(now);
    }

    /// Rewind any unacknowledged log streams or attempt events that have made
    /// no acknowledgement progress for `delivery_stall_timeout`, so a dropped
    /// chunk, gap, or transient controller refusal self-heals on the live
    /// connection without manual intervention.
    fn recover_stalled_delivery(&self, now: UnixMillis) {
        // Fast-path skip when idle: no open log spools, no in-flight events,
        // and no pending events.
        if !self.logs.has_any()
            && self
                .pending_events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
            && self.conn().event_in_flight_since.is_empty()
        {
            return;
        }
        let _outbound = self
            .outbound_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.conn().reconciled {
            return;
        }
        let timeout = self.tuning.delivery_stall_timeout;
        let _ = self.logs.requeue_stalled(now, timeout);

        let stalled_events: Vec<AttemptId> = {
            let conn = self.conn();
            conn.event_in_flight_since
                .iter()
                .filter(|(_, since)| now.since(**since) >= timeout)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut wake = false;
        for id in stalled_events {
            let Ok(record) = self.journal.attempt(&id) else {
                continue;
            };
            let mut conn = self.conn();
            match record {
                Some(record) if record.acked_event_seq < record.last_event_seq => {
                    let sent = conn.event_sent.get(&id).copied().unwrap_or(0);
                    if sent > record.acked_event_seq {
                        tracing::warn!(
                            attempt = %id,
                            acked = record.acked_event_seq,
                            sent,
                            last = record.last_event_seq,
                            "resending unacknowledged attempt events after acknowledgement timeout"
                        );
                        conn.event_sent.insert(id.clone(), record.acked_event_seq);
                        conn.event_in_flight_since.remove(&id);
                        conn.event_last_rewind
                            .insert(id.clone(), (record.acked_event_seq, now));
                        self.pending_events
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(id);
                        wake = true;
                    } else {
                        conn.event_in_flight_since.remove(&id);
                    }
                }
                _ => {
                    conn.event_in_flight_since.remove(&id);
                    conn.event_last_rewind.remove(&id);
                }
            }
        }
        // If a released attempt is waiting in `pending_events` and its log
        // spool has finished draining, nudge the writer.
        let pending_ready = {
            let pending = self
                .pending_events
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.iter().any(|id| {
                !self
                    .logs
                    .get(id)
                    .is_some_and(|logs| logs.awaiting_delivery())
            })
        };
        if wake || pending_ready {
            self.wake.notify_one();
        }
    }

    /// Retry cleanup of quarantined attempts, restore the journal reserve
    /// and collect what is no longer needed.
    fn housekeeping(self: &Arc<Self>, now: UnixMillis) {
        for handle in self.handles() {
            if handle.state() == LocalAttemptState::Quarantined
                && handle.cleanup_retry_due(self.tuning.quarantine_retry_interval)
                && !handle.busy.swap(true, Ordering::SeqCst)
            {
                runner::retry_cleanup(self, handle);
            }
        }

        let (cache_due, disk_pressure_target, pressure_gc_due, journal_due, disk_full, idle) = {
            let mut state = self.state();
            let now_inst = Instant::now();
            let cache_due = state.last_cache_gc.elapsed() >= self.tuning.cache_gc_interval;
            let disk_pressure_target =
                disk_pressure_target_free(&state.policy, state.telemetry.as_ref(), state.disk_full);
            if disk_pressure_target.is_none() {
                state.next_disk_pressure_gc = None;
            }
            let pressure_gc_due = disk_pressure_target.is_some()
                && state
                    .next_disk_pressure_gc
                    .is_none_or(|due| now_inst >= due);
            let journal_due =
                state.last_journal_gc.elapsed() >= self.tuning.quarantine_retry_interval;
            if journal_due {
                state.last_journal_gc = now_inst;
            }
            (
                cache_due,
                disk_pressure_target,
                pressure_gc_due,
                journal_due,
                state.disk_full,
                state.attempts.is_empty(),
            )
        };
        if disk_full
            && idle
            && self.journal.restore_reserve().is_ok()
            && self.journal.reserve_present()
        {
            self.state().disk_full = false;
            self.heartbeat_wake.notify_one();
        }
        if journal_due {
            match self
                .journal
                .garbage_collect(now, self.tuning.released_retention)
            {
                Ok(removed) => {
                    for attempt in removed {
                        self.logs.remove(&attempt);
                    }
                }
                Err(error) => tracing::warn!(%error, "could not collect finished attempts"),
            }
            // Also forget released attempts whose `Released` event the controller
            // has already acknowledged (`acked_event_seq >= last_event_seq`) once
            // `released_retention` has elapsed, even if a trailing log stream was
            // never acknowledged past the controller's sealed offset (for example
            // from an older worker or late system log line). Once `Released` is
            // confirmed, the controller's log is permanently sealed.
            let journal_attempts = self.journal.attempts().unwrap_or_default();
            let mut known_spools: BTreeSet<String> = BTreeSet::new();
            for record in journal_attempts {
                let id = &record.attempt.attempt_id;
                let sealed_and_expired = record.state == LocalAttemptState::Released
                    && record.acked_event_seq >= record.last_event_seq
                    && record
                        .released_at
                        .is_some_and(|at| now.since(at) >= self.tuning.released_retention);
                if sealed_and_expired && self.journal.forget_attempt(id).is_ok() {
                    self.logs.remove(id);
                    continue;
                }
                known_spools.insert(id.as_str().to_string());
            }
            // Sweep any spool directories whose attempts are no longer in the
            // journal or active handles (for example after an interrupted
            // release or upgrade).
            for id in self.state().attempts.keys() {
                known_spools.insert(id.as_str().to_string());
            }
            self.logs
                .remove_orphans(&|name| known_spools.contains(name));
            let _ = self.journal.prune(now, self.tuning.command_retention);
            // Reclaim idle SQLite cache pages and pooled zstd buffers on every
            // GC tick (not only when 0 attempts are running) so continuously
            // busy workers keep a flat memory footprint.
            self.journal.shrink_memory();
            bella_store::shrink_pools();
        }
        if (cache_due || pressure_gc_due)
            && self
                .cache_gc_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            if cache_due {
                self.state().last_cache_gc = Instant::now();
            }
            let core_for_sweep = self.clone();
            let running = self.cache_gc_running.clone();
            let spawned = std::thread::Builder::new()
                .name("bella-cache-gc".into())
                .spawn(move || {
                    core_for_sweep.run_cache_gc(disk_pressure_target);
                    running.store(false, Ordering::Release);
                });
            if spawned.is_err() {
                self.cache_gc_running.store(false, Ordering::Release);
                self.run_cache_gc(disk_pressure_target);
            }
        }
    }

    fn run_cache_gc(&self, disk_pressure_target: Option<u64>) {
        if let Err(error) = self.cache.gc(self.tuning.cache_retention) {
            tracing::warn!(%error, "object cache collection failed");
        }
        self.workspace_caches.gc(self.tuning.cache_retention);
        self.sweep_orphan_workspaces(Duration::from_secs(120));

        let Some(target_free) = disk_pressure_target else {
            return;
        };
        let work_root = &self.work_root;
        let ws_report = self
            .workspace_caches
            .evict_for_disk_pressure(target_free, || {
                bella_probe::disk_usage(work_root).map(|(_, free)| free)
            });

        let mut obj_removed = 0u64;
        let mut obj_bytes_freed = 0u64;
        if bella_probe::disk_usage(work_root).is_some_and(|(_, free)| free < target_free) {
            match self.cache.gc(Duration::ZERO) {
                Ok(report) => {
                    obj_removed = report.objects_removed;
                    obj_bytes_freed = report.bytes_freed;
                }
                Err(error) => {
                    tracing::warn!(%error, "disk-pressure object cache collection failed");
                }
            }
        }

        let reclaimed = ws_report.any_removed() || obj_removed > 0 || obj_bytes_freed > 0;
        let backoff = if reclaimed {
            tracing::info!(
                slots_removed = ws_report.slots_removed,
                cocoapods_removed = ws_report.cocoapods_removed,
                objects_removed = obj_removed,
                object_bytes_freed = obj_bytes_freed,
                target_free_bytes = target_free,
                "evicted idle worker caches under disk pressure"
            );
            self.heartbeat_wake.notify_one();
            DISK_PRESSURE_GC_COOLDOWN.min(self.tuning.cache_gc_interval)
        } else {
            self.tuning.cache_gc_interval
        };
        self.state().next_disk_pressure_gc = Some(Instant::now() + backoff);
    }

    fn spawn_orphan_workspace_sweep(self: &Arc<Self>, min_age: Duration) {
        let core = self.clone();
        let spawned = std::thread::Builder::new()
            .name("bella-orphan-ws".into())
            .spawn(move || core.sweep_orphan_workspaces(min_age));
        if let Ok(thread) = spawned {
            self.adopt_thread(thread);
        } else {
            self.sweep_orphan_workspaces(min_age);
        }
    }

    /// Remove stale attempt workspace directories under `work_root` that are
    /// no longer tracked by any non-released journal attempt or active handle
    /// (for example after an interrupted cleanup or crash on Windows).
    pub(crate) fn sweep_orphan_workspaces(&self, min_age: Duration) {
        let Ok(entries) = std::fs::read_dir(&self.work_root) else {
            return;
        };
        let mut live_names: BTreeSet<String> = BTreeSet::new();
        let mut live_paths: BTreeSet<PathBuf> = BTreeSet::new();
        for record in self.journal.attempts().unwrap_or_default() {
            if record.state == LocalAttemptState::Released {
                continue;
            }
            let text = record.attempt.attempt_id.as_str();
            live_names.insert(text.to_string());
            live_names.insert(text[text.len().saturating_sub(12)..].to_string());
            if let Some(workspace) = record.workspace {
                let path = PathBuf::from(workspace);
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    live_names.insert(name.to_string());
                }
                live_paths.insert(path);
            }
        }
        for id in self.state().attempts.keys() {
            let text = id.as_str();
            live_names.insert(text.to_string());
            live_names.insert(text[text.len().saturating_sub(12)..].to_string());
        }

        let mut removed = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_attempt_workspace_dir_name(&name) {
                continue;
            }
            if live_names.contains(&name) || live_paths.contains(&path) {
                continue;
            }
            if !min_age.is_zero() {
                let young = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age < min_age);
                if young {
                    continue;
                }
            }
            match bella_materialize::remove_tree(&path) {
                Ok(()) => removed += 1,
                Err(error) => {
                    tracing::debug!(workspace = %path.display(), %error, "could not remove orphan attempt workspace");
                }
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                work_root = %self.work_root.display(),
                "removed orphan attempt workspace(s)"
            );
        }
    }

    // ------------------------------------------------------------ shutdown

    /// Detach resumable attempts (so running jobs survive upgrades/restarts),
    /// stop any non-resumable attempts, wait for runner threads to wind down,
    /// and stop the protection loop.
    pub(crate) fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        for handle in self.handles() {
            let state = handle.state();
            if state == LocalAttemptState::OfferHeld {
                continue;
            }
            let detach = handle.resumable.load(Ordering::SeqCst)
                && matches!(
                    state,
                    LocalAttemptState::StartAuthorized
                        | LocalAttemptState::Preparing
                        | LocalAttemptState::Running
                        | LocalAttemptState::EnvironmentHeld
                        | LocalAttemptState::Collecting
                );
            if detach {
                handle.request_stop(StopReason::Detach, None);
            } else {
                handle.request_stop(StopReason::Shutdown, None);
            }
        }
        // Runners first: the protection loop keeps watching while they
        // clean up.
        loop {
            let busy = self
                .handles()
                .iter()
                .any(|handle| handle.busy.load(Ordering::SeqCst));
            if !busy {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        *self.stopping.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.stopping_changed.notify_all();
        let threads: Vec<JoinHandle<()>> =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        for thread in threads {
            let _ = thread.join();
        }
    }

    // ---------------------------------------------------------- connection

    /// A new connection is about to say `Hello`. Returns the connection
    /// generation alongside the `Hello` frame.
    pub(crate) fn hello(&self) -> Result<(u64, WorkerMsg), JournalError> {
        let generation = self.journal.next_connection_generation()?;
        let attempts = self.journal.reports()?;
        let known_epoch = self.journal.known_epoch()?;
        let local_control = self.journal.local_control()?;
        {
            let _outbound = self
                .outbound_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut conn = self.conn();
            *conn = ConnState {
                connected: false,
                generation,
                ..ConnState::default()
            };
        }
        Ok((
            generation,
            WorkerMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                machine_id: self.machine_id.clone(),
                boot_id: self.boot_id.clone(),
                connection_generation: generation,
                known_epoch,
                inventory: Box::new(self.inventory.borrow().clone()),
                policy_revision: self.state().policy.revision,
                local_control,
                attempts,
            },
        ))
    }

    /// Apply `Welcome`. An error means the connection must be dropped.
    pub(crate) fn welcome(
        &self,
        generation: u64,
        protocol_version: u32,
        controller_epoch: u64,
        fleet_id: &FleetId,
        policy: &MachinePolicy,
    ) -> Result<(), String> {
        if protocol_version != PROTOCOL_VERSION {
            return Err(format!(
                "the controller speaks protocol {protocol_version}, this worker speaks {PROTOCOL_VERSION}"
            ));
        }
        if *fleet_id != self.fleet_id {
            return Err(format!(
                "the controller belongs to fleet {fleet_id}, this worker to {}",
                self.fleet_id
            ));
        }
        self.journal
            .observe_epoch(controller_epoch)
            .map_err(|error| error.to_string())?;
        self.adopt_policy(policy);
        let unacked: Vec<AttemptId> = self
            .journal
            .attempts()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|record| record.last_event_seq > record.acked_event_seq)
            .map(|record| record.attempt.attempt_id)
            .collect();
        // Serialize against any in-flight `collect_outbound` from a prior
        // connection so nothing can advance `sent` cursors after `reset_sent`.
        let _outbound = self
            .outbound_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut conn = self.conn();
        if conn.generation != generation {
            return Err("connection superseded during greeting".to_string());
        }
        // Everything unacknowledged goes out again, in order.
        self.logs.reset_sent();
        self.pending_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(unacked);
        conn.connected = true;
        Ok(())
    }

    pub(crate) fn disconnected(&self, generation: u64) {
        let _outbound = self
            .outbound_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut conn = self.conn();
        if conn.generation == generation {
            conn.connected = false;
            conn.reconciled = false;
        }
    }

    /// Take a policy whose revision is newer than the one in force.
    fn adopt_policy(&self, policy: &MachinePolicy) -> bool {
        let current = self.state().policy.revision;
        if policy.revision <= current {
            return false;
        }
        match self.journal.set_policy(policy) {
            Ok(_) => {
                {
                    let mut state = self.state();
                    state.policy = policy.clone();
                    self.refresh_budget_locked(&mut state, self.clock.now());
                }
                self.heartbeat_wake.notify_one();
                true
            }
            Err(error) => {
                tracing::warn!(%error, "could not adopt the controller's policy");
                false
            }
        }
    }

    /// The next heartbeat of the current connection.
    pub(crate) fn heartbeat(&self) -> Result<WorkerMsg, JournalError> {
        let mut attempts = self.journal.reports()?;
        let (generation, seq) = {
            let mut conn = self.conn();
            conn.heartbeat_seq += 1;
            (conn.generation, conn.heartbeat_seq)
        };
        let now = self.clock.now();
        let mut state = self.state();
        self.refresh_budget_locked(&mut state, now);
        for report in &mut attempts {
            if report.usage.is_none()
                && let Some(handle) = state.attempts.get(&report.attempt.attempt_id)
            {
                let (usage, sampled_at) = handle.sampled_usage();
                // Journaled exit data wins. A mount is observable even if the
                // scope has yet to yield its first CPU or memory sample.
                if matches!(
                    report.state,
                    LocalAttemptState::Running | LocalAttemptState::EnvironmentHeld
                ) || sampled_at.is_some()
                    || !usage.warm_caches.is_empty()
                    || !usage.cold_caches.is_empty()
                {
                    report.usage = Some(usage);
                    report.usage_sampled_at = sampled_at;
                }
            }
        }
        let (effective_budget, allow_idle_entry) = match &state.budget {
            Some(budget) => (budget.ceiling.clone(), budget.allow_idle_entry),
            None => (
                state
                    .policy
                    .managed_ceiling(&self.inventory.borrow().hardware),
                false,
            ),
        };
        let mut local_control = state.control;
        local_control.draining |= state.controller_drain;
        let heartbeat = Heartbeat {
            machine_id: self.machine_id.clone(),
            boot_id: self.boot_id.clone(),
            connection_generation: generation,
            seq,
            sent_at: now,
            inventory_revision: self.inventory.borrow().revision,
            policy_revision: state.policy.revision,
            last_applied_command: state.last_applied_command.clone(),
            telemetry: state.telemetry.clone().unwrap_or_default(),
            local_control,
            effective_budget,
            allow_idle_entry,
            admitting: state.admitting,
            flags: state.flags.clone(),
            attempts,
        };
        Ok(WorkerMsg::Heartbeat {
            heartbeat: Box::new(heartbeat),
        })
    }

    /// Events and log chunks to send next for `generation`, plus an optional
    /// delay until the earliest coalesced log stream is ready to flush.
    /// Nothing flows before the controller's reconciliation was applied or
    /// after the connection has been superseded.
    pub(crate) fn collect_outbound(&self, generation: u64) -> (Vec<WorkerMsg>, Option<Duration>) {
        let _outbound = self
            .outbound_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let conn = self.conn();
            if !conn.reconciled || conn.generation != generation {
                return (Vec::new(), None);
            }
        }
        let now = self.clock.now();
        let now_mono = Instant::now();
        let mut out = Vec::new();
        let pending: Vec<AttemptId> = std::mem::take(
            &mut *self
                .pending_events
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
        .into_iter()
        .collect();
        let mut force_flush: std::collections::HashSet<AttemptId> =
            std::collections::HashSet::with_capacity(pending.len());
        for attempt in pending {
            force_flush.insert(attempt.clone());
            let Ok(events) = self.journal.unacked_events(&attempt) else {
                continue;
            };
            let mut conn = self.conn();
            let mut sent_any = false;
            {
                let sent = conn.event_sent.entry(attempt.clone()).or_insert(0);
                for event in events {
                    if event.seq > *sent {
                        // The ledger seals output when it processes Released. The
                        // preceding events and control traffic can flow while log
                        // acknowledgements make room for the rest of the spool.
                        if matches!(event.event, AttemptEvent::Released { .. })
                            && self
                                .logs
                                .get(&attempt)
                                .is_some_and(|logs| logs.awaiting_delivery())
                        {
                            self.pending_events
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .insert(attempt.clone());
                            break;
                        }
                        *sent = event.seq;
                        sent_any = true;
                        out.push(WorkerMsg::AttemptEvent { event });
                    }
                }
            }
            if sent_any {
                conn.event_in_flight_since
                    .entry(attempt.clone())
                    .or_insert(now);
            }
        }
        let (chunks, next_flush_in) = self.logs.next_chunks_with_coalescing(
            &self.journal,
            self.tuning.max_unacked_log_bytes,
            32,
            now,
            now_mono,
            &force_flush,
        );
        out.extend(chunks.into_iter().map(|chunk| WorkerMsg::Log { chunk }));
        (out, next_flush_in)
    }

    /// Apply a coalesced batch of `LogsAcked` frames on `generation` in a
    /// single journal transaction.
    pub(crate) fn on_logs_acked_batch(
        &self,
        generation: u64,
        batch: &[(AttemptId, String, bella_core::protocol::LogStream, u64)],
    ) {
        let now = self.clock.now();
        let _outbound = self
            .outbound_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.conn().generation != generation {
            return;
        }
        self.logs.ack_batch(
            &self.journal,
            batch,
            now,
            self.tuning.delivery_stall_timeout,
        );
    }

    /// Handle one message from the controller on `generation` and return the
    /// replies. `Err` asks for the connection to be closed.
    pub(crate) fn on_message(
        self: &Arc<Self>,
        generation: u64,
        message: ControllerMsg,
    ) -> Result<Vec<WorkerMsg>, String> {
        if self.conn().generation != generation {
            return Ok(Vec::new());
        }
        match message {
            ControllerMsg::Welcome { .. } => Ok(Vec::new()),
            ControllerMsg::Ping { nonce } => Ok(vec![WorkerMsg::Pong { nonce }]),
            // Handled by the connection, which does not wait for it.
            ControllerMsg::ThreadMessage { .. } => Ok(Vec::new()),
            ControllerMsg::Close { reason } => Err(format!("closed by the controller: {reason}")),
            ControllerMsg::EventsAcked {
                attempt_id,
                through_seq,
            } => {
                let acked = self.journal.with_transaction(|tx| {
                    let prev = tx
                        .attempt(&attempt_id)?
                        .map(|record| record.acked_event_seq);
                    tx.ack_events(&attempt_id, through_seq)?;
                    Ok(prev)
                });
                match acked {
                    Ok(Some(prev_acked)) => {
                        let now = self.clock.now();
                        let _outbound = self
                            .outbound_lock
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        let mut conn = self.conn();
                        if conn.generation != generation {
                            return Ok(Vec::new());
                        }
                        let sent = conn.event_sent.get(&attempt_id).copied().unwrap_or(0);
                        if through_seq > prev_acked {
                            conn.event_last_rewind.remove(&attempt_id);
                            if sent > through_seq {
                                conn.event_in_flight_since.insert(attempt_id, now);
                            } else {
                                conn.event_in_flight_since.remove(&attempt_id);
                            }
                        } else if sent > through_seq.saturating_add(1) {
                            // The controller answered a SequenceGap with the
                            // highest contiguous sequence it holds. A real
                            // SequenceGap requires an event at `seq >= through_seq + 2`
                            // to have been sent; when `sent == through_seq + 1`, a
                            // duplicate `EventsAcked(through_seq)` simply raced with
                            // `through_seq + 1` still in flight (and if that single
                            // event was dropped, `recover_stalled_delivery` resends it).
                            // Rewind `event_sent` (coalesced per stall_timeout) so
                            // missing events resend on this connection.
                            let recently_rewound = conn
                                .event_last_rewind
                                .get(&attempt_id)
                                .is_some_and(|&(at_acked, at_time)| {
                                    at_acked == through_seq
                                        && now.since(at_time) < self.tuning.delivery_stall_timeout
                                });
                            if !recently_rewound {
                                tracing::warn!(
                                    attempt = %attempt_id,
                                    through_seq,
                                    sent,
                                    "rewinding attempt events after sequence gap acknowledgement"
                                );
                                conn.event_sent.insert(attempt_id.clone(), through_seq);
                                conn.event_in_flight_since.remove(&attempt_id);
                                conn.event_last_rewind
                                    .insert(attempt_id.clone(), (through_seq, now));
                                self.pending_events
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .insert(attempt_id);
                                self.wake.notify_one();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(attempt = %attempt_id, %error, "ignoring an event acknowledgement");
                    }
                }
                Ok(Vec::new())
            }
            ControllerMsg::LogsAcked {
                attempt_id,
                step,
                stream,
                through_offset,
            } => {
                let now = self.clock.now();
                let _outbound = self
                    .outbound_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if self.conn().generation != generation {
                    return Ok(Vec::new());
                }
                self.logs.ack(
                    &self.journal,
                    &attempt_id,
                    &step,
                    stream,
                    through_offset,
                    now,
                    self.tuning.delivery_stall_timeout,
                );
                Ok(Vec::new())
            }
            ControllerMsg::Command { envelope } => Ok(self.on_command(envelope)),
        }
    }

    fn on_command(self: &Arc<Self>, envelope: CommandEnvelope) -> Vec<WorkerMsg> {
        let id = envelope.command_id.clone();
        let ack = |result: CommandResult| WorkerMsg::CommandAck {
            command_id: id.clone(),
            result,
        };

        // Time may have jumped since the last protection pass.
        self.enforce_authority(self.clock.now());

        // A command from an older controller epoch is never applied.
        if let Err(error) = self.journal.observe_epoch(envelope.controller_epoch) {
            return match error.command_result() {
                Some(result) => vec![ack(result)],
                None => {
                    tracing::error!(%error, "journal failure while checking a command's epoch");
                    Vec::new()
                }
            };
        }

        // A retransmission is answered from the journal.
        match self.journal.command_result(&id) {
            Ok(Some(stored)) => {
                if let ControllerCommand::Offer { offer } = &envelope.command {
                    return vec![WorkerMsg::OfferReply {
                        command_id: id.clone(),
                        attempt: offer.attempt.clone(),
                        decision: stored_offer_decision(&stored),
                    }];
                }
                let result = match stored {
                    CommandResult::Applied | CommandResult::Duplicate => CommandResult::Duplicate,
                    rejected => rejected,
                };
                return vec![ack(result)];
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(%error, "journal failure while looking up a command");
                return Vec::new();
            }
        }

        let reconciled = self.conn().reconciled;
        if let ControllerCommand::Reconcile { verdicts } = &envelope.command {
            self.reconcile(verdicts);
            let _ = self.journal.record_command(&id, &CommandResult::Applied);
            self.conn().reconciled = true;
            self.applied(&id);
            self.wake.notify_one();
            self.heartbeat_wake.notify_one();
            return vec![ack(CommandResult::Applied)];
        }
        if !reconciled {
            // Verdicts come before anything else on a connection.
            let message = "this connection has not been reconciled yet".to_string();
            if let ControllerCommand::Offer { offer } = &envelope.command {
                return vec![WorkerMsg::OfferReply {
                    command_id: id.clone(),
                    attempt: offer.attempt.clone(),
                    decision: OfferDecision::Rejected {
                        code: QueueReasonCode::ControllerReconciling,
                        message,
                    },
                }];
            }
            return vec![ack(CommandResult::Rejected {
                code: RejectCode::InvalidState,
                message,
            })];
        }

        if let ControllerCommand::Offer { offer } = envelope.command {
            let attempt = offer.attempt.clone();
            let decision = self.on_offer(&id, *offer);
            return vec![WorkerMsg::OfferReply {
                command_id: id.clone(),
                attempt,
                decision,
            }];
        }

        let outcome = match envelope.command {
            ControllerCommand::Start { attempt, authority } => {
                self.on_start(&id, &attempt, authority)
            }
            ControllerCommand::Revoke { attempt, reason } => self.on_revoke(&id, &attempt, &reason),
            ControllerCommand::RenewAuthority { attempt, authority } => {
                self.on_renew(&id, &attempt, authority)
            }
            ControllerCommand::Cancel {
                attempt,
                reason,
                grace_secs,
            } => self.on_cancel(&id, &attempt, &reason, grace_secs),
            ControllerCommand::FinishEnvironment { attempt, reason } => {
                self.on_finish_environment(&id, &attempt, &reason)
            }
            ControllerCommand::UpdatePolicy { policy } => self.on_update_policy(&id, &policy),
            ControllerCommand::SetDrain { draining } => {
                {
                    let mut state = self.state();
                    state.controller_drain = draining;
                    self.refresh_budget_locked(&mut state, self.clock.now());
                }
                self.heartbeat_wake.notify_one();
                self.journal
                    .record_command(&id, &CommandResult::Applied)
                    .map(|_| CommandResult::Applied)
            }
            ControllerCommand::Offer { .. } | ControllerCommand::Reconcile { .. } => {
                Ok(CommandResult::Applied)
            }
        };
        match outcome {
            Ok(result) => {
                if result == CommandResult::Applied {
                    self.applied(&id);
                }
                vec![ack(result)]
            }
            Err(error) => match error.command_result() {
                Some(result) => {
                    let _ = self.journal.record_command(&id, &result);
                    vec![ack(result)]
                }
                None => {
                    // A fault of the journal says nothing about the
                    // command; the controller will send it again.
                    tracing::error!(%error, "journal failure while applying a command");
                    Vec::new()
                }
            },
        }
    }

    fn applied(&self, command: &CommandId) {
        self.state().last_applied_command = Some(command.clone());
    }

    /// A sample no older than one protection interval, for an admission
    /// decision.
    fn fresh_telemetry(&self) {
        let now = self.clock.now();
        let (stale, managed) = {
            let state = self.state();
            let stale = state.telemetry.as_ref().is_none_or(|sample| {
                sample.sampled_at > now
                    || now.since(sample.sampled_at) > self.tuning.protection_interval
            });
            (stale, state.managed)
        };
        if stale {
            let sample = self.sample(managed);
            self.state().telemetry = Some(sample);
        }
    }

    /// The worker's final local decision on an offer. Accepting journals a
    /// hold and executes nothing.
    fn on_offer(&self, command: &CommandId, offer: Offer) -> OfferDecision {
        let decision = self.decide_offer(command, &offer);
        match &decision {
            OfferDecision::Accepted => {
                if self.handle(&offer.attempt.attempt_id).is_none() {
                    self.cache
                        .pin(&offer.attempt.attempt_id, [offer.manifest_digest.clone()]);
                    let handle = AttemptHandle::new(offer, LocalAttemptState::OfferHeld);
                    let mut state = self.state();
                    state.attempts.insert(handle.id().clone(), handle);
                    self.refresh_budget_locked(&mut state, self.clock.now());
                }
                self.applied(command);
                // `conn::read` synchronously flushes a fresh heartbeat before
                // sending `OfferReply`, so we do not double-trigger here.
                // Wake the protection loop immediately from any idle stretch
                // so the newly held attempt is monitored on the 1 s cadence.
                self.stopping_changed.notify_all();
            }
            OfferDecision::Rejected { code, message } => {
                tracing::info!(attempt = %offer.attempt.attempt_id, ?code, %message, "offer rejected");
                let stored = CommandResult::Rejected {
                    code: RejectCode::InvalidState,
                    message: serde_json::to_string(&decision).unwrap_or_default(),
                };
                let _ = self.journal.record_command(command, &stored);
            }
        }
        decision
    }

    fn decide_offer(&self, command: &CommandId, offer: &Offer) -> OfferDecision {
        let reject =
            |code: QueueReasonCode, message: String| OfferDecision::Rejected { code, message };
        if self.shutting_down.load(Ordering::SeqCst) {
            return reject(
                QueueReasonCode::MachineDraining,
                "the worker is restarting".to_string(),
            );
        }
        let now = self.clock.now();
        let revision = self.state().policy.revision;
        if offer.policy_revision != revision {
            return reject(
                QueueReasonCode::OfferRejected,
                format!(
                    "the offer was made against policy revision {}, this machine is at revision {revision}",
                    offer.policy_revision
                ),
            );
        }
        if now >= offer.expires_at {
            return reject(
                QueueReasonCode::OfferRejected,
                "the offer had already expired when it arrived".to_string(),
            );
        }
        // The snapshot's platform fit, when the manifest is at hand.
        if self.cache.has_local(&offer.manifest_digest)
            && let Ok(bytes) =
                bella_core::store::get_bytes(self.cache.as_ref(), &offer.manifest_digest)
            && let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes)
        {
            let case_sensitive = self.work_root_case_sensitive();
            if let Err(problems) =
                bella_materialize::check_platform(&manifest, self.os(), case_sensitive)
            {
                return reject(
                    QueueReasonCode::WrongPlatform,
                    describe_incompatibilities(&problems),
                );
            }
        }

        self.fresh_telemetry();
        let mut state = self.state();
        if let Some(reason) = state.history.admission_stopped() {
            return reject(
                QueueReasonCode::MemoryPressure,
                format!("admission is stopped by the local protection loop: {reason}"),
            );
        }
        if state.disk_full {
            return reject(
                QueueReasonCode::DiskLow,
                "the worker's journal volume is full; no new work until space is back".to_string(),
            );
        }
        // A repeated offer for a hold that stands needs no second decision.
        let held = state.attempts.contains_key(&offer.attempt.attempt_id);
        if !held {
            let grants: Vec<Grant> = state.attempts.values().map(|h| h.grant()).collect();
            let mut control = state.control;
            control.draining |= state.controller_drain;
            let input = Input {
                policy: &state.policy,
                hardware: &self.inventory.borrow().hardware,
                telemetry: state.telemetry.as_ref(),
                now,
                grants: &grants,
                control,
                config: &self.tuning.protect,
            };
            if let Err(rejection) = bella_protect::admit(&input, &offer.reservation) {
                // Refresh our published budget/admitting snapshot immediately
                // from the fresh telemetry we just sampled so the wake-up
                // heartbeat reports the tighter capacity to the controller.
                self.refresh_budget_locked(&mut state, now);
                return reject(rejection.code, rejection.message);
            }
        }
        // Journal the hold while the state is locked, so two offers cannot
        // both be admitted against the same capacity.
        // (`with_transaction` directly: `tx` would lock the state again.)
        let journaled = self.journal.with_transaction(|tx| {
            let outcome = tx.hold_offer(offer)?;
            tx.record_command(command, &CommandResult::Applied)?;
            Ok(outcome)
        });
        drop(state);
        match journaled {
            Ok(HoldOutcome::Held | HoldOutcome::Duplicate) => OfferDecision::Accepted,
            Err(error) => reject(
                QueueReasonCode::OfferRejected,
                format!("the worker's journal refused the offer: {error}"),
            ),
        }
    }

    fn on_start(
        self: &Arc<Self>,
        command: &CommandId,
        attempt: &AttemptRef,
        mut authority: ExecutionAuthority,
    ) -> Result<CommandResult, JournalError> {
        // The recipe's own limit on running disconnected also applies; the
        // journal caps both by the machine policy.
        if let Some(handle) = self.handle(&attempt.attempt_id) {
            authority.disconnected_continuation_secs = authority
                .disconnected_continuation_secs
                .min(handle.offer.spec.disconnected_continuation_secs);
        }
        let decision = self.tx(|tx| {
            let decision = tx.authorize_start(attempt, authority)?;
            let result = match decision {
                StartDecision::Fresh => CommandResult::Applied,
                StartDecision::AlreadyAuthorized => CommandResult::Duplicate,
            };
            tx.record_command(command, &result)?;
            Ok(decision)
        })?;
        match decision {
            StartDecision::AlreadyAuthorized => Ok(CommandResult::Duplicate),
            StartDecision::Fresh => {
                let handle = match self.handle(&attempt.attempt_id) {
                    Some(handle) => handle,
                    None => {
                        // The hold is in the journal but not in memory;
                        // rebuild it from the record.
                        let record = self
                            .journal
                            .attempt(&attempt.attempt_id)?
                            .ok_or_else(|| JournalError::NotFound(attempt.attempt_id.clone()))?;
                        let handle = AttemptHandle::new(record.offer, record.state);
                        self.insert_handle(handle.clone());
                        handle
                    }
                };
                handle.set_state(LocalAttemptState::StartAuthorized);
                handle
                    .resumable
                    .store(self.shim_command.is_some(), Ordering::SeqCst);
                self.sync_shim_deadline(&attempt.attempt_id, &authority);
                handle.busy.store(true, Ordering::SeqCst);
                runner::launch(self, handle);
                self.heartbeat_wake.notify_one();
                Ok(CommandResult::Applied)
            }
        }
    }

    fn on_revoke(
        &self,
        command: &CommandId,
        attempt: &AttemptRef,
        reason: &str,
    ) -> Result<CommandResult, JournalError> {
        let outcome = self.tx(|tx| {
            let outcome = tx.revoke(attempt)?;
            tx.record_command(command, &CommandResult::Applied)?;
            Ok(outcome)
        })?;
        if outcome == RevokeOutcome::Revoked {
            tracing::info!(attempt = %attempt.attempt_id, %reason, "offer revoked");
        }
        self.drop_offer(&attempt.attempt_id);
        Ok(CommandResult::Applied)
    }

    fn on_renew(
        &self,
        command: &CommandId,
        attempt: &AttemptRef,
        authority: ExecutionAuthority,
    ) -> Result<CommandResult, JournalError> {
        self.tx(|tx| {
            tx.renew_authority(attempt, authority)?;
            tx.record_command(command, &CommandResult::Applied)?;
            Ok(())
        })?;
        self.sync_shim_deadline(&attempt.attempt_id, &authority);
        Ok(CommandResult::Applied)
    }

    fn on_cancel(
        &self,
        command: &CommandId,
        attempt: &AttemptRef,
        reason: &str,
        grace_secs: u64,
    ) -> Result<CommandResult, JournalError> {
        let state = self.tx(|tx| {
            let record = tx
                .attempt(&attempt.attempt_id)?
                .ok_or_else(|| JournalError::NotFound(attempt.attempt_id.clone()))?;
            if record.state == LocalAttemptState::OfferHeld {
                // Nothing ran: the hold is simply dropped.
                tx.revoke(attempt)?;
            } else {
                tx.request_cancel(attempt, reason)?;
            }
            tx.record_command(command, &CommandResult::Applied)?;
            Ok(record.state)
        })?;
        if state == LocalAttemptState::OfferHeld {
            self.drop_offer(&attempt.attempt_id);
        } else if let Some(handle) = self.handle(&attempt.attempt_id) {
            let grace = Duration::from_secs(grace_secs);
            if handle.request_stop(StopReason::Cancelled, Some(grace)) {
                tracing::info!(attempt = %attempt.attempt_id, %reason, "cancel requested");
            }
        }
        Ok(CommandResult::Applied)
    }

    fn on_finish_environment(
        &self,
        command: &CommandId,
        attempt: &AttemptRef,
        reason: &str,
    ) -> Result<CommandResult, JournalError> {
        let record = self
            .journal
            .attempt(&attempt.attempt_id)?
            .ok_or_else(|| JournalError::NotFound(attempt.attempt_id.clone()))?;
        if attempt.generation < record.attempt.generation {
            return Err(JournalError::StaleGeneration {
                held: record.attempt.generation,
                offered: attempt.generation,
            });
        }
        let result = match record.state {
            LocalAttemptState::EnvironmentHeld => {
                if let Some(handle) = self.handle(&attempt.attempt_id) {
                    tracing::info!(attempt = %attempt.attempt_id, %reason, "environment finished");
                    handle.finish_environment();
                }
                CommandResult::Applied
            }
            // Already past the hold: there is nothing left to finish.
            LocalAttemptState::Collecting
            | LocalAttemptState::Cleaning
            | LocalAttemptState::Quarantined
            | LocalAttemptState::Released => CommandResult::Applied,
            state => CommandResult::Rejected {
                code: RejectCode::InvalidState,
                message: format!("the attempt is {state:?}, not an environment"),
            },
        };
        self.journal.record_command(command, &result)?;
        Ok(result)
    }

    fn on_update_policy(
        &self,
        command: &CommandId,
        policy: &MachinePolicy,
    ) -> Result<CommandResult, JournalError> {
        self.tx(|tx| {
            tx.set_policy(policy)?;
            tx.record_command(command, &CommandResult::Applied)?;
            Ok(())
        })?;
        {
            let mut state = self.state();
            state.policy = policy.clone();
            self.refresh_budget_locked(&mut state, self.clock.now());
        }
        self.heartbeat_wake.notify_one();
        Ok(CommandResult::Applied)
    }

    /// Apply the controller's verdicts on the attempts this worker
    /// reported in `Hello`.
    fn reconcile(&self, verdicts: &[ReconcileVerdict]) {
        let now = self.clock.now();
        for verdict in verdicts {
            let id = &verdict.attempt.attempt_id;
            let Ok(Some(record)) = self.journal.attempt(id) else {
                continue;
            };
            if record.attempt.generation != verdict.attempt.generation {
                continue;
            }
            match (verdict.action, record.state) {
                (ReconcileAction::Continue, _) => {}
                // An unstarted offer the controller no longer stands behind.
                (
                    ReconcileAction::Forget | ReconcileAction::Abort,
                    LocalAttemptState::OfferHeld,
                ) => match self.journal.revoke(&verdict.attempt) {
                    Ok(_) => self.drop_offer(id),
                    Err(error) => {
                        tracing::warn!(attempt = %id, %error, "could not drop a held offer");
                    }
                },
                (ReconcileAction::Forget, LocalAttemptState::Released) => {
                    if self.journal.forget_attempt(id).is_ok() {
                        self.logs.remove(id);
                    }
                }
                // Released here, not wanted there: its events get this
                // connection to be delivered, then it is forgotten.
                (ReconcileAction::Abort, LocalAttemptState::Released) => {
                    // An older worker may have sent Released before its log
                    // tail. Replaying the proof must work even when the
                    // controller already sealed the stream and cannot advance
                    // its log offset. Keep the local bytes for retention.
                    self.logs.retire(id);
                    let old = record
                        .released_at
                        .is_some_and(|at| now.since(at) >= self.tuning.released_retention);
                    if old && self.journal.forget_attempt(id).is_ok() {
                        self.logs.remove(id);
                    }
                }
                // A started attempt is never just dropped: it is stopped,
                // cleaned up and released with proof.
                (ReconcileAction::Abort | ReconcileAction::Forget, _) => {
                    let reason = "the controller no longer wants this attempt (reconciliation)";
                    let _ = self.journal.request_cancel(&verdict.attempt, reason);
                    if let Some(handle) = self.handle(id) {
                        let grace = Duration::from_secs(self.state().policy.cleanup_grace_secs);
                        handle.request_stop(StopReason::Cancelled, Some(grace));
                    }
                }
            }
        }
    }
}

/// Hold an attempt or let it go on, as the protection loop proposed.
/// `None` when it could not be tried or has to be tried again; otherwise
/// whether it happened. An adapter that cannot hold processes is not asked
/// again before the cooldown.
fn hold(handle: &AttemptHandle, paused: bool) -> Option<bool> {
    let Ok(mut scope) = handle.scope.try_lock() else {
        return None;
    };
    let scope = scope.as_mut()?;
    match handle.hold(scope.as_mut(), paused) {
        Ok(()) => Some(true),
        Err(error) => {
            tracing::warn!(attempt = %handle.id(), %error, paused, "could not pause an attempt or let it go on");
            paused.then_some(false)
        }
    }
}

/// Apply a CPU limit proposed by the protection loop. `true` when the
/// limit is in force or the adapter cannot limit CPU at all, in which case
/// proposing it again would change nothing.
fn set_cpu_limit(
    handle: &AttemptHandle,
    policy: &MachinePolicy,
    hardware: &Hardware,
    cpu_milli: u64,
) -> bool {
    let Ok(mut scope) = handle.scope.try_lock() else {
        return false;
    };
    let Some(scope) = scope.as_mut() else {
        return false;
    };
    let limits = Limits {
        cpu_milli: Some(cpu_milli),
        ..scope_limits(&handle.offer.reservation, policy, hardware)
    };
    match scope.set_limits(&limits) {
        Ok(()) | Err(ContainError::Unsupported(_)) => true,
        Err(error) => {
            tracing::warn!(attempt = %handle.id(), %error, "could not change a CPU limit");
            false
        }
    }
}

pub(crate) fn nonzero(value: u64) -> Option<u64> {
    (value > 0).then_some(value)
}

/// The containment limits for one attempt.
///
/// The memory cap is everything the machine gives to managed work, not the
/// reservation: that is the agent's estimate, and a cap at it kills a build
/// that guessed low. What an attempt uses beyond its reservation is charged
/// to it, and the protection loop pauses it first when memory runs short.
pub(crate) fn scope_limits(
    reservation: &ResourceVector,
    policy: &MachinePolicy,
    hardware: &Hardware,
) -> Limits {
    let ceiling = policy.managed_ceiling(hardware).memory_bytes;
    Limits {
        cpu_milli: nonzero(reservation.cpu_milli),
        memory_bytes: nonzero(ceiling.max(reservation.memory_bytes)),
        max_processes: None,
        low_priority: policy.low_priority,
    }
}

pub(crate) fn describe_incompatibilities(
    problems: &[bella_materialize::Incompatibility],
) -> String {
    match problems {
        [] => "the snapshot cannot be materialized on this machine".to_string(),
        [only] => format!("the snapshot cannot be materialized on this machine: {only}"),
        [first, rest @ ..] => format!(
            "the snapshot cannot be materialized on this machine: {first} (and {} more)",
            rest.len()
        ),
    }
}

/// The decision recorded for an offer command that was seen before.
fn stored_offer_decision(stored: &CommandResult) -> OfferDecision {
    match stored {
        CommandResult::Applied | CommandResult::Duplicate => OfferDecision::Accepted,
        CommandResult::Rejected { message, .. } => {
            serde_json::from_str(message).unwrap_or_else(|_| OfferDecision::Rejected {
                code: QueueReasonCode::OfferRejected,
                message: message.clone(),
            })
        }
    }
}

/// Mark every step the journal still shows as running or ready as stopped.
pub(crate) fn stop_recorded_steps(
    tx: &JournalTx<'_>,
    attempt: &AttemptRef,
    steps: &BTreeMap<String, bella_journal::StepRecord>,
) -> Result<(), JournalError> {
    for (name, step) in steps {
        if matches!(step.state, StepState::Running | StepState::Ready) {
            tx.set_step_state(&attempt.attempt_id, name, StepState::Stopped, None)?;
            tx.append_event(
                attempt,
                AttemptEvent::StepChanged {
                    step: name.clone(),
                    state: StepState::Stopped,
                    exit_code: None,
                },
            )?;
        }
    }
    Ok(())
}

/// Whether `name` looks like an attempt workspace directory created by
/// [`crate::runner`] (`<12-hex-chars>` from `short_id` or `att_<32-hex-chars>`).
/// Never matches `.caches`, user folders like `dist`, or arbitrary names.
fn is_attempt_workspace_dir_name(name: &str) -> bool {
    let is_lower_hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (name.len() == 12 && is_lower_hex(name))
        || (name.len() == 36
            && name
                .strip_prefix("att_")
                .is_some_and(|hex| hex.len() == 32 && is_lower_hex(hex)))
}

#[cfg(test)]
mod orphan_workspace_tests {
    use super::{
        AttemptHandle, LocalAttemptState, MachinePolicy, Telemetry, disk_pressure_target_free,
        is_attempt_workspace_dir_name, tests_support,
    };

    #[test]
    fn matches_only_attempt_workspace_names() {
        assert!(is_attempt_workspace_dir_name("0123456789ab"));
        assert!(is_attempt_workspace_dir_name(
            "att_0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_attempt_workspace_dir_name(".caches"));
        assert!(!is_attempt_workspace_dir_name("dist"));
        assert!(!is_attempt_workspace_dir_name("0123456789AB"));
        assert!(!is_attempt_workspace_dir_name("0123456789a"));
        assert!(!is_attempt_workspace_dir_name("att_short"));
    }

    #[test]
    fn quarantine_failure_tracks_reason_changes_and_resets_on_clear() {
        let handle = AttemptHandle::new(tests_support::offer("q1"), LocalAttemptState::Cleaning);
        assert_eq!(
            handle.record_quarantine_failure("os error 4".into()),
            (true, 1)
        );
        assert_eq!(
            handle.record_quarantine_failure("os error 4".into()),
            (false, 2)
        );
        assert_eq!(
            handle.record_quarantine_failure("os error 4".into()),
            (false, 3)
        );
        assert_eq!(
            handle.record_quarantine_failure("os error 32".into()),
            (true, 1)
        );
        handle.clear_quarantine();
        assert_eq!(
            handle.record_quarantine_failure("os error 32".into()),
            (true, 1)
        );
    }

    #[test]
    fn disk_pressure_target_free_respects_floor_headroom_and_disk_full() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut policy =
            MachinePolicy::defaults_for(bella_core::machine::MachineProfile::ProtectedWorkstation);
        policy.disk_free_floor_min_bytes = 50 * GIB;
        policy.disk_free_floor_percent = 0;

        let mut sample = Telemetry {
            disk_total_bytes: 465 * GIB,
            disk_free_bytes: 60 * GIB,
            ..Default::default()
        };

        assert_eq!(disk_pressure_target_free(&policy, None, false), None);
        assert_eq!(
            disk_pressure_target_free(&policy, Some(&sample), false),
            None
        );

        // Below floor -> aims for floor + 2 GiB recovery headroom.
        sample.disk_free_bytes = 48 * GIB;
        assert_eq!(
            disk_pressure_target_free(&policy, Some(&sample), false),
            Some(52 * GIB)
        );

        // Explicit disk_full flag triggers eviction even when free space is above floor.
        sample.disk_free_bytes = 60 * GIB;
        assert_eq!(
            disk_pressure_target_free(&policy, Some(&sample), true),
            Some(52 * GIB)
        );

        // Target is capped at total volume size.
        sample.disk_total_bytes = 51 * GIB;
        sample.disk_free_bytes = 40 * GIB;
        assert_eq!(
            disk_pressure_target_free(&policy, Some(&sample), false),
            Some(51 * GIB)
        );
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    use bella_core::ids::Digest;
    use bella_core::job::{CommandSpec, JobSpec, OutputSpec, StepKind, StepSpec};
    use bella_core::protocol::{AttemptRef, Offer};
    use bella_core::resources::{ResourceEnvelope, ResourceVector};
    use bella_core::{AttemptId, JobId, ProjectId, SnapshotId, UnixMillis};
    use std::collections::BTreeMap;

    pub(crate) fn offer(seed: &str) -> Offer {
        let reservation = ResourceVector::new(1000, 1 << 20, 0);
        Offer {
            attempt: AttemptRef {
                attempt_id: AttemptId::derive(seed.as_bytes()),
                generation: 1,
            },
            job_id: JobId::derive(seed.as_bytes()),
            project_id: ProjectId::derive(b"project"),
            snapshot_id: SnapshotId(Digest::of_bytes(b"snapshot")),
            manifest_digest: Digest::of_bytes(b"snapshot"),
            spec: JobSpec {
                recipe: "test".into(),
                recipe_digest: Digest::of_bytes(b"recipe"),
                steps: vec![StepSpec {
                    name: "build".into(),
                    kind: StepKind::Task,
                    command: CommandSpec::Argv {
                        argv: vec!["true".into()],
                    },
                    cwd: None,
                    env: BTreeMap::new(),
                    depends_on: vec![],
                    readiness: None,
                    timeout_secs: None,
                    no_output_timeout_secs: None,
                    resources: None,
                    ports: vec![],
                }],
                envelope: ResourceEnvelope::fixed(reservation.clone()),
                compatibility: Default::default(),
                placement: Default::default(),
                priority: Default::default(),
                retry_class: Default::default(),
                max_attempts: 1,
                timeout_secs: 60,
                cleanup_timeout_secs: 30,
                no_output_timeout_secs: None,
                cloud: Default::default(),
                source_lan_only: false,
                outputs: OutputSpec::default(),
                environment: None,
                env: BTreeMap::new(),
                caches: vec![],
                auto_size: true,
                disconnected_continuation_secs: 0,
                parallelism: None,
            },
            reservation,
            policy_revision: 1,
            expires_at: UnixMillis(u64::MAX / 4),
        }
    }

    pub(crate) fn b64_decode(text: &str) -> Vec<u8> {
        let value = |c: u8| -> u32 {
            match c {
                b'A'..=b'Z' => u32::from(c - b'A'),
                b'a'..=b'z' => u32::from(c - b'a') + 26,
                b'0'..=b'9' => u32::from(c - b'0') + 52,
                b'+' => 62,
                _ => 63,
            }
        };
        let mut out = Vec::new();
        for quad in text.as_bytes().chunks(4) {
            let pad = quad.iter().filter(|c| **c == b'=').count();
            let bits = quad
                .iter()
                .map(|c| if *c == b'=' { 0 } else { value(*c) })
                .fold(0u32, |acc, v| (acc << 6) | v);
            let bytes = [(bits >> 16) as u8, (bits >> 8) as u8, bits as u8];
            out.extend_from_slice(&bytes[..3 - pad]);
        }
        out
    }
}
