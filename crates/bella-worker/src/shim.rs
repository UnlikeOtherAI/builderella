//! Detached step shim and attempt resumability state.
//!
//! When the worker daemon launches a step through this shim, the shim sits
//! inside the attempt's containment scope (cgroup v2, Windows Job Object, or
//! Unix session) and owns the child's stdout/stderr pipes plus its `wait()`
//! exit status:
//!
//! * Output is written directly to append-only files under
//!   `<spool_dir>/<attempt>/shims/`, bounded by the attempt's remaining log
//!   allowance so a runaway process cannot fill the disk while the worker is
//!   restarting.
//! * The worker daemon tails those files into its normal segmented log spool.
//! * When the worker daemon restarts (graceful upgrade or crash), the shim and
//!   the running step continue untouched. Once the step exits, the shim writes
//!   its exact exit status atomically to `step-<name>.exit.json`.
//! * A lightweight deadline watchdog inside the shim checks `deadline.txt`
//!   (updated on authority renewals) and `hard_deadline_ms`, enforcing A17
//!   deadlines even if the worker never comes back.
//!
//! [`main`] runs before Tokio, SQLite, or TLS are initialized in `bella`, so
//! each shim stays pure stdlib (~1–2 MiB RSS, 0% idle CPU).

use crate::workspace_cache::SavedCacheLease;
use bella_contain::{DirectKiller, ExitInfo, ProcessSpec};
use bella_core::job::Outcome;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Internal hidden subcommand argument handled before CLI parsing / Tokio init.
pub const SHIM_ARG: &str = "__step-shim";

/// Current schema version of [`AttemptResumeState`].
pub(crate) const RESUME_STATE_VERSION: u32 = 1;

const PUMP_BUFFER_BYTES: usize = 16 * 1024;
const PIPE_DRAIN_LIMIT: Duration = Duration::from_secs(2);
const ACTIVITY_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const WATCHDOG_POLL: Duration = Duration::from_secs(1);
const WATCHDOG_GRACE: Duration = Duration::from_secs(2);

/// Specification passed to a detached step shim on disk.
///
/// The shim reads this file once on startup and removes it immediately so step
/// environment variables do not linger on disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ShimSpec {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
    pub exit_path: PathBuf,
    pub activity_path: PathBuf,
    pub deadline_path: Option<PathBuf>,
    pub max_log_bytes: u64,
    pub hard_deadline_ms: Option<u64>,
}

/// Exit summary written atomically by the shim after the managed child exits.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ShimExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_received: u64,
    pub stderr_received: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub finished_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_error: Option<String>,
    #[serde(default)]
    pub deadline_stopped: bool,
}

impl ShimExit {
    pub(crate) fn exit_info(&self) -> ExitInfo {
        ExitInfo {
            code: self.code,
            signal: self.signal,
        }
    }
}

/// Metadata persisted by the worker for one launched shimmed step so a
/// restarted worker can re-attach to its log files, exit file, and shim PID.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StepShimMeta {
    pub step: String,
    pub is_service: bool,
    pub shim_pid: u32,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
    pub exit_path: PathBuf,
    pub activity_path: PathBuf,
    pub started_at_ms: u64,
}

/// Attempt-level resumability metadata persisted under `<spool>/<attempt>/shims/attempt.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AttemptResumeState {
    pub version: u32,
    pub materialized: bool,
    pub started: bool,
    pub started_at_ms: u64,
    pub caches: Vec<SavedCacheLease>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cache_env: BTreeMap<String, PathBuf>,
    pub shared_caches: Option<(PathBuf, PathBuf)>,
    pub failure: Option<Outcome>,
}

pub(crate) fn shims_dir(attempt_spool_dir: &Path) -> PathBuf {
    attempt_spool_dir.join("shims")
}

pub(crate) fn attempt_state_path(attempt_spool_dir: &Path) -> PathBuf {
    shims_dir(attempt_spool_dir).join("attempt.json")
}

pub(crate) fn deadline_file_path(attempt_spool_dir: &Path) -> PathBuf {
    shims_dir(attempt_spool_dir).join("deadline.txt")
}

pub(crate) fn step_meta_path(attempt_spool_dir: &Path, step: &str) -> PathBuf {
    shims_dir(attempt_spool_dir).join(format!("step-{step}.meta.json"))
}

pub(crate) fn step_spec_path(attempt_spool_dir: &Path, step: &str) -> PathBuf {
    shims_dir(attempt_spool_dir).join(format!("step-{step}.spec.json"))
}

