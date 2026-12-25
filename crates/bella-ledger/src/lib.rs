//! Controller persistence and transactional state transitions (SQLite).
//!
//! The ledger is the controller's only durable state. Every operation runs
//! in one SQLite transaction: it either commits completely, together with
//! the event rows that describe it, or returns an error and changes
//! nothing. The invariants of `docs/architecture.md` §3 are checked inside
//! those transactions, so no interleaving of callers can break them:
//!
//! * [`Ledger::create_offer`] checks capacity, concurrency and "no
//!   unresolved attempt" in the transaction that creates the reservation,
//!   and a unique index allows one held attempt per job.
//! * [`Ledger::commit_start`] persists the start permit. From then on only
//!   a release proof, a proven reboot or an operator frees the reservation;
//!   rejection, revocation and expiry are refused.
//! * A reservation is released by exactly one statement that flips
//!   `held` from 1 to 0, so a release applies at most once.
//! * Attempt events are fenced by generation and deduplicated by sequence.
//! * A machine is offered nothing until it has reconciled since it last
//!   connected, in the current controller epoch.
//! * Opening the database bumps the controller epoch, and every write
//!   checks that its ledger still holds the newest epoch, so a superseded
//!   controller process can read but no longer change anything.
//!
//! The API is synchronous. A [`Ledger`] wraps one connection behind a
//! mutex; call it from a blocking thread.
//!
//! # Event kinds
//!
//! Each transition appends one [`bella_core::api::EventRecord`]:
//!
//! | Entity | Kinds |
//! | --- | --- |
//! | fleet | `fleet.created`, `fleet.controller_started`, `principal.created`, `principal.revoked`, `pairing_code.created`, `pairing_code.consumed` |
//! | machine | `machine.enrolled`, `machine.connected`, `machine.disconnected`, `machine.reconciled`, `machine.inventory_changed`, `machine.policy_changed`, `machine.renamed`, `machine.flags_changed`, `machine.local_control_changed`, `machine.retired`, `machine.revoked`, and one pair per controller-set condition: `machine.draining` / `machine.draining_cleared`, `machine.stale` / `machine.stale_cleared`, `machine.unreachable` / `machine.unreachable_cleared`, and so on for every `AvailabilityFlag` |
//! | project | `project.created`, `project.policy_changed` |
//! | snapshot | `snapshot.registered` |
//! | job | `job.queued`, `job.offered`, `job.preparing`, `job.executing`, `job.collecting`, `job.cleaning`, `job.quarantined`, `job.finished`, `job.cancel_requested` |
//! | attempt | `attempt.offered`, `attempt.accepted`, `attempt.rejected`, `attempt.revoked`, `attempt.expired`, `attempt.cancelled`, `attempt.forgotten`, `attempt.start_committed`, `attempt.start_delivered`, `attempt.preparing`, `attempt.started`, `attempt.step_changed`, `attempt.environment_ready`, `attempt.collecting`, `attempt.artifact_published`, `attempt.exited`, `attempt.cleanup`, `attempt.released`, `attempt.quarantined`, `attempt.uncertain`, `attempt.uncertain_cleared`, `attempt.log_truncated` |
//! | environment | `environment.ready`, `environment.renewed`, `environment.finishing`, `environment.ended`, `environment.quarantined` |
//!
//! `attempt.rejected`, `.revoked`, `.expired`, `.cancelled` and
//! `.forgotten` release the reservation of an offer that never started;
//! `attempt.released` releases one that did, and its `reason` is `proof`,
//! `reboot`, `never_delivered` or `operator`.
//!
//! Heartbeats, lease touches, authority renewals and queue-reason updates
//! are observations rather than transitions and write no event.

