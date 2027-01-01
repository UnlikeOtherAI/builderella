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
mod compress;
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
mod health;
mod identity;
mod jobs;
mod logs;
mod machines;
mod messages;
pub mod notes;
pub mod observation;
mod phase;
pub mod profile;
mod projects;
pub use profile::{Profile, UtilizationHistory};
mod reconcile;
mod records;
mod reports;
mod reservations;
mod schema;
mod telemetry;
mod threads;
mod views;
pub mod work;

pub use error::LedgerError;
pub use jobs::JobEvaluationRow;
pub use machines::PolicyEditOptions;
pub use records::*;
pub use rusqlite;
pub use threads::ThreadMail;

use bella_core::ids::{FleetId, MachineId, SnapshotId};
use bella_core::job::JobSpec;
use bella_core::machine::{Inventory, MachinePolicy};
use bella_core::snapshot::SnapshotMeta;
use bella_core::{Clock, Digest, UnixMillis};
use db::Ctx;
use rusqlite::{Connection, TransactionBehavior};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub type Result<T, E = LedgerError> = std::result::Result<T, E>;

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

/// Cached immutable machine inventory and policy keyed by `(inventory_digest, policy_revision)`.
type MachineStaticCacheEntry = (Digest, u64, Arc<Inventory>, Arc<MachinePolicy>);

