//! State shared by the HTTP handlers, the worker hub, the dispatch loop
//! and the sweeps.

use crate::adaptive::AdaptiveTracker;
use crate::config::Tuning;
use crate::error::Failure;
use crate::hub::Hub;
use crate::ratelimit::EnrollLimiter;
use bella_core::api::EventRecord;
use bella_core::ids::{AttemptId, FleetId, JobId, MachineId, SnapshotId};
use bella_core::job::QueueReasonCode;
use bella_core::{Clock, UnixMillis};
use bella_ledger::{AttemptTarget, Authenticated, Ledger, LedgerError};
use bella_net::{ControllerUrl, Fingerprint, TokenHash};
use bella_scheduler::OfferSetback;
use bytes::Bytes;
use std::time::Duration;

/// A machine that did not take a job's offer, until when the job stays off
/// it, and why.
pub type Setback = (MachineId, UnixMillis, OfferSetback);
use bella_store::FsStore;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{Notify, RwLock, Semaphore, broadcast};
use tokio_util::sync::CancellationToken;

pub(crate) type App = Arc<Shared>;

/// Lock a mutex whose protected data stays consistent across a panic: every
/// critical section in this crate is a handful of map operations.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An event paired with its pre-rendered SSE wire frame so fanning out to
/// many dashboard/client streams serializes JSON once instead of once per client.
pub(crate) struct PublishedEvent {
    pub record: EventRecord,
    pub sse_frame: Option<Bytes>,
}

pub(crate) fn format_sse_frame(event: &EventRecord) -> Option<Bytes> {
    let data = serde_json::to_string(event).ok()?;
    let kind: String = event.kind.chars().filter(|c| !c.is_control()).collect();
    Some(Bytes::from(format!(
        "id: {}\nevent: {kind}\ndata: {data}\n\n",
        event.seq
    )))
}

/// Fan-out of ledger events to event streams and long polls.
///
/// One pump task reads new events from the ledger and broadcasts them, so a
/// change costs one query however many clients are listening. A subscriber
/// that falls behind is told so by the channel and catches up from the
/// ledger, which remains the only source of truth.
pub(crate) struct EventBus {
    wake: Notify,
    sender: broadcast::Sender<Arc<PublishedEvent>>,
    /// Lowest `latest_event_seq` observed by a subscriber that attached while
    /// the pump was idle, letting the pump skip old events without risking loss.
    idle_floor: AtomicU64,
}

impl EventBus {
    fn new() -> Self {
        let (sender, _) = broadcast::channel(4096);
        Self {
            wake: Notify::new(),
            sender,
            idle_floor: AtomicU64::new(u64::MAX),
        }
    }

    pub(crate) fn has_subscribers(&self) -> bool {
        self.sender.receiver_count() > 0
    }

    /// Tell the pump that the ledger may hold new events. When nobody is
    /// listening, avoid waking the event pump altogether.
    pub(crate) fn touch(&self) {
        if self.has_subscribers() {
            self.wake.notify_one();
        }
    }

    pub(crate) fn subscribe(&self, current_seq: u64) -> broadcast::Receiver<Arc<PublishedEvent>> {
        let rx = self.sender.subscribe();
        self.idle_floor.fetch_min(current_seq, Ordering::AcqRel);
        self.wake.notify_one();
        rx
    }

    pub(crate) fn reset_idle_floor(&self) {
        self.idle_floor.store(u64::MAX, Ordering::Release);
    }

    pub(crate) fn take_idle_floor(&self) -> u64 {
        self.idle_floor.swap(u64::MAX, Ordering::AcqRel)
    }

    pub(crate) async fn wait_for_touch(&self) {
        self.wake.notified().await;
    }

    pub(crate) fn publish(&self, event: EventRecord) {
        if self.sender.receiver_count() == 0 {
            return;
        }
        let sse_frame = format_sse_frame(&event);
        let _ = self.sender.send(Arc::new(PublishedEvent {
            record: event,
            sse_frame,
        }));
    }
}