mod artifacts;
mod attempts;
mod db;
mod distribution;
pub use distribution::PendingInputs;
mod diagnosis;
mod environments;
mod error;
mod events;
mod evidence;
mod failures;
mod handshake;
mod identity;
mod jobs;
mod logs;
mod machines;
mod messages;
pub mod notes;
mod phase;
pub mod profile;
mod projects;
pub use profile::{Profile, UtilizationHistory};
mod reconcile;
mod records;
mod reports;
mod schema;
mod threads;
mod views;

pub use error::LedgerError;
pub use jobs::JobEvaluationRow;
pub use records::*;
pub use rusqlite;
pub use threads::ThreadMail;

use bella_core::ids::{FleetId, JobId, SnapshotId};
use bella_core::job::JobSpec;
use bella_core::snapshot::SnapshotMeta;
use bella_core::{Clock, Digest, UnixMillis};
use db::Ctx;
use rusqlite::{Connection, TransactionBehavior};
use std::collections::{HashMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub type Result<T, E = LedgerError> = std::result::Result<T, E>;

/// Summary of rows and log files removed by [`Ledger::prune_history`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub jobs_logs_pruned: usize,
    pub log_chunks_deleted: usize,
    pub log_files_deleted: usize,
    pub idempotency_keys_deleted: usize,
    pub pairing_codes_deleted: usize,
}

struct WriterState {
    conn: Connection,
    sync_full: bool,
    last_data_version: Option<i64>,
}

struct ReaderPool {
    idle: Mutex<VecDeque<Connection>>,
    available: Condvar,
}

impl ReaderPool {
    fn new(conns: Vec<Connection>) -> Self {
        Self {
            idle: Mutex::new(conns.into_iter().collect()),
            available: Condvar::new(),
        }
    }

    fn checkout(&self) -> (Connection, Duration) {
        let asked = Instant::now();
        let mut guard = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(conn) = guard.pop_front() {
                return (conn, asked.elapsed());
            }
            guard = self
                .available
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn checkin(&self, conn: Connection) {
        let mut guard = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push_back(conn);
        drop(guard);
        self.available.notify_one();
    }
}

/// The controller's durable state. See the crate documentation.
pub struct Ledger {
    /// The one connection that writes.
    writer: Mutex<WriterState>,
    /// Pooled read-only connections. In WAL mode a reader sees the last
    /// committed state and never waits for a writer, so queries do not queue
    /// behind commits. `None` for an in-memory ledger, which reads on `writer`.
    readers: Option<ReaderPool>,
    /// Open append handles for attempt log files, avoiding open/stat/close on
    /// every chunk.
    log_files: Mutex<logs::LogFilePool>,
    /// Incremented synchronously whenever any principal or machine credential
    /// is revoked, retired, or renamed, so in-memory auth caches invalidate
    /// before the next request.
    auth_generation: AtomicU64,
    /// Bounded cache of immutable job specs by job ID, avoiding repeated SQLite
    /// blob reads and JSON deserialization during scheduling and `/explain`.
    spec_cache: Mutex<HashMap<JobId, Arc<JobSpec>>>,
    /// What earlier runs of the same work showed, until another one ends.
    profile_cache: Mutex<HashMap<Digest, profile::Remembered>>,
    /// Bounded cache of immutable snapshot metadata by snapshot ID.
    snapshot_meta_cache: Mutex<HashMap<SnapshotId, Arc<SnapshotMeta>>>,
    clock: Arc<dyn Clock>,
    epoch: u64,
    fleet_id: FleetId,
    log_dir: Option<PathBuf>,
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ledger")
            .field("epoch", &self.epoch)
            .field("fleet_id", &self.fleet_id)
            .field("log_dir", &self.log_dir)
            .finish_non_exhaustive()
    }
}