/// The controller's durable state. See the crate documentation.
pub struct Ledger {
    /// The one connection that writes.
    writer: Mutex<WriterState>,
    /// Pooled read-only connections. In WAL mode a reader sees the last
    /// committed state and never waits for a writer, so queries do not queue
    /// behind commits. `None` for an in-memory ledger, which reads on `writer`.
    readers: Option<ReaderPool>,
    /// Dedicated connection for non-blocking `PRAGMA wal_checkpoint(PASSIVE)`
    /// runs off the writer mutex (`None` for in-memory ledgers). Never executes
    /// SQL writes.
    checkpointer: Option<Mutex<Connection>>,
    /// Open append handles for attempt log files, avoiding open/stat/close on
    /// every chunk.
    log_files: Mutex<logs::LogFilePool>,
    /// Incremented synchronously whenever any principal or machine credential
    /// is created, enrolled, revoked, retired, or renamed, so in-memory auth
    /// caches (positive and negative) invalidate before the next request.
    auth_generation: AtomicU64,
    /// Monotonic counter bumped whenever any job finishes, letting profile and
    /// utilization caches serve hits with zero SQLite queries when unchanged.
    finished_jobs_version: AtomicU64,
    /// Highest committed event sequence observed by this process, allowing
    /// idle event pumps to wake/skip without querying SQLite.
    latest_event_seq: AtomicU64,
    /// Bounded cache of immutable job specs keyed by content digest, avoiding
    /// repeated SQLite blob reads, decompression, and JSON deserialization.
    spec_cache: Mutex<HashMap<Digest, Arc<JobSpec>>>,
    /// Cached immutable `(Inventory, MachinePolicy)` per machine keyed by
    /// `(inventory_digest, policy_revision)`, avoiding repeated 5–25 KB JSON
    /// reads and deserialization on every dispatch tick.
    machine_static_cache: Mutex<HashMap<MachineId, MachineStaticCacheEntry>>,
    /// What earlier runs of the same work showed, until another one ends.
    profile_cache: Mutex<HashMap<profile::ProfileKey, profile::Remembered>>,
    /// Cached cross-origin utilization histories, invalidated by `finished_jobs_version`.
    util_cache: Mutex<HashMap<work::WorkIdentity, (u64, profile::UtilizationHistory)>>,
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
        let checkpointer = open_checkpointer(path)?;
        ledger.readers = Some(ReaderPool::new(readers));
        ledger.checkpointer = Some(Mutex::new(checkpointer));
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
        conn.busy_timeout(WRITER_BUSY_TIMEOUT)?;
        // The ledger uses more distinct statements than the default cache holds.
        conn.set_prepared_statement_cache_capacity(256);
        if file_backed {
            let page_count: i64 = conn
                .pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap_or(1);
            if page_count == 0 {
                let _ = conn.pragma_update(None, "auto_vacuum", "INCREMENTAL");
            }
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // 64 MiB page cache for the writer; readers share clean pages through
        // the OS page cache / mmap.
        conn.pragma_update(None, "cache_size", -65536i64)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        if file_backed {
            conn.pragma_update(None, "journal_size_limit", 67_108_864i64)?;
            conn.pragma_update(None, "mmap_size", 536_870_912i64)?;
            // Raise the synchronous auto-checkpoint threshold from 1000 (4 MiB)
            // to 4096 (16 MiB) as a safety backstop; periodic `checkpoint_passive`
            // runs off the writer mutex so heartbeats never stall behind WAL flushes.
            conn.pragma_update(None, "wal_autocheckpoint", 4096i64)?;
        }
        let now = clock.now();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        schema::migrate(&tx, schema::LEDGER, schema::MIGRATIONS)?;
        schema::backfill_storage(&tx)?;
        let (epoch, fleet_id) = schema::begin_epoch(&tx, now)?;
        tx.commit()?;
        let _ = conn.pragma_update(None, "optimize", "0x10002");
        let data_version: Option<i64> = conn
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .ok();
        let initial_event_seq: u64 = conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|v| v.max(0) as u64)
            .unwrap_or(0);
        Ok(Self {
            writer: Mutex::new(WriterState {
                conn,
                sync_full: true,
                last_data_version: data_version,
            }),
            readers: None,
            checkpointer: None,
            log_files: Mutex::new(logs::LogFilePool::default()),
            auth_generation: AtomicU64::new(0),
            finished_jobs_version: AtomicU64::new(0),
            latest_event_seq: AtomicU64::new(initial_event_seq),
            spec_cache: Mutex::new(HashMap::new()),
            machine_static_cache: Mutex::new(HashMap::new()),
            profile_cache: Mutex::new(HashMap::new()),
            util_cache: Mutex::new(HashMap::new()),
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

    /// Highest committed event sequence recorded by this ledger instance.
    pub fn latest_event_seq(&self) -> u64 {
        self.latest_event_seq.load(Ordering::Acquire)
    }

    pub(crate) fn bump_auth_generation(&self) {
        self.auth_generation.fetch_add(1, Ordering::Release);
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
            finished_bumped: Cell::new(false),
            max_event_seq: Cell::new(0),
        };
        let out = f(&ctx)?;
        let finished = ctx.finished_bumped.get();
        let max_seq = ctx.max_event_seq.get();
        tx.commit()?;
        state.last_data_version = new_dv;
        if finished {
            self.finished_jobs_version.fetch_add(1, Ordering::Release);
        }
        if max_seq > 0 {
            self.latest_event_seq.fetch_max(max_seq, Ordering::Release);
        }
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
            finished_bumped: Cell::new(false),
            max_event_seq: Cell::new(0),
        };
        let out = f(&ctx)?;
        let finished = ctx.finished_bumped.get();
        let max_seq = ctx.max_event_seq.get();
        tx.commit()?;
        state.last_data_version = new_dv;
        if finished {
            self.finished_jobs_version.fetch_add(1, Ordering::Release);
        }
        if max_seq > 0 {
            self.latest_event_seq.fetch_max(max_seq, Ordering::Release);
        }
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
            finished_bumped: Cell::new(false),
            max_event_seq: Cell::new(0),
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
            finished_bumped: Cell::new(false),
            max_event_seq: Cell::new(0),
        };
        f(&ctx)
    }

    /// Run a read-only closure with direct access to a pooled SQLite reader
    /// connection, for sibling crates (`bella-cloud`) sharing this database.
    #[track_caller]
    pub fn with_read<T, E>(
        &self,
        f: impl FnOnce(&Connection) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<LedgerError>,
    {
        let conn = self.reader();
        f(&conn)
    }

    /// Compact a ledger SQLite file in place: coalesce uncompacted log chunks
    /// for finished attempts, switch legacy `auto_vacuum=NONE` databases to
    /// `INCREMENTAL`, run `VACUUM` to reclaim freelist pages, truncate the WAL,
    /// and refresh query planner statistics.
    ///
    /// Intended for offline or maintenance windows; does not modify controller
    /// epoch or fleet data.
    pub fn compact_file(path: impl AsRef<Path>) -> Result<CompactReport> {
        let path = path.as_ref();
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(30))?;
        conn.pragma_update(None, "cache_size", -65536i64)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        let read_stats = |conn: &Connection| -> Result<(u64, u64, i64)> {
            let pages: i64 = conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
            let page_size: i64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
            let freelist: i64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
            let auto_vac: i64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
            let bytes = u64::try_from(pages.max(0))
                .unwrap_or(0)
                .saturating_mul(u64::try_from(page_size.max(0)).unwrap_or(0));
            Ok((bytes, u64::try_from(freelist.max(0)).unwrap_or(0), auto_vac))
        };
        let (before_bytes, before_freelist_pages, _) = read_stats(&conn)?;

        let is_ledger_db = db::opt_row(
            &conn,
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_versions'",
            rusqlite::params![],
            |_| Ok(()),
        )?
        .is_some()
            && db::opt_row(
                &conn,
                "SELECT 1 FROM schema_versions WHERE component = ?1",
                rusqlite::params![schema::LEDGER],
                |_| Ok(()),
            )?
            .is_some();

        let log_stats = if is_ledger_db {
            {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                schema::migrate(&tx, schema::LEDGER, schema::MIGRATIONS)?;
                schema::backfill_storage(&tx)?;
                tx.commit()?;
            }
            let log_dir = path.parent().unwrap_or(Path::new("")).join("logs");
            logs::compact_all_finished_logs_offline(&mut conn, Some(log_dir.as_path()))?
        } else {
            logs::CompactionStats::default()
        };

        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.execute_batch("VACUUM;")?;
        let _ = conn.pragma_query_value(None, "wal_checkpoint(TRUNCATE)", |r| r.get::<_, i64>(0));
        let _ = conn.pragma_update(None, "optimize", "0x10002");
        let (after_bytes, after_freelist_pages, after_auto_vac) = read_stats(&conn)?;
        Ok(CompactReport {
            before_bytes,
            after_bytes,
            before_freelist_pages,
            after_freelist_pages,
            incremental_auto_vacuum: after_auto_vac == 2,
            logs_compacted_attempts: log_stats.attempts,
            log_chunks_removed: log_stats.chunks_removed,
        })
    }

    /// Configure SQLite's `PRAGMA wal_autocheckpoint` threshold on the writer
    /// connection. Setting `0` disables synchronous checkpoints during commits
    /// when a background task drives [`Ledger::checkpoint_passive`] on the
    /// dedicated checkpointer connection.
    pub fn set_wal_autocheckpoint(&self, pages: i64) -> Result<()> {
        let state = self.lock_writer();
        state
            .conn
            .pragma_update(None, "wal_autocheckpoint", pages.max(0))?;
        Ok(())
    }

    /// Run a non-blocking `PASSIVE` WAL checkpoint on the dedicated checkpointer
    /// connection without taking the SQLite writer mutex. Returns
    /// `(wal_pages, checkpointed_pages)`.
    pub fn checkpoint_passive(&self) -> Result<(u64, u64)> {
        let Some(checkpointer) = &self.checkpointer else {
            return Ok((0, 0));
        };
        let conn = checkpointer.lock().unwrap_or_else(PoisonError::into_inner);
        let (_busy, log, checkpointed): (i64, i64, i64) =
            conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        Ok((
            u64::try_from(log.max(0)).unwrap_or(0),
            u64::try_from(checkpointed.max(0)).unwrap_or(0),
        ))
    }

    /// Flush trailing WAL frames and truncate the WAL file back to zero bytes
    /// under a bounded `busy_timeout`.
    ///
    /// First runs a non-blocking `PASSIVE` checkpoint on the dedicated
    /// checkpointer connection (off the writer mutex) so bulk dirty-page I/O
    /// never blocks concurrent writes, then briefly locks the writer connection
    /// with `busy_timeout` to copy any frames written during the passive pass
    /// and truncate the WAL. Returns `(busy, wal_pages, checkpointed_pages)`.
    pub fn checkpoint_truncate_bounded(&self, busy_timeout: Duration) -> Result<(bool, u64, u64)> {
        if self.checkpointer.is_none() {
            return Ok((false, 0, 0));
        }
        // Drain as much of the WAL as possible off the writer mutex first so
        // the writer-locked TRUNCATE only touches the handful of frames
        // committed during this pass.
        let _ = self.checkpoint_passive();

        let state = self.lock_writer();
        let _restore = BusyTimeoutGuard::set(&state.conn, busy_timeout, WRITER_BUSY_TIMEOUT)?;
        let (busy, log, checkpointed): (i64, i64, i64) =
            state
                .conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
        Ok((
            busy != 0,
            u64::try_from(log.max(0)).unwrap_or(0),
            u64::try_from(checkpointed.max(0)).unwrap_or(0),
        ))
    }

    /// Periodic database housekeeping: prune expired pairing codes, stale
    /// failure history beyond retention, old events, old finished logs, old
    /// artifacts, coalesce log chunks for finished attempts, and reclaim freed
    /// pages via incremental vacuum + `PRAGMA optimize`.
    pub fn maintenance(&self, retention: RetentionPolicy) -> Result<MaintenanceReport> {
        let now = self.clock.now();
        let mut report = MaintenanceReport::default();
        let cutoff = |d: Duration| {
            crate::db::clamp_int(
                now.0
                    .saturating_sub(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            )
        };
        let pairing_before = cutoff(retention.pairing_codes);
        let events_before = cutoff(retention.events);
        let logs_before = cutoff(retention.finished_logs);
        let failures_before = cutoff(retention.failures);
        let artifacts_before = cutoff(retention.artifacts);
        let artifact_min_age_before = cutoff(retention.artifact_min_age);
        let compact_before = cutoff(LOG_COMPACTION_GRACE);

        // Pre-select candidate IDs on a pooled read-only connection so full
        // table/index scans (`events`, `attempts`) never hold the writer mutex.
        let (
            has_expired_pairing,
            old_events,
            old_failures,
            old_attempts,
            old_artifact_jobs,
            budget_artifact_jobs,
        ) = self.read(|c| {
            let has_pairing = db::opt_row(
                c.conn,
                "SELECT 1 FROM pairing_codes
                     WHERE (consumed_at IS NOT NULL AND consumed_at < ?1)
                        OR expires_at < ?1
                     LIMIT 1",
                rusqlite::params![pairing_before],
                |_| Ok(()),
            )?
            .is_some();

            let old_events = db::all_rows(
                c.conn,
                "SELECT seq FROM events
                     WHERE at < ?1 AND seq < COALESCE((SELECT MAX(seq) FROM events), 0)
                     LIMIT 10000",
                rusqlite::params![events_before],
                |r| Ok(r.get::<_, i64>(0)?),
            )?;

            let old_failures = db::all_rows(
                c.conn,
                "SELECT f.job_id FROM job_failures f
                     WHERE f.finished_at < ?1
                       AND NOT EXISTS (SELECT 1 FROM failure_notes n WHERE n.job_id = f.job_id)
                     LIMIT 500",
                rusqlite::params![failures_before],
                |r| db::text(r, 0),
            )?;

            // Cap at 50 attempts per pass so deleting historical `log_chunks`
            // stays well under the slow-lock threshold. `attempts_unpruned_logs`
            // seeks directly to released attempts older than the retention cutoff
            // (`released_at <= j.updated_at` for every released attempt).
            let old_attempts = db::all_rows(
                c.conn,
                "SELECT a.id, a.job_id FROM attempts a
                     CROSS JOIN jobs j ON j.id = a.job_id
                     WHERE a.held = 0
                       AND a.logs_pruned = 0
                       AND a.released_at < ?1
                       AND j.phase = 'finished'
                       AND j.updated_at < ?1
                     LIMIT 50",
                rusqlite::params![logs_before],
                |r| Ok((db::text(r, 0)?, db::text(r, 1)?)),
            )?;

            let old_artifact_rows = db::all_rows(
                c.conn,
                "SELECT a.job_id, COALESCE(SUM(a.size), 0) FROM artifacts a
                     JOIN jobs j ON j.id = a.job_id
                     WHERE a.created_at < ?1
                       AND j.phase = 'finished'
                       AND NOT EXISTS (
                           SELECT 1 FROM attempts att
                           WHERE att.job_id = j.id AND att.held = 1
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM build_inputs bi
                           WHERE bi.producer = j.id AND bi.resolved = 0
                       )
                     GROUP BY a.job_id
                     LIMIT 250",
                rusqlite::params![artifacts_before],
                |r| Ok((db::text(r, 0)?, r.get::<_, i64>(1)?.max(0) as u64)),
            )?;
            let mut old_artifact_jobs = Vec::with_capacity(old_artifact_rows.len());
            let mut old_artifact_bytes = 0u64;
            for (job_id, bytes) in old_artifact_rows {
                old_artifact_jobs.push(job_id);
                old_artifact_bytes = old_artifact_bytes.saturating_add(bytes);
            }

            let mut budget_artifact_jobs = Vec::new();
            if let Some(max_bytes) = retention.max_artifact_bytes {
                let total_bytes: u64 = c
                    .conn
                    .query_row(
                        "SELECT COALESCE(SUM(size), 0) FROM (
                                 SELECT digest, MAX(size) AS size FROM artifacts GROUP BY digest
                             )",
                        [],
                        |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
                    )
                    .map_err(LedgerError::Sqlite)?;
                let mut excess = total_bytes
                    .saturating_sub(max_bytes)
                    .saturating_sub(old_artifact_bytes);
                if excess > 0 {
                    let old_set: std::collections::HashSet<&str> =
                        old_artifact_jobs.iter().map(String::as_str).collect();
                    let candidates = db::all_rows(
                        c.conn,
                        "SELECT a.job_id, COALESCE(SUM(a.size), 0)
                             FROM artifacts a
                             JOIN jobs j ON j.id = a.job_id
                             WHERE j.phase = 'finished'
                               AND NOT EXISTS (
                                   SELECT 1 FROM attempts att
                                   WHERE att.job_id = j.id AND att.held = 1
                               )
                               AND NOT EXISTS (
                                   SELECT 1 FROM build_inputs bi
                                   WHERE bi.producer = j.id AND bi.resolved = 0
                               )
                             GROUP BY a.job_id
                             HAVING MAX(a.created_at) < ?1
                             ORDER BY MIN(a.created_at) ASC, a.job_id ASC
                             LIMIT 250",
                        rusqlite::params![artifact_min_age_before],
                        |r| Ok((db::text(r, 0)?, r.get::<_, i64>(1)?.max(0) as u64)),
                    )?;
                    for (job_id, bytes) in candidates {
                        if old_set.contains(job_id.as_str()) {
                            continue;
                        }
                        budget_artifact_jobs.push(job_id);
                        if bytes >= excess {
                            break;
                        }
                        excess -= bytes;
                    }
                }
            }

            Ok((
                has_pairing,
                old_events,
                old_failures,
                old_attempts,
                old_artifact_jobs,
                budget_artifact_jobs,
            ))
        })?;

        let log_dir = self.log_dir.clone();
        let mut removed_attempts: Vec<String> = Vec::new();
        let has_deletes = has_expired_pairing
            || !old_events.is_empty()
            || !old_failures.is_empty()
            || !old_attempts.is_empty()
            || !old_artifact_jobs.is_empty()
            || !budget_artifact_jobs.is_empty();

        if has_deletes {
            self.write_relaxed(|c| {
                if has_expired_pairing {
                    report.pairing_codes_pruned = db::exec(
                        c.conn,
                        "DELETE FROM pairing_codes
                         WHERE (consumed_at IS NOT NULL AND consumed_at < ?1)
                            OR expires_at < ?1",
                        rusqlite::params![pairing_before],
                    )? as u64;
                }

                // Keep the newest event row so `MAX(seq)` never regresses.
                if !old_events.is_empty() {
                    let seqs_json = db::to_json(&old_events)?;
                    report.events_pruned = db::exec(
                        c.conn,
                        "DELETE FROM events
                         WHERE seq IN (SELECT value FROM json_each(?1))
                           AND at < ?2
                           AND seq < COALESCE((SELECT MAX(seq) FROM events), 0)",
                        rusqlite::params![&seqs_json, events_before],
                    )? as u64;
                }

                // Prune failure history older than retention unless a failure_note was added meanwhile.
                if !old_failures.is_empty() {
                    let candidates_json = db::to_json(&old_failures)?;
                    let confirmed = db::all_rows(
                        c.conn,
                        "SELECT f.job_id FROM job_failures f
                         WHERE f.job_id IN (SELECT value FROM json_each(?1))
                           AND f.finished_at < ?2
                           AND NOT EXISTS (SELECT 1 FROM failure_notes n WHERE n.job_id = f.job_id)",
                        rusqlite::params![&candidates_json, failures_before],
                        |r| db::text(r, 0),
                    )?;
                    if !confirmed.is_empty() {
                        let ids_json = db::to_json(&confirmed)?;
                        db::exec(
                            c.conn,
                            "DELETE FROM job_error_signatures
                             WHERE job_id IN (SELECT value FROM json_each(?1))",
                            rusqlite::params![&ids_json],
                        )?;
                        report.failures_pruned = db::exec(
                            c.conn,
                            "DELETE FROM job_failures
                             WHERE job_id IN (SELECT value FROM json_each(?1))",
                            rusqlite::params![&ids_json],
                        )? as u64;
                    }
                }

                // Prune log chunks and streams for old finished attempts using
                // `job_id` + `attempt_id` so SQLite seeks `log_chunks_by_job_len`.
                if !old_attempts.is_empty() {
                    let candidate_ids: Vec<String> =
                        old_attempts.iter().map(|(aid, _)| aid.clone()).collect();
                    let cand_json = db::to_json(&candidate_ids)?;
                    let confirmed = db::all_rows(
                        c.conn,
                        "SELECT a.id, a.job_id FROM attempts a
                         JOIN jobs j ON j.id = a.job_id
                         WHERE a.id IN (SELECT value FROM json_each(?1))
                           AND a.held = 0
                           AND a.logs_pruned = 0
                           AND j.phase = 'finished'
                           AND j.updated_at < ?2",
                        rusqlite::params![&cand_json, logs_before],
                        |r| Ok((db::text(r, 0)?, db::text(r, 1)?)),
                    )?;
                    if !confirmed.is_empty() {
                        let attempt_ids: Vec<String> =
                            confirmed.iter().map(|(aid, _)| aid.clone()).collect();
                        let mut job_ids: Vec<String> =
                            confirmed.iter().map(|(_, jid)| jid.clone()).collect();
                        job_ids.sort();
                        job_ids.dedup();
                        let attempts_json = db::to_json(&attempt_ids)?;
                        let jobs_json = db::to_json(&job_ids)?;
                        report.log_chunks_pruned = db::exec(
                            c.conn,
                            "DELETE FROM log_chunks
                             WHERE job_id IN (SELECT value FROM json_each(?1))
                               AND attempt_id IN (SELECT value FROM json_each(?2))",
                            rusqlite::params![&jobs_json, &attempts_json],
                        )? as u64;
                        db::exec(
                            c.conn,
                            "DELETE FROM log_streams
                             WHERE attempt_id IN (SELECT value FROM json_each(?1))",
                            rusqlite::params![&attempts_json],
                        )?;
                        db::exec(
                            c.conn,
                            "UPDATE attempts SET logs_compacted = 1, logs_pruned = 1
                             WHERE id IN (SELECT value FROM json_each(?1))",
                            rusqlite::params![&attempts_json],
                        )?;
                        removed_attempts = attempt_ids;
                    }
                }

                // Prune expired or over-budget artifacts of finished, released jobs
                // that no unresolved distributed build consumer still depends on,
                // and clear `result_cache_key` so cached result reuse never points
                // at a pruned artifact.
                if !old_artifact_jobs.is_empty() || !budget_artifact_jobs.is_empty() {
                    let mut confirmed = Vec::new();
                    if !old_artifact_jobs.is_empty() {
                        let cand_json = db::to_json(&old_artifact_jobs)?;
                        confirmed.extend(db::all_rows(
                            c.conn,
                            "SELECT j.id FROM jobs j
                             WHERE j.id IN (SELECT value FROM json_each(?1))
                               AND j.phase = 'finished'
                               AND EXISTS (
                                   SELECT 1 FROM artifacts a
                                   WHERE a.job_id = j.id AND a.created_at < ?2
                               )
                               AND NOT EXISTS (
                                   SELECT 1 FROM attempts att
                                   WHERE att.job_id = j.id AND att.held = 1
                               )
                               AND NOT EXISTS (
                                   SELECT 1 FROM build_inputs bi
                                   WHERE bi.producer = j.id AND bi.resolved = 0
                               )",
                            rusqlite::params![&cand_json, artifacts_before],
                            |r| db::text(r, 0),
                        )?);
                    }
                    if !budget_artifact_jobs.is_empty() {
                        let cand_json = db::to_json(&budget_artifact_jobs)?;
                        confirmed.extend(db::all_rows(
                            c.conn,
                            "SELECT j.id FROM jobs j
                             WHERE j.id IN (SELECT value FROM json_each(?1))
                               AND j.phase = 'finished'
                               AND EXISTS (
                                   SELECT 1 FROM artifacts a
                                   WHERE a.job_id = j.id
                               )
                               AND NOT EXISTS (
                                   SELECT 1 FROM artifacts a
                                   WHERE a.job_id = j.id AND a.created_at >= ?2
                               )
                               AND NOT EXISTS (
                                   SELECT 1 FROM attempts att
                                   WHERE att.job_id = j.id AND att.held = 1
                               )
                               AND NOT EXISTS (
                                   SELECT 1 FROM build_inputs bi
                                   WHERE bi.producer = j.id AND bi.resolved = 0
                               )",
                            rusqlite::params![&cand_json, artifact_min_age_before],
                            |r| db::text(r, 0),
                        )?);
                    }
                    confirmed.sort();
                    confirmed.dedup();
                    if !confirmed.is_empty() {
                        let jobs_json = db::to_json(&confirmed)?;
                        db::exec(
                            c.conn,
                            "UPDATE jobs SET result_cache_key = NULL
                             WHERE id IN (SELECT value FROM json_each(?1))
                               AND result_cache_key IS NOT NULL",
                            rusqlite::params![&jobs_json],
                        )?;
                        report.artifacts_pruned = db::exec(
                            c.conn,
                            "DELETE FROM artifacts
                             WHERE job_id IN (SELECT value FROM json_each(?1))",
                            rusqlite::params![&jobs_json],
                        )? as u64;
                    }
                }
                Ok(())
            })?;
        }

        if !removed_attempts.is_empty() {
            {
                let mut pool = self
                    .log_files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for aid in &removed_attempts {
                    pool.evict(aid);
                }
            }
            if let Some(dir) = log_dir {
                for aid in &removed_attempts {
                    logs::remove_log_files(&dir, aid);
                }
            }
        }

        // Incrementally compact finished attempts past the grace window so
        // active tailing cursors are not disrupted.
        let compacted =
            logs::compact_finished_logs(self, compact_before, logs::MAINTENANCE_COMPACT_BATCH)?;
        report.attempts_compacted = compacted.attempts;
        report.log_chunks_compacted = compacted.chunks_removed;

        // Reclaim freed pages incrementally under relaxed sync.
        // `PRAGMA incremental_vacuum(N)` returns one row per freed page, so
        // `pragma` (not `pragma_update`) must be used to drain all rows and
        // actually truncate the file. Capped at 512 pages per pass so each
        // writer lock hold stays well below the slow-lock threshold; planner
        // stats are refreshed once per GC cycle via `Ledger::optimize`.
        {
            let mut state = self.lock_writer();
            let _ = Self::ensure_sync(&mut state, false);
            let auto_vacuum: i64 = state
                .conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .unwrap_or(0);
            if auto_vacuum == 2 {
                let before_pages: i64 = state
                    .conn
                    .pragma_query_value(None, "page_count", |r| r.get(0))
                    .unwrap_or(0);
                let freelist: i64 = state
                    .conn
                    .pragma_query_value(None, "freelist_count", |r| r.get(0))
                    .unwrap_or(0);
                if freelist > 0 {
                    let pages = freelist.min(512);
                    if let Err(error) = state
                        .conn
                        .pragma(None, "incremental_vacuum", pages, |_| Ok(()))
                    {
                        tracing::warn!(%error, pages, "ledger incremental vacuum failed");
                    }
                    let after_pages: i64 = state
                        .conn
                        .pragma_query_value(None, "page_count", |r| r.get(0))
                        .unwrap_or(before_pages);
                    report.pages_reclaimed =
                        u64::try_from(before_pages.saturating_sub(after_pages)).unwrap_or(0);
                }
            }
        }
        Ok(report)
    }

    /// Refresh SQLite query planner statistics (`PRAGMA optimize=0x10002`)
    /// under relaxed sync. Called once per maintenance cycle rather than on
    /// every incremental catch-up pass.
    pub fn optimize(&self) {
        let mut state = self.lock_writer();
        let _ = Self::ensure_sync(&mut state, false);
        if let Err(error) = state.conn.pragma_update(None, "optimize", "0x10002") {
            tracing::debug!(%error, "ledger pragma optimize failed");
        }
    }
}