pub(crate) fn step_exit_path(attempt_spool_dir: &Path, step: &str) -> PathBuf {
    shims_dir(attempt_spool_dir).join(format!("step-{step}.exit.json"))
}

pub(crate) fn step_activity_path(attempt_spool_dir: &Path, step: &str) -> PathBuf {
    shims_dir(attempt_spool_dir).join(format!("step-{step}.activity"))
}

pub(crate) fn step_stdout_path(attempt_spool_dir: &Path, step: &str) -> PathBuf {
    shims_dir(attempt_spool_dir).join(format!("step-{step}.stdout.raw"))
}

pub(crate) fn step_stderr_path(attempt_spool_dir: &Path, step: &str) -> PathBuf {
    shims_dir(attempt_spool_dir).join(format!("step-{step}.stderr.raw"))
}

pub(crate) fn save_attempt_state(
    attempt_spool_dir: &Path,
    state: &AttemptResumeState,
) -> std::io::Result<()> {
    let dir = shims_dir(attempt_spool_dir);
    fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec(state)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    write_atomic(&attempt_state_path(attempt_spool_dir), &bytes, false)
}

pub(crate) fn load_attempt_state(attempt_spool_dir: &Path) -> Option<AttemptResumeState> {
    let bytes = fs::read(attempt_state_path(attempt_spool_dir)).ok()?;
    let state: AttemptResumeState = serde_json::from_slice(&bytes).ok()?;
    (state.version == RESUME_STATE_VERSION).then_some(state)
}

pub(crate) fn save_step_meta(attempt_spool_dir: &Path, meta: &StepShimMeta) -> std::io::Result<()> {
    let dir = shims_dir(attempt_spool_dir);
    fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec(meta)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    write_atomic(
        &step_meta_path(attempt_spool_dir, &meta.step),
        &bytes,
        false,
    )
}