impl Ledger {
    /// Open (creating if needed) the database at `path` and take it over:
    /// apply pending migrations, bump and persist the controller epoch,
    /// create the fleet id on first use and mark every machine
    /// disconnected, all in one transaction. Reservations are untouched:
    /// each machine reconciles before it is offered work again.
    ///
    /// Fails with [`LedgerError::SchemaTooNew`] when the database was
    /// written by a newer schema version. Log bytes are kept in a `logs`
    /// directory next to the database file.
    pub fn open(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> Result<Self> {
        let path = path.as_ref();
        let conn = Connection::open(path)?;
        let log_dir = path.parent().unwrap_or(Path::new("")).join("logs");
        let mut ledger = Self::init(conn, clock, Some(log_dir), true)?;
        // Opened after `init`, so they see the migrated schema.
        let readers = (0..READERS)
            .map(|_| open_reader(path))
            .collect::<Result<Vec<_>>>()?;
        ledger.readers = Some(ReaderPool::new(readers));
        Ok(ledger)
    }

    /// A private in-memory database, for tests and tools. Log bytes are
    /// kept in the database.
    pub fn open_in_memory(clock: Arc<dyn Clock>) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, clock, None, false)
    }

    fn init(
        mut conn: Connection,
        clock: Arc<dyn Clock>,
        log_dir: Option<PathBuf>,
        file_backed: bool,
    ) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(10))?;
        // Keep statement caches and SQLite page caches compact so the
        // controller stays well under a few tens of MiB RSS.
        conn.set_prepared_statement_cache_capacity(128);
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "cache_size", -4096i64)?;
        conn.pragma_update(None, "journal_size_limit", 33_554_432i64)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        if file_backed {
            conn.pragma_update(None, "mmap_size", 33_554_432i64)?;
        }
        let now = clock.now();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        schema::migrate(&tx, schema::LEDGER, schema::MIGRATIONS)?;
        let (epoch, fleet_id) = schema::begin_epoch(&tx, now)?;
        tx.commit()?;
        let data_version: Option<i64> = conn
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .ok();
        Ok(Self {
            writer: Mutex::new(WriterState {
                conn,
                sync_full: true,
                last_data_version: data_version,
            }),
            readers: None,
            log_files: Mutex::new(logs::LogFilePool::default()),
            auth_generation: AtomicU64::new(0),
            spec_cache: Mutex::new(HashMap::new()),
            profile_cache: Mutex::new(HashMap::new()),
            snapshot_meta_cache: Mutex::new(HashMap::new()),
            clock,
            epoch,
            fleet_id,
            log_dir,
        })
    }

    /// The controller epoch this ledger was opened with. It is one greater
    /// than the epoch of the previous open of the same database.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn fleet_id(&self) -> &FleetId {
        &self.fleet_id
    }

    /// Monotonic counter bumped whenever any token/machine auth state changes.
    pub fn auth_generation(&self) -> u64 {
        self.auth_generation.load(Ordering::Acquire)
    }

    pub(crate) fn bump_auth_generation(&self) {
        self.auth_generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn evict_spec_cache(&self, job: &JobId) {
        self.spec_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(job);
    }

    pub(crate) fn close_log_file(&self, attempt_id: &str) {
        self.log_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .close(attempt_id);
    }

    /// Run `PRAGMA optimize` on the writer connection so SQLite's query
    /// planner stays calibrated without full `ANALYZE` scans.
    pub fn optimize(&self) -> Result<()> {
        let state = self.lock_writer();
        state.conn.execute_batch("PRAGMA optimize;")?;
        Ok(())
    }

    /// Prune expired idempotency keys, expired pairing codes, and historical
    /// log chunks/files for finished jobs older than `log_retention` (bounded
    /// per call so the writer is never stalled).
    pub fn prune_history(
        &self,
        log_retention: Duration,
        key_retention: Duration,
    ) -> Result<PruneReport> {
        let now = self.clock.now();
        let key_cutoff = db::ms(now.minus(key_retention));
        let log_cutoff = db::ms(now.minus(log_retention));
        let now_ms = db::ms(now);

        // Pre-check with a reader so idle runs acquire no write lock.
        let (has_keys, has_codes, old_jobs) = self.read(|c| {
            let has_keys = db::opt_row(
                c.conn,
                "SELECT 1 FROM idempotency_keys WHERE created_at < ?1 LIMIT 1",
                rusqlite::params![key_cutoff],
                |_| Ok(()),
            )?
            .is_some();
            let has_codes = db::opt_row(
                c.conn,
                "SELECT 1 FROM pairing_codes WHERE expires_at < ?1 LIMIT 1",
                rusqlite::params![now_ms],
                |_| Ok(()),
            )?
            .is_some();
            let old_jobs = db::all_rows(
                c.conn,
                "SELECT j.id FROM jobs j
                 WHERE j.phase = 'finished' AND j.updated_at < ?1
                   AND EXISTS (SELECT 1 FROM log_chunks lc WHERE lc.job_id = j.id)
                 ORDER BY j.seq ASC LIMIT 100",
                rusqlite::params![log_cutoff],
                |row| db::text(row, 0),
            )?;
            Ok((has_keys, has_codes, old_jobs))
        })?;

        if !has_keys && !has_codes && old_jobs.is_empty() {
            return Ok(PruneReport::default());
        }

        let (mut report, attempt_ids) = self.write(|c| {
            let mut report = PruneReport::default();
            if has_keys {
                report.idempotency_keys_deleted = db::exec(
                    c.conn,
                    "DELETE FROM idempotency_keys WHERE created_at < ?1",
                    rusqlite::params![key_cutoff],
                )?;
            }
            if has_codes {
                report.pairing_codes_deleted = db::exec(
                    c.conn,
                    "DELETE FROM pairing_codes WHERE expires_at < ?1",
                    rusqlite::params![now_ms],
                )?;
            }
            let mut attempt_ids = Vec::new();
            for job_id in &old_jobs {
                let job_attempts = db::all_rows(
                    c.conn,
                    "SELECT id FROM attempts WHERE job_id = ?1",
                    rusqlite::params![job_id],
                    |row| db::text(row, 0),
                )?;
                let deleted = db::exec(
                    c.conn,
                    "DELETE FROM log_chunks WHERE job_id = ?1",
                    rusqlite::params![job_id],
                )?;
                for aid in &job_attempts {
                    db::exec(
                        c.conn,
                        "DELETE FROM log_streams WHERE attempt_id = ?1",
                        rusqlite::params![aid],
                    )?;
                }
                if deleted > 0 || !job_attempts.is_empty() {
                    report.jobs_logs_pruned += 1;
                    report.log_chunks_deleted += deleted;
                    attempt_ids.extend(job_attempts);
                }
            }
            Ok((report, attempt_ids))
        })?;

        if let Some(dir) = &self.log_dir {
            for aid in &attempt_ids {
                self.close_log_file(aid);
                let path = dir.join(format!("{aid}.log"));
                if std::fs::remove_file(&path).is_ok() {
                    report.log_files_deleted += 1;
                }
            }
        }
        Ok(report)
    }

    /// The ledger clock's current time.
    pub fn now(&self) -> UnixMillis {
        self.clock.now()
    }

    /// Apply a component's numbered migrations in one transaction and
    /// return the resulting version. The first entry of `migrations` is
    /// version 1. Versions are tracked per component, so a second call with
    /// the same list does nothing and a longer list applies only the new
    /// entries. Fails with [`LedgerError::SchemaTooNew`] when the database
    /// is ahead of the list.
    #[track_caller]
    pub fn apply_component_migrations(&self, component: &str, migrations: &[&str]) -> Result<u32> {
        if component.is_empty() || component == schema::LEDGER {
            return Err(LedgerError::Invalid(format!(
                "`{component}` is not a valid component name"
            )));
        }
        self.with_transaction(|tx| schema::migrate(tx, component, migrations))
    }

    /// Run `f` in one write transaction on the ledger's connection. The
    /// transaction commits when `f` returns `Ok` and rolls back otherwise.
    /// Like every ledger write it is refused with
    /// [`LedgerError::StaleEpoch`] once a newer controller has opened the
    /// database. Ledger methods must not be called from inside `f`: the
    /// connection is locked for its duration.
    #[track_caller]
    pub fn with_transaction<T, E>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<LedgerError>,
    {
        let mut state = self.lock_writer();
        Self::ensure_sync(&mut state, true).map_err(E::from)?;
        let epoch = self.epoch;
        let last_dv = state.last_data_version;
        let tx = state
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(LedgerError::from)?;
        let new_dv = Self::check_owner(&tx, epoch, last_dv).map_err(E::from)?;
        let out = f(&tx)?;
        tx.commit().map_err(LedgerError::from)?;
        state.last_data_version = new_dv;
        Ok(out)
    }

    fn ensure_sync(state: &mut WriterState, full: bool) -> Result<()> {
        if state.sync_full != full {
            state
                .conn
                .pragma_update(None, "synchronous", if full { "FULL" } else { "NORMAL" })?;
            state.sync_full = full;
        }
        Ok(())
    }

    fn check_owner(conn: &Connection, epoch: u64, last_dv: Option<i64>) -> Result<Option<i64>> {
        let dv: Option<i64> = conn
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .ok();
        if dv.is_none() || dv != last_dv {
            schema::ensure_owner(conn, epoch)?;
        }
        Ok(dv)
    }

    #[track_caller]
    fn lock_writer(&self) -> HeldWriter<'_> {
        let caller = Location::caller();
        let asked = Instant::now();
        // A panic while the lock was held dropped its transaction, which
        // rolled back, so the connection is consistent.
        let state = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        HeldWriter {
            state,
            caller,
            waited: asked.elapsed(),
            since: Instant::now(),
        }
    }

    /// A read-only connection from the pool, or the writer for in-memory ledgers.
    #[track_caller]
    fn reader(&self) -> HeldReader<'_> {
        let caller = Location::caller();
        match &self.readers {
            Some(pool) => {
                let (conn, waited) = pool.checkout();
                HeldReader::Pooled {
                    pool,
                    conn: Some(conn),
                    caller,
                    waited,
                    since: Instant::now(),
                }
            }
            None => HeldReader::Writer(self.lock_writer()),
        }
    }

    /// Like [`Ledger::write`], but the commit does not wait for the disk.
    /// For records that are rewritten constantly and worth nothing after a
    /// power cut, such as a heartbeat: in WAL mode the commit is still
    /// atomic and the database stays consistent, and the next durable
    /// commit makes it durable too.
    #[track_caller]
    pub(crate) fn write_relaxed<T>(&self, f: impl FnOnce(&Ctx<'_>) -> Result<T>) -> Result<T> {
        let mut state = self.lock_writer();
        Self::ensure_sync(&mut state, false)?;
        let epoch = self.epoch;
        let last_dv = state.last_data_version;
        let tx = state
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let new_dv = Self::check_owner(&tx, epoch, last_dv)?;
        let ctx = Ctx {
            conn: &tx,
            now: self.clock.now(),
            epoch: self.epoch,
            fleet_id: &self.fleet_id,
            log_dir: self.log_dir.as_deref(),
        };
        let out = f(&ctx)?;
        tx.commit()?;
        state.last_data_version = new_dv;
        Ok(out)
    }

    /// Run a state transition in one immediate transaction, provided this
    /// ledger still owns the database.
    #[track_caller]
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Ctx<'_>) -> Result<T>) -> Result<T> {
        let mut state = self.lock_writer();
        Self::ensure_sync(&mut state, true)?;
        let epoch = self.epoch;
        let last_dv = state.last_data_version;
        let tx = state
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let new_dv = Self::check_owner(&tx, epoch, last_dv)?;
        let ctx = Ctx {
            conn: &tx,
            now: self.clock.now(),
            epoch: self.epoch,
            fleet_id: &self.fleet_id,
            log_dir: self.log_dir.as_deref(),
        };
        let out = f(&ctx)?;
        tx.commit()?;
        state.last_data_version = new_dv;
        Ok(out)
    }

    /// Run multi-statement queries against one consistent snapshot.
    #[track_caller]
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Ctx<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.reader();
        let tx = conn.transaction()?;
        let ctx = Ctx {
            conn: &tx,
            now: self.clock.now(),
            epoch: self.epoch,
            fleet_id: &self.fleet_id,
            log_dir: self.log_dir.as_deref(),
        };
        f(&ctx)
    }

    /// Run a single-statement read without the overhead of explicit
    /// `BEGIN`/`ROLLBACK` statements (SQLite provides snapshot isolation
    /// per statement automatically in WAL mode).
    #[track_caller]
    pub(crate) fn read_single<T>(&self, f: impl FnOnce(&Ctx<'_>) -> Result<T>) -> Result<T> {
        let conn = self.reader();
        let ctx = Ctx {
            conn: &conn,
            now: self.clock.now(),
            epoch: self.epoch,
            fleet_id: &self.fleet_id,
            log_dir: self.log_dir.as_deref(),
        };
        f(&ctx)
    }
}

