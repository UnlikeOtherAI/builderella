//! The journal handle: opening, transactions and the reserve file.

use crate::attempt::{AttemptRecord, HoldOutcome, RevokeOutcome, StartDecision};
use crate::error::{JournalError, Result};
use crate::logs::{LogCursor, LogOffsets};
use crate::recovery::{ExpireReport, RecoveredAttempt};
use crate::reserve::{RESERVE_BYTES, ReserveFile};
use crate::schema::{self, Upgrade};
use crate::tx::{Enrollment, JournalTx};
use bella_core::job::Outcome;
use bella_core::machine::{LocalControl, MachinePolicy};
use bella_core::protocol::{
    AttemptEvent, AttemptEventMsg, AttemptRef, AttemptReport, CommandResult, ExecutionAuthority,
    LocalAttemptState, LogStream, Offer, ReleaseProof, ScopeIdentity, StepState, UsageSummary,
};
use bella_core::resources::ResourceVector;
use bella_core::{AttemptId, BootId, Clock, CommandId, UnixMillis};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::cell::RefCell;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

/// How long a transaction waits for another process (the CLI setting
/// pause or drain, say) to finish its own.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

struct Inner {
    conn: Connection,
    /// The boot established by `recover` in this process.
    boot: Option<BootId>,
}

/// The worker's recovery journal.
///
/// One SQLite database in WAL mode with `synchronous=FULL`: when an
/// operation returns `Ok`, what it recorded survives a crash or a power
/// cut. The handle is `Send + Sync`; operations run one at a time behind a
/// mutex and block on disk, so call them from a blocking thread.
///
/// Each method here runs the [`JournalTx`] operation of the same name in a
/// transaction of its own. [`with_transaction`](Journal::with_transaction)
/// runs several as one.
pub struct Journal {
    inner: Mutex<Inner>,
    /// Dedicated read-only WAL connection for file-backed journals so periodic
    /// reads (`reports`, `has_expirable`, `held_resources`, `local_control`)
    /// never queue behind `synchronous=FULL` fsyncs on the writer connection.
    reader: Option<Mutex<Connection>>,
    /// Mirror of `Inner::boot` readable without taking the writer lock.
    boot_cache: RwLock<Option<BootId>>,
    clock: Arc<dyn Clock>,
    path: Option<PathBuf>,
    reserve: Option<ReserveFile>,
}

impl fmt::Debug for Journal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Journal")
            .field("path", &self.path)
            .field("reserve", &self.reserve)
            .finish_non_exhaustive()
    }
}

/// Sibling path used to preserve a pre-migration snapshot of schema `version`.
fn migration_backup_path(path: &Path, version: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".v{version}.bak"));
    PathBuf::from(name)
}