/// A cancellation the controller keeps sending until the attempt reports
/// that it is stopping.
#[derive(Clone, Debug)]
pub(crate) struct PendingCommand {
    pub target: AttemptTarget,
    pub reason: String,
    /// When it was last sent, on the controller's clock.
    pub last_sent: Option<UnixMillis>,
}

/// Generation-tagged bearer-token cache stored behind an `RwLock`.
pub(crate) type AuthCacheState = (u64, HashMap<TokenHash, Option<Arc<Authenticated>>>);

pub(crate) struct Shared {
    pub ledger: Arc<Ledger>,
    pub store: Arc<FsStore>,
    pub clock: Arc<dyn Clock>,
    pub tuning: Tuning,
    pub epoch: u64,
    pub fleet_id: FleetId,
    /// Fingerprint of the fleet certificate; `None` when serving plain HTTP.
    pub fingerprint: Option<Fingerprint>,
    /// Where enrollment strings point workers.
    pub public_url: ControllerUrl,
    /// When this process took over the ledger, on the controller's clock.
    pub started_at: UnixMillis,
    /// True until start-up recovery has finished; nothing is offered before.
    pub reconciling: AtomicBool,
    pub hub: Hub,
    dispatch_wake: Notify,
    pub events: EventBus,
    /// A job ended or was explained: its output is to be searched, or its
    /// source compared with that of an earlier failure.
    pub job_results: Notify,
    pub enroll_limiter: Mutex<EnrollLimiter>,
    /// Machines that recently did not take a job's offer, each with the time
    /// until which the job is not offered there again, and why.
    pub rejections: Mutex<HashMap<JobId, Vec<Setback>>>,
    /// Per-machine consecutive host-capacity rejections since the last fresh
    /// heartbeat or accepted offer, with the cooldown expiry. Prevents storms
    /// where a whole queue bounces off an overloaded worker before its updated
    /// heartbeat arrives.
    pub machine_capacity_rejections: Mutex<HashMap<MachineId, (u32, UnixMillis)>>,
    /// Cancellations awaiting the worker's first sign of cleanup.
    pub pending_cancels: Mutex<HashMap<AttemptId, PendingCommand>>,
    /// When `FinishEnvironment` was last sent for an attempt.
    pub finish_sent: Mutex<HashMap<AttemptId, UnixMillis>>,
    /// Machines currently flagged stale or unreachable by the liveness sweep.
    pub out_of_contact: Mutex<HashSet<MachineId>>,
    /// Attempts for which a worker's refusal already forced one reconcile.
    pub forced_reconciles: Mutex<HashSet<AttemptId>>,
    /// Bounded bearer-token auth cache (positive and negative) keyed by raw
    /// `TokenHash`, tagged with `ledger.auth_generation()` so any credential
    /// creation or revocation invalidates immediately without contending on reads.
    pub auth_cache: std::sync::RwLock<AuthCacheState>,
    /// Epoch bumped whenever a job with pending cross-worker build inputs is
    /// submitted (starts at 1 so boot checks once); when `checked == epoch`
    /// and no pending inputs exist, dispatch skips `build_inputs` queries.
    pub pending_builds_epoch: AtomicU64,
    pub pending_builds_checked: AtomicU64,
    /// Bounds concurrent blocking object upload/download tasks so a burst of
    /// large transfers never starves SQLite ledger calls on the blocking pool.
    pub object_io_permits: Arc<Semaphore>,
    /// Held shared while a snapshot or job that relies on stored objects is
    /// checked and committed, and exclusively while objects are collected,
    /// so a collection never removes what a concurrent commit just relied on.
    pub gc_gate: RwLock<()>,
    /// Snapshots whose objects were all found in the store since the last
    /// collection. Objects only disappear through a collection, so these
    /// need no second look until the next one.
    pub complete_snapshots: Mutex<HashSet<SnapshotId>>,
    /// Learned per-machine adaptive load caps and rolling CPU usage samples.
    pub adaptive: Mutex<AdaptiveTracker>,
    /// Messages to threads that a worker has, or that wait.
    pub deliveries: Mutex<crate::threads::Deliveries>,
    pub shutdown: CancellationToken,
}