/// Read-only connections next to the writing one.
const READERS: usize = 3;

/// Open a read-only connection to the ledger at `path`.
fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.set_prepared_statement_cache_capacity(128);
    conn.pragma_update(None, "query_only", "ON")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "cache_size", -2048i64)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "mmap_size", 33_554_432i64)?;
    Ok(conn)
}

/// Every ledger user, heartbeats included, waits while one call holds the
/// connection, so a call that holds it this long is logged with its caller.
const SLOW_HOLD: Duration = Duration::from_millis(500);

struct HeldWriter<'a> {
    state: MutexGuard<'a, WriterState>,
    caller: &'static Location<'static>,
    waited: Duration,
    since: Instant,
}

impl Deref for HeldWriter<'_> {
    type Target = WriterState;

    fn deref(&self) -> &WriterState {
        &self.state
    }
}

impl DerefMut for HeldWriter<'_> {
    fn deref_mut(&mut self) -> &mut WriterState {
        &mut self.state
    }
}

impl Drop for HeldWriter<'_> {
    fn drop(&mut self) {
        let held = self.since.elapsed();
        if held >= SLOW_HOLD || self.waited >= SLOW_HOLD {
            tracing::warn!(
                caller = %self.caller,
                held_ms = held.as_millis() as u64,
                waited_ms = self.waited.as_millis() as u64,
                "a ledger call kept the database busy for a long time"
            );
        }
    }
}