pub(crate) fn load_step_meta(attempt_spool_dir: &Path, step: &str) -> Option<StepShimMeta> {
    let bytes = fs::read(step_meta_path(attempt_spool_dir, step)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn save_step_spec(
    attempt_spool_dir: &Path,
    step: &str,
    spec: &ShimSpec,
) -> std::io::Result<PathBuf> {
    let dir = shims_dir(attempt_spool_dir);
    fs::create_dir_all(&dir)?;
    let path = step_spec_path(attempt_spool_dir, step);
    let bytes = serde_json::to_vec(spec)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    write_atomic(&path, &bytes, true)?;
    Ok(path)
}

pub(crate) fn read_step_exit(exit_path: &Path) -> Option<ShimExit> {
    let bytes = fs::read(exit_path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Read `(stdout_received, stderr_received)` from the shim's activity file, if present.
pub(crate) fn read_activity(activity_path: &Path) -> Option<(u64, u64)> {
    let text = fs::read_to_string(activity_path).ok()?;
    let mut parts = text.split_whitespace();
    let stdout = parts.next()?.parse::<u64>().ok()?;
    let stderr = parts.next()?.parse::<u64>().ok()?;
    Some((stdout, stderr))
}

/// Atomically write the attempt's current `local_stop_deadline` (Unix ms) for
/// running shims to enforce if the worker daemon is unavailable.
pub(crate) fn write_deadline(attempt_spool_dir: &Path, deadline_ms: u64) {
    let dir = shims_dir(attempt_spool_dir);
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = write_atomic(
        &deadline_file_path(attempt_spool_dir),
        format!("{deadline_ms}\n").as_bytes(),
        false,
    );
}

fn read_deadline(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let _ = private;
    {
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
    }
    if let Err(error) = fs::rename(&tmp, path) {
        // On Windows `rename` can fail if destination already exists; remove
        // destination and retry once before propagating.
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);
            if fs::rename(&tmp, path).is_ok() {
                return Ok(());
            }
        }
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// Entry point for the detached step shim (`bella __step-shim <spec-path>`).
///
/// Uses only the Rust standard library and `bella-contain` so the shim stays
/// minimal in memory and startup latency.
pub fn main(args: &[OsString]) -> i32 {
    let Some(spec_path) = args.first().map(PathBuf::from) else {
        return 2;
    };
    let bytes = match fs::read(&spec_path) {
        Ok(bytes) => bytes,
        Err(_) => return 2,
    };
    let _ = fs::remove_file(&spec_path);
    let spec: ShimSpec = match serde_json::from_slice(&bytes) {
        Ok(spec) => spec,
        Err(_) => return 2,
    };

    bella_contain::ignore_termination_signals();

    let stdout_file = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(&spec.stdout_path)
    {
        Ok(file) => file,
        Err(error) => {
            write_spawn_error(
                &spec.exit_path,
                format!("could not open stdout log: {error}"),
            );
            return 0;
        }
    };
    let stderr_file = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(&spec.stderr_path)
    {
        Ok(file) => file,
        Err(error) => {
            write_spawn_error(
                &spec.exit_path,
                format!("could not open stderr log: {error}"),
            );
            return 0;
        }
    };

    let proc_spec = ProcessSpec {
        argv: spec.argv,
        cwd: spec.cwd,
        env: spec.env,
    };
    let mut spawned = match bella_contain::spawn_direct(&proc_spec) {
        Ok(spawned) => spawned,
        Err(error) => {
            write_spawn_error(&spec.exit_path, error.to_string());
            return 0;
        }
    };

    let remaining = Arc::new(AtomicU64::new(spec.max_log_bytes));
    let stdout_written = Arc::new(AtomicU64::new(0));
    let stderr_written = Arc::new(AtomicU64::new(0));
    let stdout_received = Arc::new(AtomicU64::new(0));
    let stderr_received = Arc::new(AtomicU64::new(0));
    let stdout_truncated = Arc::new(AtomicBool::new(false));
    let stderr_truncated = Arc::new(AtomicBool::new(false));
    let activity_last = Arc::new(Mutex::new(Instant::now() - ACTIVITY_FLUSH_INTERVAL));

    let out_done = spawn_file_pump(
        "shim-out",
        spawned.stdout,
        stdout_file,
        remaining.clone(),
        stdout_written.clone(),
        stdout_received.clone(),
        stdout_truncated.clone(),
        ActivitySink {
            path: spec.activity_path.clone(),
            stdout_received: stdout_received.clone(),
            stderr_received: stderr_received.clone(),
            last_flush: activity_last.clone(),
        },
    );
    let err_done = spawn_file_pump(
        "shim-err",
        spawned.stderr,
        stderr_file,
        remaining,
        stderr_written.clone(),
        stderr_received.clone(),
        stderr_truncated.clone(),
        ActivitySink {
            path: spec.activity_path.clone(),
            stdout_received: stdout_received.clone(),
            stderr_received: stderr_received.clone(),
            last_flush: activity_last,
        },
    );

    let done_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let deadline_stopped = Arc::new(AtomicBool::new(false));
    let watchdog = spawn_deadline_watchdog(
        spec.deadline_path,
        spec.hard_deadline_ms,
        spawned.killer.clone(),
        done_signal.clone(),
        deadline_stopped.clone(),
    );

    let exit = spawned.child.wait().unwrap_or(ExitInfo {
        code: None,
        signal: None,
    });
    spawned.killer.mark_exited();

    {
        let (done, cv) = &*done_signal;
        *done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_all();
    }
    if let Some(handle) = watchdog {
        let _ = handle.join();
    }

    let drain_deadline = Instant::now() + PIPE_DRAIN_LIMIT;
    wait_signal(&out_done, drain_deadline);
    wait_signal(&err_done, drain_deadline);

    let summary = ShimExit {
        code: exit.code,
        signal: exit.signal,
        stdout_bytes: stdout_written.load(Ordering::SeqCst),
        stderr_bytes: stderr_written.load(Ordering::SeqCst),
        stdout_received: stdout_received.load(Ordering::SeqCst),
        stderr_received: stderr_received.load(Ordering::SeqCst),
        stdout_truncated: stdout_truncated.load(Ordering::SeqCst),
        stderr_truncated: stderr_truncated.load(Ordering::SeqCst),
        finished_at_ms: now_unix_ms(),
        spawn_error: None,
        deadline_stopped: deadline_stopped.load(Ordering::SeqCst),
    };
    if let Ok(bytes) = serde_json::to_vec(&summary) {
        let _ = write_atomic(&spec.exit_path, &bytes, false);
    }
    0
}

fn write_spawn_error(exit_path: &Path, message: String) {
    let summary = ShimExit {
        code: None,
        signal: None,
        stdout_bytes: 0,
        stderr_bytes: 0,
        stdout_received: 0,
        stderr_received: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        finished_at_ms: now_unix_ms(),
        spawn_error: Some(message),
        deadline_stopped: false,
    };
    if let Ok(bytes) = serde_json::to_vec(&summary) {
        let _ = write_atomic(exit_path, &bytes, false);
    }
}

struct ActivitySink {
    path: PathBuf,
    stdout_received: Arc<AtomicU64>,
    stderr_received: Arc<AtomicU64>,
    last_flush: Arc<Mutex<Instant>>,
}

impl ActivitySink {
    fn maybe_flush(&self) {
        let now = Instant::now();
        {
            let mut last = self
                .last_flush
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if now.duration_since(*last) < ACTIVITY_FLUSH_INTERVAL {
                return;
            }
            *last = now;
        }
        let text = format!(
            "{} {}\n",
            self.stdout_received.load(Ordering::Relaxed),
            self.stderr_received.load(Ordering::Relaxed)
        );
        let _ = write_atomic(&self.path, text.as_bytes(), false);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_file_pump(
    name: &str,
    mut reader: Box<dyn Read + Send>,
    mut file: File,
    remaining: Arc<AtomicU64>,
    written: Arc<AtomicU64>,
    received: Arc<AtomicU64>,
    truncated: Arc<AtomicBool>,
    activity: ActivitySink,
) -> Arc<(Mutex<bool>, Condvar)> {
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let signal = done.clone();
    let spawned = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let mut buf = vec![0u8; PUMP_BUFFER_BYTES];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        received.fetch_add(n as u64, Ordering::Relaxed);
                        let take = reserve_budget(&remaining, n as u64) as usize;
                        if take > 0 && !truncated.load(Ordering::Relaxed) {
                            if file.write_all(&buf[..take]).is_ok() {
                                written.fetch_add(take as u64, Ordering::SeqCst);
                            } else {
                                truncated.store(true, Ordering::SeqCst);
                            }
                        }
                        if take < n {
                            truncated.store(true, Ordering::SeqCst);
                        }
                        activity.maybe_flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = file.flush();
            let (flag, cv) = &*signal;
            *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
            cv.notify_all();
        });
    if spawned.is_err() {
        let (flag, _) = &*done;
        *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }
    done
}

fn reserve_budget(remaining: &AtomicU64, want: u64) -> u64 {
    let mut current = remaining.load(Ordering::Relaxed);
    loop {
        if current == 0 {
            return 0;
        }
        let take = current.min(want);
        match remaining.compare_exchange_weak(
            current,
            current - take,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return take,
            Err(actual) => current = actual,
        }
    }
}

fn spawn_deadline_watchdog(
    deadline_path: Option<PathBuf>,
    hard_deadline_ms: Option<u64>,
    killer: DirectKiller,
    done_signal: Arc<(Mutex<bool>, Condvar)>,
    deadline_stopped: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    if deadline_path.is_none() && hard_deadline_ms.is_none() {
        return None;
    }
    std::thread::Builder::new()
        .name("shim-watchdog".to_string())
        .spawn(move || {
            let (done, cv) = &*done_signal;
            let mut finished = done.lock().unwrap_or_else(PoisonError::into_inner);
            while !*finished {
                let file_deadline = deadline_path.as_deref().and_then(read_deadline);
                let effective = match (file_deadline, hard_deadline_ms) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if let Some(deadline_ms) = effective
                    && now_unix_ms() >= deadline_ms
                {
                    deadline_stopped.store(true, Ordering::SeqCst);
                    drop(finished);
                    killer.terminate();
                    let (guard, _) = cv
                        .wait_timeout(
                            done.lock().unwrap_or_else(PoisonError::into_inner),
                            WATCHDOG_GRACE,
                        )
                        .unwrap_or_else(PoisonError::into_inner);
                    if !*guard {
                        drop(guard);
                        killer.kill();
                    }
                    return;
                }
                let (guard, _) = cv
                    .wait_timeout(finished, WATCHDOG_POLL)
                    .unwrap_or_else(PoisonError::into_inner);
                finished = guard;
            }
        })
        .ok()
}

fn wait_signal(signal: &(Mutex<bool>, Condvar), deadline: Instant) {
    let (flag, cv) = signal;
    let mut finished = flag.lock().unwrap_or_else(PoisonError::into_inner);
    while !*finished {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let (guard, _) = cv
            .wait_timeout(finished, deadline - now)
            .unwrap_or_else(PoisonError::into_inner);
        finished = guard;
    }
}