/// Grace window before live maintenance compacts a newly finished attempt's
/// log chunks, avoiding disruption to active tailing cursors.
const LOG_COMPACTION_GRACE: Duration = Duration::from_secs(15 * 60);

/// Default byte ceiling across deduplicated retained artifact digests (`100 GiB`).
pub const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 100 * 1024 * 1024 * 1024;
/// Default minimum age before finished job artifacts are eligible for
/// byte-budget pruning (`2 hours`), protecting outputs while callers fetch them.
pub const DEFAULT_ARTIFACT_MIN_AGE: Duration = Duration::from_secs(2 * 3600);

/// Retention windows and byte budgets used by [`Ledger::maintenance`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub pairing_codes: Duration,
    pub events: Duration,
    pub finished_logs: Duration,
    pub failures: Duration,
    pub artifacts: Duration,
    /// Optional byte ceiling across distinct retained artifact digests. When
    /// exceeded, the oldest finished, released, unconsumed artifact-owning jobs
    /// past `artifact_min_age` are pruned until retained bytes fall within
    /// budget. `None` disables byte-budget pruning.
    pub max_artifact_bytes: Option<u64>,
    /// Minimum age before a finished job's artifacts may be pruned solely to
    /// satisfy `max_artifact_bytes`. Time-based `artifacts` expiry still
    /// applies independently.
    pub artifact_min_age: Duration,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            pairing_codes: Duration::from_secs(24 * 3600),
            events: Duration::from_secs(7 * 24 * 3600),
            finished_logs: Duration::from_secs(7 * 24 * 3600),
            failures: Duration::from_secs(14 * 24 * 3600),
            artifacts: Duration::from_secs(7 * 24 * 3600),
            max_artifact_bytes: Some(DEFAULT_MAX_ARTIFACT_BYTES),
            artifact_min_age: DEFAULT_ARTIFACT_MIN_AGE,
        }
    }
}