enum HeldReader<'a> {
    Pooled {
        pool: &'a ReaderPool,
        conn: Option<Connection>,
        caller: &'static Location<'static>,
        waited: Duration,
        since: Instant,
    },
    Writer(HeldWriter<'a>),
}

impl Deref for HeldReader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            HeldReader::Pooled { conn, .. } => conn.as_ref().expect("reader connection present"),
            HeldReader::Writer(w) => &w.state.conn,
        }
    }
}

impl DerefMut for HeldReader<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        match self {
            HeldReader::Pooled { conn, .. } => conn.as_mut().expect("reader connection present"),
            HeldReader::Writer(w) => &mut w.state.conn,
        }
    }
}

impl Drop for HeldReader<'_> {
    fn drop(&mut self) {
        if let HeldReader::Pooled {
            pool,
            conn,
            caller,
            waited,
            since,
        } = self
        {
            if let Some(c) = conn.take() {
                pool.checkin(c);
            }
            let held = since.elapsed();
            if held >= SLOW_HOLD || *waited >= SLOW_HOLD {
                tracing::warn!(
                    caller = %caller,
                    held_ms = held.as_millis() as u64,
                    waited_ms = waited.as_millis() as u64,
                    "a ledger reader kept a connection busy for a long time"
                );
            }
        }
    }
}