/// Writes a self-contained SQLite copy before applying a schema upgrade so
/// rolling back to the previous worker executable remains possible if the new
/// binary cannot reconnect (for example under macOS Local Network privacy).
/// Best-effort: a full disk or read-only directory must never block recovery.
fn backup_before_migration(conn: &Connection, path: &Path, from_version: u32) {
    let backup = migration_backup_path(path, from_version);
    if backup.exists() {
        return;
    }
    let mut tmp = backup.as_os_str().to_os_string();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let Some(tmp_str) = tmp.to_str() else {
        return;
    };
    if conn.execute("VACUUM INTO ?1", [tmp_str]).is_ok() {
        if std::fs::rename(&tmp, &backup).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Verifies, configures and migrates a freshly opened connection.
///
/// The database is inspected before anything is written to it, so a file
/// that is not a journal, or one from a newer build, is left exactly as it
/// was, journal mode included.
fn prepare(conn: &mut Connection, path: Option<&Path>, upgrade: Upgrade) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(JournalError::sqlite)?;
    conn.set_prepared_statement_cache_capacity(32);
    let found = schema::inspect(conn, upgrade)?;
    if let Some(db_path) = path {
        if upgrade == Upgrade::Apply && found > 0 && found < schema::SCHEMA_VERSION {
            backup_before_migration(conn, db_path, found);
        }
        let page_count: i64 = conn
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .unwrap_or(1);
        if page_count == 0 {
            let _ = conn.pragma_update(None, "auto_vacuum", "INCREMENTAL");
        }
    }
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(JournalError::sqlite)?;
    if path.is_some() && !mode.eq_ignore_ascii_case("wal") {
        return Err(JournalError::WalUnavailable(mode));
    }
    conn.execute_batch(
        "PRAGMA synchronous = FULL; \
         PRAGMA foreign_keys = ON; \
         PRAGMA cache_size = -512; \
         PRAGMA temp_store = MEMORY; \
         PRAGMA journal_size_limit = 4194304;",
    )
    .map_err(JournalError::sqlite)?;
    schema::migrate(conn, upgrade)?;
    let _ = conn.execute_batch("PRAGMA optimize;");
    Ok(())
}

fn open_reader(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(JournalError::sqlite)?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(JournalError::sqlite)?;
    conn.set_prepared_statement_cache_capacity(32);
    conn.execute_batch(
        "PRAGMA query_only = ON; \
         PRAGMA foreign_keys = ON; \
         PRAGMA cache_size = -256; \
         PRAGMA temp_store = MEMORY;",
    )
    .map_err(JournalError::sqlite)?;
    Ok(conn)
}

impl Journal {
    /// Opens the journal at `path`, creating or migrating it as needed.
    ///
    /// This is how the worker daemon opens its journal. It refuses a
    /// database written by a newer build (`SchemaTooNew`) and one that is
    /// not a journal (`NotAJournal`), and it makes sure the reserve file
    /// next to the database exists; see [`ReserveFile`]. A reserve that
    /// cannot be written, because the disk is already full, does not fail
    /// the open: recovery matters more. Check
    /// [`reserve_present`](Journal::reserve_present) afterwards.
    ///
    /// `clock` supplies wall-clock time for timestamps and for every
    /// expiry decision.
    pub fn open(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> Result<Self> {
        let path = path.as_ref();
        let mut conn = Connection::open(path).map_err(JournalError::sqlite)?;
        prepare(&mut conn, Some(path), Upgrade::Apply)?;
        let reserve = ReserveFile::beside(path, RESERVE_BYTES);
        // A full disk must not keep the worker from recovering; the caller
        // sees the missing reserve through `reserve_present`.
        let _ = reserve.ensure();
        let reader = open_reader(path)?;
        Ok(Self::assemble(
            conn,
            Some(reader),
            clock,
            Some(path.to_owned()),
            Some(reserve),
        ))
    }

    /// Opens a journal that another process owns, without creating,
    /// migrating or reserving anything.
    ///
    /// For short-lived tools next to a running worker, such as the command
    /// that sets pause or drain: their change is picked up by the worker
    /// the next time it reads [`local_control`](Journal::local_control).
    /// The database must exist and be at exactly this build's schema
    /// version (`SchemaTooOld` / `SchemaTooNew` otherwise), and the reserve
    /// file is left as the worker has it, so a tool can never take back
    /// space the worker released on a full disk.
    pub fn open_existing(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> Result<Self> {
        Self::open_present(path.as_ref(), clock, Upgrade::Refuse)
    }

    /// Open the daemon's existing journal for its initial enrollment lookup.
    /// Apply pending migrations before reading it, without creating a file
    /// when the worker has never enrolled. Tools must use `open_existing`.
    pub fn open_for_startup(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> Result<Self> {
        Self::open_present(path.as_ref(), clock, Upgrade::Apply)
    }

    fn open_present(path: &Path, clock: Arc<dyn Clock>, upgrade: Upgrade) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(path, flags).map_err(JournalError::sqlite)?;
        prepare(&mut conn, Some(path), upgrade)?;
        let reader = open_reader(path)?;
        Ok(Self::assemble(
            conn,
            Some(reader),
            clock,
            Some(path.to_owned()),
            None,
        ))
    }

    /// A journal that lives in memory and is gone when dropped. It has no
    /// reserve file. For tests and dry runs.
    pub fn open_in_memory(clock: Arc<dyn Clock>) -> Result<Self> {
        let mut conn = Connection::open_in_memory().map_err(JournalError::sqlite)?;
        prepare(&mut conn, None, Upgrade::Apply)?;
        Ok(Self::assemble(conn, None, clock, None, None))
    }

    fn assemble(
        conn: Connection,
        reader: Option<Connection>,
        clock: Arc<dyn Clock>,
        path: Option<PathBuf>,
        reserve: Option<ReserveFile>,
    ) -> Self {
        Self {
            inner: Mutex::new(Inner { conn, boot: None }),
            reader: reader.map(Mutex::new),
            boot_cache: RwLock::new(None),
            clock,
            path,
            reserve,
        }
    }

    /// The database file, or `None` for an in-memory journal.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic inside a transaction rolled it back when the transaction
        // was dropped, so the connection behind a poisoned lock is sound.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `work` in one transaction.
    ///
    /// Everything the closure does through the [`JournalTx`] commits
    /// together when it returns `Ok`, and none of it when it returns `Err`
    /// or panics. The transaction takes the write lock up front, so what
    /// the closure reads cannot change under it.
    ///
    /// A refusal from an operation leaves the transaction usable; a
    /// storage failure does not, and then the call fails with
    /// [`JournalError::Aborted`] even if the closure returned `Ok`.
    ///
    /// The closure must use the handle it is given. Calling back into this
    /// `Journal` from inside it deadlocks.
    pub fn with_transaction<T>(&self, work: impl FnOnce(&JournalTx<'_>) -> Result<T>) -> Result<T> {
        let mut inner = self.lock();
        let Inner { conn, boot } = &mut *inner;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(JournalError::sqlite)?;
        let tx = JournalTx {
            conn: &transaction,
            now: self.clock.now(),
            boot: RefCell::new(boot.clone()),
            failure: RefCell::new(None),
        };
        let outcome = work(&tx);
        let JournalTx {
            boot: established,
            failure,
            ..
        } = tx;
        let value = outcome?;
        if let Some(failure) = failure.into_inner() {
            return Err(JournalError::Aborted(failure));
        }
        transaction.commit().map_err(JournalError::sqlite)?;
        let next_boot = established.into_inner();
        if *boot != next_boot {
            *boot = next_boot.clone();
            *self
                .boot_cache
                .write()
                .unwrap_or_else(PoisonError::into_inner) = next_boot;
        }
        Ok(value)
    }

    fn current_boot(&self) -> Option<BootId> {
        self.boot_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Runs a read-only single-statement operation without starting a write
    /// transaction or waiting on writer fsyncs (for file-backed WAL journals).
    fn with_read_single<T>(&self, work: impl FnOnce(&JournalTx<'_>) -> Result<T>) -> Result<T> {
        if let Some(reader) = &self.reader {
            let conn = reader.lock().unwrap_or_else(PoisonError::into_inner);
            let tx = JournalTx {
                conn: &conn,
                now: self.clock.now(),
                boot: RefCell::new(self.current_boot()),
                failure: RefCell::new(None),
            };
            return work(&tx);
        }
        let inner = self.lock();
        let tx = JournalTx {
            conn: &inner.conn,
            now: self.clock.now(),
            boot: RefCell::new(inner.boot.clone()),
            failure: RefCell::new(None),
        };
        work(&tx)
    }

    /// Runs a multi-statement read-only operation in a deferred read snapshot.
    fn with_read_tx<T>(&self, work: impl FnOnce(&JournalTx<'_>) -> Result<T>) -> Result<T> {
        if let Some(reader) = &self.reader {
            let mut conn = reader.lock().unwrap_or_else(PoisonError::into_inner);
            let transaction = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(JournalError::sqlite)?;
            let tx = JournalTx {
                conn: &transaction,
                now: self.clock.now(),
                boot: RefCell::new(self.current_boot()),
                failure: RefCell::new(None),
            };
            return work(&tx);
        }
        let mut inner = self.lock();
        let Inner { conn, boot } = &mut *inner;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(JournalError::sqlite)?;
        let tx = JournalTx {
            conn: &transaction,
            now: self.clock.now(),
            boot: RefCell::new(boot.clone()),
            failure: RefCell::new(None),
        };
        work(&tx)
    }

    /// Runs [`JournalTx::expire`] without opening a write transaction when
    /// nothing is due to expire.
    pub fn expire(&self, now: UnixMillis) -> Result<ExpireReport> {
        if !self.with_read_single(|tx| tx.has_expirable(now))? {
            return Ok(ExpireReport::default());
        }
        self.with_transaction(|tx| tx.expire(now))
    }

    /// Runs [`JournalTx::prune`] without opening a write transaction when no
    /// expired command records exist.
    pub fn prune(&self, now: UnixMillis, keep: Duration) -> Result<usize> {
        if !self.with_read_single(|tx| tx.has_prunable_commands(now, keep))? {
            return Ok(0);
        }
        self.with_transaction(|tx| tx.prune(now, keep))
    }

    /// Runs [`JournalTx::garbage_collect`] without opening a write transaction
    /// when no released attempt is eligible for removal, and incrementally
    /// reclaims freed pages after deletions.
    pub fn garbage_collect(&self, now: UnixMillis, keep: Duration) -> Result<Vec<AttemptId>> {
        if !self.with_read_single(|tx| tx.has_garbage(now, keep))? {
            return Ok(Vec::new());
        }
        let removed = self.with_transaction(|tx| tx.garbage_collect(now, keep))?;
        if !removed.is_empty() && self.path.is_some() {
            let inner = self.lock();
            // `PRAGMA incremental_vacuum(N)` returns one row per freed page, so
            // `pragma` (not `pragma_update`) must be used to drain all rows.
            let _ = inner
                .conn
                .pragma(None, "incremental_vacuum", 32i64, |_| Ok(()));
        }
        Ok(removed)
    }

    /// Records multiple produced log offsets in one durable commit.
    pub fn record_log_produced_batch(
        &self,
        entries: &[(&AttemptId, &str, LogStream, u64)],
    ) -> Result<Vec<LogOffsets>> {
        self.with_transaction(|tx| tx.record_log_produced_batch(entries))
    }

    /// Records multiple controller log acknowledgements in one durable commit.
    pub fn ack_log_batch(
        &self,
        entries: &[(&AttemptId, &str, LogStream, u64)],
    ) -> Result<Vec<LogOffsets>> {
        self.with_transaction(|tx| tx.ack_log_batch(entries))
    }

    /// Ask SQLite to release unused page-cache memory back to the OS on both
    /// writer and reader connections. Safe to call whenever the worker is idle.
    pub fn shrink_memory(&self) {
        let inner = self.lock();
        let _ = inner.conn.execute_batch("PRAGMA shrink_memory;");
        drop(inner);
        if let Some(reader) = &self.reader {
            let conn = reader.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
    }

    /// The reserve file of this journal, or `None` when this handle does
    /// not manage one (in-memory, or opened with
    /// [`open_existing`](Journal::open_existing)).
    pub fn reserve(&self) -> Option<&ReserveFile> {
        self.reserve.as_ref()
    }

    /// Is the reserve on disk at its full size? `false` when this handle
    /// manages none.
    pub fn reserve_present(&self) -> bool {
        self.reserve.as_ref().is_some_and(ReserveFile::is_present)
    }

    /// Deletes the reserve file so the journal can keep writing on a full
    /// disk. Returns `true` when space was freed.
    ///
    /// Call it when a write fails with
    /// [`JournalError::is_disk_full`], then journal the stop, cleanup and
    /// release of the attempts that are filling the disk, and remove their
    /// workspaces. The freed room is for those records only; accept no new
    /// work until [`restore_reserve`](Journal::restore_reserve) succeeds.
    pub fn release_reserve(&self) -> Result<bool> {
        match &self.reserve {
            Some(reserve) => Ok(reserve.release()?),
            None => Ok(false),
        }
    }

    /// Writes the reserve file again once space is back. Returns `true`
    /// when it had to be written. Fails, leaving no partial file, while
    /// the disk is still too full.
    pub fn restore_reserve(&self) -> Result<bool> {
        match &self.reserve {
            Some(reserve) => Ok(reserve.ensure()?),
            None => Ok(false),
        }
    }
}

/// Generates the `Journal` methods that run one `JournalTx` operation in a
/// transaction of its own.
macro_rules! in_own_transaction {
    ($( fn $name:ident ( $( $arg:ident : $ty:ty ),* ) -> $ret:ty; )*) => {
        impl Journal {
            $(
                #[doc = concat!(
                    "Runs [`JournalTx::", stringify!($name),
                    "`] in a transaction of its own; see there for what it guarantees."
                )]
                pub fn $name(&self $(, $arg: $ty)*) -> Result<$ret> {
                    self.with_transaction(|tx| tx.$name($($arg),*))
                }
            )*
        }
    };
}

macro_rules! in_read_single {
    ($( fn $name:ident ( $( $arg:ident : $ty:ty ),* ) -> $ret:ty; )*) => {
        impl Journal {
            $(
                #[doc = concat!(
                    "Runs [`JournalTx::", stringify!($name),
                    "`] as a read-only query without acquiring a write transaction."
                )]
                pub fn $name(&self $(, $arg: $ty)*) -> Result<$ret> {
                    self.with_read_single(|tx| tx.$name($($arg),*))
                }
            )*
        }
    };
}

macro_rules! in_read_tx {
    ($( fn $name:ident ( $( $arg:ident : $ty:ty ),* ) -> $ret:ty; )*) => {
        impl Journal {
            $(
                #[doc = concat!(
                    "Runs [`JournalTx::", stringify!($name),
                    "`] in a read-only snapshot transaction."
                )]
                pub fn $name(&self $(, $arg: $ty)*) -> Result<$ret> {
                    self.with_read_tx(|tx| tx.$name($($arg),*))
                }
            )*
        }
    };
}

in_read_single! {
    fn policy() -> Option<MachinePolicy>;
    fn connection_generation() -> u64;
    fn known_epoch() -> u64;
    fn local_control() -> LocalControl;
    fn held_resources() -> ResourceVector;
    fn reports() -> Vec<AttemptReport>;
    fn command_result(command: &CommandId) -> Option<CommandResult>;
}

in_read_tx! {
    fn enrollment() -> Option<Enrollment>;
    fn attempt(attempt: &AttemptId) -> Option<AttemptRecord>;
    fn attempts() -> Vec<AttemptRecord>;
    fn active_attempts() -> Vec<AttemptRecord>;
    fn unacked_events(attempt: &AttemptId) -> Vec<AttemptEventMsg>;
    fn log_offsets(attempt: &AttemptId, step: &str, stream: LogStream) -> LogOffsets;
    fn log_cursors(attempt: &AttemptId) -> Vec<LogCursor>;
}

in_own_transaction! {
    fn set_enrollment(enrollment: &Enrollment) -> bool;
    fn set_controller_endpoint(controller_url: &str, fingerprint: &str) -> bool;
    fn set_policy(policy: &MachinePolicy) -> bool;
    fn next_connection_generation() -> u64;
    fn observe_epoch(epoch: u64) -> ();
    fn set_local_control(control: LocalControl) -> ();

    fn hold_offer(offer: &Offer) -> HoldOutcome;
    fn authorize_start(attempt: &AttemptRef, authority: ExecutionAuthority) -> StartDecision;
    fn revoke(attempt: &AttemptRef) -> RevokeOutcome;
    fn renew_authority(attempt: &AttemptRef, authority: ExecutionAuthority) -> ExecutionAuthority;
    fn request_cancel(attempt: &AttemptRef, reason: &str) -> bool;
    fn set_scope(attempt: &AttemptId, scope: &ScopeIdentity) -> ();
    fn set_workspace(attempt: &AttemptId, workspace: &str) -> ();
    fn set_state(attempt: &AttemptId, state: LocalAttemptState) -> ();
    fn set_step_state(attempt: &AttemptId, step: &str, state: StepState, exit_code: Option<i32>) -> ();
    fn record_outcome(attempt: &AttemptId, outcome: &Outcome, usage: &UsageSummary) -> bool;
    fn release(attempt: &AttemptRef, proof: ReleaseProof) -> AttemptEventMsg;

    fn append_event(attempt: &AttemptRef, event: AttemptEvent) -> AttemptEventMsg;
    fn ack_events(attempt: &AttemptId, through_seq: u64) -> ();
    fn record_command(command: &CommandId, result: &CommandResult) -> bool;

    fn record_log_produced(attempt: &AttemptId, step: &str, stream: LogStream, produced: u64) -> LogOffsets;
    fn ack_log(attempt: &AttemptId, step: &str, stream: LogStream, through_offset: u64) -> LogOffsets;
    fn mark_log_truncated(attempt: &AttemptId, step: &str, stream: LogStream) -> LogOffsets;

    fn recover(current_boot: &BootId) -> Vec<RecoveredAttempt>;
    fn forget_attempt(attempt: &AttemptId) -> ();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::ManualClock;

    fn clock() -> Arc<dyn Clock> {
        Arc::new(ManualClock::at(UnixMillis(1_700_000_000_000)))
    }

    fn pragma(journal: &Journal, name: &str) -> String {
        let inner = journal.lock();
        inner
            .conn
            .query_row(&format!("PRAGMA {name}"), [], |row| {
                row.get::<_, rusqlite::types::Value>(0)
            })
            .map(|value| match value {
                rusqlite::types::Value::Integer(n) => n.to_string(),
                rusqlite::types::Value::Text(text) => text,
                other => format!("{other:?}"),
            })
            .unwrap()
    }

    #[test]
    fn a_file_journal_is_wal_with_full_sync() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path().join("journal.db"), clock()).unwrap();
        assert_eq!(pragma(&journal, "journal_mode"), "wal");
        // 2 is FULL.
        assert_eq!(pragma(&journal, "synchronous"), "2");
        assert_eq!(pragma(&journal, "foreign_keys"), "1");
    }

    #[test]
    fn only_daemon_startup_migrates_an_existing_v1_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        assert!(Journal::open_for_startup(&path, clock()).is_err());
        assert!(!path.exists());
        let journal = Journal::open(&path, clock()).unwrap();
        let mut control = journal.local_control().unwrap();
        control.draining = true;
        journal.set_local_control(control).unwrap();
        drop(journal);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DROP INDEX attempts_gc; \
             DROP TABLE attempt_offers; \
             ALTER TABLE attempts DROP COLUMN authority_valid_until; \
             ALTER TABLE attempts DROP COLUMN authority_hard_deadline; \
             DROP INDEX attempts_active_state; \
             DROP INDEX attempts_reportable; \
             PRAGMA user_version=1;",
            )
            .unwrap();
        assert!(Journal::open_existing(&path, clock()).is_err());
        let owner = Journal::open_for_startup(&path, clock()).unwrap();
        assert!(owner.local_control().unwrap().draining);
        assert!(Journal::open_existing(&path, clock()).is_ok());
    }

    #[test]
    fn a_second_handle_keeps_full_sync_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let _owner = Journal::open(&path, clock()).unwrap();
        let tool = Journal::open_existing(&path, clock()).unwrap();
        assert_eq!(pragma(&tool, "journal_mode"), "wal");
        assert_eq!(pragma(&tool, "synchronous"), "2");
    }

    #[test]
    fn the_journal_can_be_shared_between_threads() {
        fn shareable<T: Send + Sync>() {}
        shareable::<Journal>();
    }

    #[test]
    fn a_panic_inside_a_transaction_rolls_back_and_leaves_the_journal_usable() {
        let journal = Arc::new(Journal::open_in_memory(clock()).unwrap());
        let inside = Arc::clone(&journal);
        let panicked = std::thread::spawn(move || {
            let _ = inside.with_transaction(|tx| -> Result<()> {
                tx.observe_epoch(9)?;
                panic!("interrupted mid-transaction")
            });
        })
        .join();
        assert!(panicked.is_err());
        assert_eq!(journal.known_epoch().unwrap(), 0);
        journal.observe_epoch(3).unwrap();
        assert_eq!(journal.known_epoch().unwrap(), 3);
    }

    #[test]
    fn an_ignored_storage_failure_still_aborts_the_transaction() {
        let journal = Journal::open_in_memory(clock()).unwrap();
        let result = journal.with_transaction(|tx| {
            tx.observe_epoch(4)?;
            // Swallow a storage failure, as a careless caller might.
            let _ = tx.exec("INSERT INTO no_such_table VALUES (1)", rusqlite::params![]);
            Ok(())
        });
        assert!(matches!(result, Err(JournalError::Aborted(_))));
        assert_eq!(journal.known_epoch().unwrap(), 0);
    }
}