/// Summary of rows removed or compacted by [`Ledger::maintenance`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub pairing_codes_pruned: u64,
    pub events_pruned: u64,
    pub failures_pruned: u64,
    pub log_chunks_pruned: u64,
    pub artifacts_pruned: u64,
    pub pages_reclaimed: u64,
    /// Number of finished attempts whose `log_chunks` were coalesced.
    pub attempts_compacted: u64,
    /// Net number of `log_chunks` rows eliminated by coalescing finished attempts.
    pub log_chunks_compacted: u64,
}

impl MaintenanceReport {
    /// Total rows removed across all tables in one maintenance pass.
    pub fn total_pruned(&self) -> u64 {
        self.pairing_codes_pruned
            + self.events_pruned
            + self.failures_pruned
            + self.log_chunks_pruned
            + self.artifacts_pruned
    }
}

/// Summary of space reclaimed by [`Ledger::compact_file`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactReport {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub before_freelist_pages: u64,
    pub after_freelist_pages: u64,
    pub incremental_auto_vacuum: bool,
    /// Number of finished attempts whose `log_chunks` were coalesced.
    pub logs_compacted_attempts: u64,
    /// Net number of `log_chunks` rows eliminated by coalescing finished attempts.
    pub log_chunks_removed: u64,
}