impl Shared {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ledger: Arc<Ledger>,
        store: Arc<FsStore>,
        clock: Arc<dyn Clock>,
        tuning: Tuning,
        fingerprint: Option<Fingerprint>,
        public_url: ControllerUrl,
    ) -> Self {
        let limiter = EnrollLimiter::new(tuning.enroll_limits);
        let mut adaptive = AdaptiveTracker::default();
        if let Ok(records) = ledger.load_machine_adaptations() {
            adaptive.hydrate(records);
        }
        Self {
            epoch: ledger.epoch(),
            fleet_id: ledger.fleet_id().clone(),
            started_at: clock.now(),
            ledger,
            store,
            clock,
            tuning,
            fingerprint,
            public_url,
            reconciling: AtomicBool::new(true),
            hub: Hub::new(),
            dispatch_wake: Notify::new(),
            events: EventBus::new(),
            job_results: Notify::new(),
            enroll_limiter: Mutex::new(limiter),
            rejections: Mutex::new(HashMap::new()),
            machine_capacity_rejections: Mutex::new(HashMap::new()),
            pending_cancels: Mutex::new(HashMap::new()),
            finish_sent: Mutex::new(HashMap::new()),
            out_of_contact: Mutex::new(HashSet::new()),
            forced_reconciles: Mutex::new(HashSet::new()),
            auth_cache: std::sync::RwLock::new((0, HashMap::new())),
            pending_builds_epoch: AtomicU64::new(1),
            pending_builds_checked: AtomicU64::new(0),
            object_io_permits: Arc::new(Semaphore::new(32)),
            gc_gate: RwLock::new(()),
            complete_snapshots: Mutex::new(HashSet::new()),
            adaptive: Mutex::new(adaptive),
            deliveries: Mutex::new(crate::threads::Deliveries::default()),
            shutdown: CancellationToken::new(),
        }
    }

    pub(crate) fn now(&self) -> UnixMillis {
        self.clock.now()
    }

    pub(crate) fn is_reconciling(&self) -> bool {
        self.reconciling.load(Ordering::SeqCst)
    }

    /// Ask for a dispatch pass: capacity, the queue or a machine changed.
    pub(crate) fn kick_dispatch(&self) {
        self.dispatch_wake.notify_one();
    }

    pub(crate) async fn dispatch_kicked(&self) {
        self.dispatch_wake.notified().await;
    }

    /// The ledger changed in a way clients may be waiting for and the
    /// scheduler may act on.
    pub(crate) fn changed(&self) {
        self.events.touch();
        self.kick_dispatch();
    }

    /// Run a ledger operation on a blocking thread. The ledger is
    /// synchronous and each call is one transaction; a task that is dropped
    /// while it waits does not interrupt the transaction.
    pub(crate) async fn db<T, F>(self: &Arc<Self>, f: F) -> Result<T, LedgerError>
    where
        T: Send + 'static,
        F: FnOnce(&Ledger) -> Result<T, LedgerError> + Send + 'static,
    {
        let ledger = self.ledger.clone();
        match tokio::task::spawn_blocking(move || f(&ledger)).await {
            Ok(result) => result,
            Err(join) => Err(LedgerError::Io(std::io::Error::other(format!(
                "a ledger task did not finish: {join}"
            )))),
        }
    }

    /// Run blocking work (object store, manifest parsing, scheduling) that
    /// needs the shared state.
    pub(crate) async fn blocking<T, F>(self: &Arc<Self>, f: F) -> Result<T, Failure>
    where
        T: Send + 'static,
        F: FnOnce(&Arc<Shared>) -> Result<T, Failure> + Send + 'static,
    {
        let app = self.clone();
        match tokio::task::spawn_blocking(move || f(&app)).await {
            Ok(result) => result,
            Err(join) => Err(Failure::internal(format!(
                "a blocking task did not finish: {join}"
            ))),
        }
    }

    pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<Arc<PublishedEvent>> {
        self.events.subscribe(self.ledger.latest_event_seq())
    }

    pub(crate) fn note_pending_build(&self) {
        self.pending_builds_epoch.fetch_add(1, Ordering::Release);
    }

    /// Remember that `machine` should not be offered `job` again for the
    /// rejection back-off.
    pub(crate) fn note_rejection(&self, job: &JobId, machine: &MachineId, setback: OfferSetback) {
        let now = self.now();
        let until = now.plus(self.tuning.rejection_backoff);
        let mut rejections = lock(&self.rejections);
        if rejections.len() >= 10_000 {
            rejections.retain(|_, list| {
                list.retain(|(_, exp, _)| *exp > now);
                !list.is_empty()
            });
        }
        let entry = rejections.entry(job.clone()).or_default();
        entry.retain(|(id, _, _)| id != machine);
        entry.push((machine.clone(), until, setback));
    }

    /// Track consecutive host-wide capacity/protection rejections on `machine`
    /// between heartbeats. After two consecutive rejections without an
    /// intervening heartbeat or acceptance, dispatch pauses offers to `machine`
    /// until its fresh heartbeat arrives (or at most 5 s / one heartbeat).
    pub(crate) fn note_machine_capacity_rejection(
        &self,
        machine: &MachineId,
        code: QueueReasonCode,
    ) {
        let host_wide = matches!(
            code,
            QueueReasonCode::ForegroundProtection
                | QueueReasonCode::WaitingForCapacity
                | QueueReasonCode::MemoryPressure
                | QueueReasonCode::DiskLow
                | QueueReasonCode::OnBattery
                | QueueReasonCode::Overheated
                | QueueReasonCode::MachinePaused
                | QueueReasonCode::MachineDraining
        );
        if !host_wide {
            return;
        }
        let now = self.now();
        let cooldown = self.tuning.heartbeat_interval.min(Duration::from_secs(5));
        let until = now.plus(cooldown);
        let mut map = lock(&self.machine_capacity_rejections);
        let entry = map.entry(machine.clone()).or_insert((0, until));
        if entry.1 <= now {
            entry.0 = 1;
        } else {
            entry.0 = entry.0.saturating_add(1);
        }
        entry.1 = until;
    }

    /// Clear any pending capacity-rejection cooldown for `machine`. Returns
    /// `true` if offers to the machine had been paused by the cooldown.
    pub(crate) fn clear_machine_capacity_rejection(&self, machine: &MachineId) -> bool {
        lock(&self.machine_capacity_rejections)
            .remove(machine)
            .is_some_and(|(count, _)| count >= 2)
    }

    /// Whether `machine` is temporarily paused from receiving new offers while
    /// awaiting a fresh heartbeat after consecutive capacity rejections.
    pub(crate) fn is_machine_in_capacity_cooldown(
        &self,
        machine: &MachineId,
        now: UnixMillis,
    ) -> bool {
        let mut map = lock(&self.machine_capacity_rejections);
        match map.get(machine).copied() {
            Some((count, until)) if until > now => count >= 2,
            Some(_) => {
                map.remove(machine);
                false
            }
            None => false,
        }
    }

    /// Persist a machine's updated adaptive load record to the ledger.
    pub(crate) async fn save_adaptive(self: &Arc<Self>, record: bella_ledger::AdaptiveRecord) {
        if let Err(error) = self
            .db(move |ledger| ledger.save_machine_adaptation(&record))
            .await
        {
            tracing::warn!(%error, "could not persist machine adaptive load state");
        }
    }

    /// Populate `MachineView::adaptive` from the in-memory tracker.
    pub(crate) fn attach_adaptive(&self, view: &mut bella_core::api::MachineView) {
        let fallback_cpu = view.telemetry.as_ref().map(|t| t.cpu_used_milli);
        let logical_cpus = view.inventory.hardware.logical_cpus;
        view.adaptive = Some(lock(&self.adaptive).view(&view.id, logical_cpus, fallback_cpu));
    }
}