/// Default busy timeout for the writer connection.
const WRITER_BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// Restores a connection's `busy_timeout` on drop, even if a pragma returns an
/// error or unwinds.
struct BusyTimeoutGuard<'a> {
    conn: &'a Connection,
    restore: Duration,
}

impl<'a> BusyTimeoutGuard<'a> {
    fn set(conn: &'a Connection, temporary: Duration, restore: Duration) -> Result<Self> {
        conn.busy_timeout(temporary)?;
        Ok(Self { conn, restore })
    }
}

impl Drop for BusyTimeoutGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.busy_timeout(self.restore);
    }
}

/// Read-only connections next to the writing one.
const READERS: usize = 8;

/// Open a dedicated connection used only for non-blocking `PRAGMA wal_checkpoint(PASSIVE)`.
fn open_checkpointer(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "cache_size", -512i64)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "journal_size_limit", 67_108_864i64)?;
    Ok(conn)
}

/// Open a read-only connection to the ledger at `path`.
fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.set_prepared_statement_cache_capacity(256);
    conn.pragma_update(None, "query_only", "ON")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // 16 MiB private cache per reader; shared mmap + OS page cache serves
    // clean pages across all connections.
    conn.pragma_update(None, "cache_size", -16384i64)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "mmap_size", 268_435_456i64)?;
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
