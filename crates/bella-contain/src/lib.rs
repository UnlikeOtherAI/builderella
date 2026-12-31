//! Process containment adapters.
//!
//! One [`Scope`] owns every process of one attempt: build steps, services,
//! test runners and all their descendants. Limits apply to the scope as a
//! whole, and cleanup is only complete once the scope is verified empty.
//!
//! Adapters advertise only what they verified on this machine:
//!
//! | Adapter | Platform | CPU / memory | Process tree |
//! | --- | --- | --- | --- |
//! | [`linux`] cgroup v2 | Linux with a delegated cgroup | hard | hard |
//! | [`windows`] Job Object | Windows | hard | hard |
//! | [`pgroup`] process groups | macOS, Linux fallback | advisory | advisory |
//!
//! Resource containment is not a security sandbox. A job that can reach a
//! privileged container socket or create a service can escape any of these.

use bella_core::protocol::{ScopeIdentity, ScopeKind, UsageSummary};
use bella_core::resources::EnforcementReport;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(unix)]
pub mod pgroup;
#[cfg(windows)]
pub mod windows;

#[derive(Debug, thiserror::Error)]
pub enum ContainError {
    #[error("containment is unavailable: {0}")]
    Unavailable(String),
    #[error("failed to start `{program}`: {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("scope `{0}` still has live processes")]
    NotEmpty(String),
    #[error("{0} is not supported by this adapter")]
    Unsupported(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

/// Limits for a whole scope. `None` leaves a dimension unlimited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub cpu_milli: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub max_processes: Option<u32>,
    /// Run at background priority where the OS supports it.
    pub low_priority: bool,
}

/// One process to start inside a scope. Nothing is inherited from the
/// worker: the environment is exactly `env`, and stdin is closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSpec {
    /// Program and arguments. The worker resolves shell commands to an
    /// explicit interpreter before calling the adapter.
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: Option<i32>,
    /// Unix signal that ended the process, if any.
    pub signal: Option<i32>,
}

impl ExitInfo {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Handle to one process started with [`Scope::spawn`].
pub trait Child: Send {
    fn pid(&self) -> u32;
    fn try_wait(&mut self) -> std::io::Result<Option<ExitInfo>>;
    fn wait(&mut self) -> std::io::Result<ExitInfo>;
}

pub struct Spawned {
    pub child: Box<dyn Child>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
}

/// Limit violations observed in a scope so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimitHits {
    /// Times the memory limit stopped or killed a member.
    pub memory: u64,
    /// Times the process limit refused a new process.
    pub processes: u64,
}

/// Who is still alive in a scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Membership {
    /// Verified: no process belongs to the scope.
    Empty,
    Alive(u32),
    /// The adapter cannot tell. Treated as not empty.
    Unknown,
}

pub trait Scope: Send {
    /// Journal this before the first spawn so a restarted worker can
    /// re-adopt the scope. Its `detail` changes as processes are added.
    fn identity(&self) -> ScopeIdentity;

    /// Start a process inside the scope. The process is a member before it
    /// executes any of its own code, so no descendant can escape by racing.
    fn spawn(&mut self, spec: &ProcessSpec) -> Result<Spawned, ContainError>;

    /// Start a process inside the scope with null standard streams so the
    /// caller holds no open pipes to it (used for detached step shims that
    /// survive worker restarts).
    fn spawn_detached(&mut self, spec: &ProcessSpec) -> Result<Box<dyn Child>, ContainError> {
        Ok(self.spawn(spec)?.child)
    }

    /// Aggregate usage of every member, including exited ones where the OS
    /// accounts for them.
    fn usage(&self) -> Result<UsageSummary, ContainError>;

    fn members(&self) -> Result<Membership, ContainError>;

    /// Whether `pid` is currently a verified live member of this scope.
    fn contains_pid(&self, _pid: u32) -> Result<bool, ContainError> {
        Ok(self.members()? != Membership::Empty)
    }

    /// Limit violations so far, so a job killed by its memory limit is
    /// reported as resource exhaustion and not as an ordinary failure.
    /// `Ok(None)` when the adapter cannot observe them. Read it before
    /// [`Scope::destroy`].
    fn limit_hits(&self) -> Result<Option<LimitHits>, ContainError> {
        Ok(None)
    }

    /// Change limits on a live scope. `Unsupported` when the adapter cannot.
    fn set_limits(&mut self, limits: &Limits) -> Result<(), ContainError>;

    /// Hold every member where it is, until [`Scope::resume`]. It keeps its
    /// memory but uses no CPU and cannot grow. Do not spawn into a paused
    /// scope: the new process would not start. A scope can still be
    /// terminated and killed. `Unsupported` when the adapter cannot.
    fn pause(&mut self) -> Result<(), ContainError> {
        Err(ContainError::Unsupported("pausing"))
    }

    /// Let a paused scope go on. Does nothing to one that is not paused.
    fn resume(&mut self) -> Result<(), ContainError> {
        Ok(())
    }

    /// Ask every member to stop (SIGTERM, or the closest Windows
    /// equivalent), paused or not.
    fn terminate(&mut self) -> Result<(), ContainError>;

    /// Forcibly stop every member, including descendants.
    fn kill(&mut self) -> Result<(), ContainError>;

    /// Remove the scope. Fails with [`ContainError::NotEmpty`] while any
    /// member is alive. Returns how emptiness was established.
    fn destroy(self: Box<Self>) -> Result<String, ContainError>;
}

pub trait Containment: Send + Sync {
    fn kind(&self) -> ScopeKind;

    /// Short mechanism name: `cgroup-v2`, `job-object`, `process-group`.
    fn mechanism(&self) -> &'static str;

    /// What this adapter can enforce, as detected. `verified` is false.
    fn enforcement(&self) -> EnforcementReport;

    /// Commissioning check: create a scope, start a process that spawns
    /// descendants, exercise each limit, kill the tree and verify the scope
    /// is empty. Returns the report with `verified = true` and each
    /// dimension downgraded to what actually worked.
    fn self_test(&self) -> Result<EnforcementReport, ContainError>;

    /// Create an empty scope. `name` is unique per attempt and contains only
    /// `[a-z0-9_-]`.
    fn create(&self, name: &str, limits: &Limits) -> Result<Box<dyn Scope>, ContainError>;

    /// Re-attach to a scope journaled by an earlier worker process on the
    /// same boot. `Ok(None)` means the scope no longer exists.
    fn adopt(&self, identity: &ScopeIdentity) -> Result<Option<Box<dyn Scope>>, ContainError>;
}

/// The strongest adapter usable on this machine right now.
pub fn native() -> Result<Box<dyn Containment>, ContainError> {
    #[cfg(target_os = "linux")]
    {
        match linux::CgroupV2::detect() {
            Ok(adapter) => return Ok(Box::new(adapter)),
            Err(ContainError::Unavailable(_)) => {}
            Err(other) => return Err(other),
        }
    }
    #[cfg(unix)]
    {
        Ok(Box::new(pgroup::ProcessGroups::new()))
    }
    #[cfg(windows)]
    {
        Ok(Box::new(windows::JobObjects::new()?))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(ContainError::Unavailable(
            "unsupported operating system".into(),
        ))
    }
}

/// Handle returned by [`spawn_direct`] for a step shim's managed child.
pub struct DirectSpawned {
    pub child: Box<dyn Child>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
    pub killer: DirectKiller,
}

/// Thread-safe terminator for a child started by [`spawn_direct`].
///
/// Used by a step shim's deadline watchdog while the shim's main thread is
/// blocked in [`Child::wait`]. Call [`DirectKiller::mark_exited`] as soon as
/// `wait` returns so no signal can ever reach a reused PID.
#[derive(Clone)]
pub struct DirectKiller {
    #[cfg(unix)]
    inner: pgroup::DirectKillerInner,
    #[cfg(windows)]
    inner: windows::DirectKillerInner,
}

impl DirectKiller {
    /// Mark the child as reaped so subsequent calls become no-ops.
    pub fn mark_exited(&self) {
        self.inner.mark_exited();
    }

    /// Ask the child (and on Unix its process group) to terminate politely.
    pub fn terminate(&self) {
        self.inner.terminate();
    }

    /// Forcibly kill the child (and on Unix its process group).
    pub fn kill(&self) {
        self.inner.kill();
    }
}

/// Ignore polite termination signals in the calling process.
///
/// Called by a step shim before spawning its managed child so that scope-wide
/// `SIGTERM` / `CTRL_BREAK_EVENT` reaches the child while the shim stays alive
/// to finish draining output and record the exit status. `SIGKILL` and
/// `TerminateJobObject` still end the shim immediately.
pub fn ignore_termination_signals() {
    #[cfg(unix)]
    pgroup::ignore_termination_signals();
    #[cfg(windows)]
    windows::ignore_termination_signals();
}

/// Spawn `spec` directly as a child of the calling process, inheriting the
/// caller's existing containment scope (cgroup v2, Job Object, or session).
///
/// Used inside a detached step shim that already runs inside an attempt scope:
/// - On Unix, restores default signal dispositions (`SIG_DFL`) for termination
///   signals, places the child in its own process group (`setpgid(0, 0)`), and
///   preserves the `BELLA_SCOPE` tag if set on the shim.
/// - On Windows, uses the same `PATH` lookup, `cmd.exe` quoting and
///   environment-block construction as [`windows::JobScope::spawn`], sharing
///   the shim's windowless console so `CTRL_BREAK_EVENT` reaches the child.
pub fn spawn_direct(spec: &ProcessSpec) -> Result<DirectSpawned, ContainError> {
    #[cfg(unix)]
    {
        pgroup::spawn_direct(spec)
    }
    #[cfg(windows)]
    {
        windows::spawn_direct(spec)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = spec;
        Err(ContainError::Unavailable(
            "unsupported operating system".into(),
        ))
    }
}

/// Terminate, wait up to `grace`, then kill, then wait up to `kill_wait`
/// for the scope to become empty.
pub fn stop_scope(
    scope: &mut dyn Scope,
    grace: Duration,
    kill_wait: Duration,
) -> Result<Membership, ContainError> {
    if scope.members()? == Membership::Empty {
        return Ok(Membership::Empty);
    }
    // A polite SIGTERM failure (for example `EPERM` on a single setuid or
    // sandbox helper inside a Linux cgroup) must never prevent escalation to
    // `scope.kill()`, which uses `cgroup.kill` / Job Object termination.
    let _ = scope.terminate();
    if wait_empty(scope, grace)? == Membership::Empty {
        return Ok(Membership::Empty);
    }
    scope.kill()?;
    wait_empty(scope, kill_wait)
}

fn wait_empty(scope: &dyn Scope, limit: Duration) -> Result<Membership, ContainError> {
    let start = std::time::Instant::now();
    let mut pause = Duration::from_millis(5);
    loop {
        let membership = scope.members()?;
        let elapsed = start.elapsed();
        if membership == Membership::Empty || elapsed >= limit {
            return Ok(membership);
        }
        std::thread::sleep(pause.min(limit - elapsed));
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    struct MockScope {
        alive: bool,
        terminate_err: bool,
        empty_on_terminate: bool,
        kill_err: bool,
        kill_calls: u32,
    }

    impl Scope for MockScope {
        fn identity(&self) -> ScopeIdentity {
            ScopeIdentity {
                kind: ScopeKind::LinuxCgroup,
                name: "mock".to_string(),
                detail: String::new(),
            }
        }

        fn spawn(&mut self, _spec: &ProcessSpec) -> Result<Spawned, ContainError> {
            Err(ContainError::Unsupported("mock spawn"))
        }

        fn usage(&self) -> Result<UsageSummary, ContainError> {
            Ok(UsageSummary::default())
        }

        fn members(&self) -> Result<Membership, ContainError> {
            Ok(if self.alive {
                Membership::Alive(1)
            } else {
                Membership::Empty
            })
        }

        fn set_limits(&mut self, _limits: &Limits) -> Result<(), ContainError> {
            Ok(())
        }

        fn terminate(&mut self) -> Result<(), ContainError> {
            if self.empty_on_terminate {
                self.alive = false;
            }
            if self.terminate_err {
                return Err(ContainError::Io(io::Error::from_raw_os_error(1)));
            }
            Ok(())
        }

        fn kill(&mut self) -> Result<(), ContainError> {
            self.kill_calls += 1;
            if self.kill_err {
                return Err(ContainError::Io(io::Error::from_raw_os_error(1)));
            }
            self.alive = false;
            Ok(())
        }

        fn destroy(self: Box<Self>) -> Result<String, ContainError> {
            Ok("mock".to_string())
        }
    }

    #[test]
    fn stop_scope_escalates_to_kill_when_terminate_returns_eperm() {
        let mut scope = MockScope {
            alive: true,
            terminate_err: true,
            empty_on_terminate: false,
            kill_err: false,
            kill_calls: 0,
        };
        let result = stop_scope(
            &mut scope,
            Duration::from_millis(10),
            Duration::from_millis(50),
        )
        .unwrap();
        assert_eq!(result, Membership::Empty);
        assert_eq!(scope.kill_calls, 1);
    }

    #[test]
    fn stop_scope_succeeds_without_kill_if_scope_empties_after_partial_terminate_error() {
        let mut scope = MockScope {
            alive: true,
            terminate_err: true,
            empty_on_terminate: true,
            kill_err: false,
            kill_calls: 0,
        };
        let result = stop_scope(
            &mut scope,
            Duration::from_millis(50),
            Duration::from_millis(50),
        )
        .unwrap();
        assert_eq!(result, Membership::Empty);
        assert_eq!(scope.kill_calls, 0);
    }

    #[test]
    fn stop_scope_propagates_kill_error_after_terminate_error() {
        let mut scope = MockScope {
            alive: true,
            terminate_err: true,
            empty_on_terminate: false,
            kill_err: true,
            kill_calls: 0,
        };
        let err = stop_scope(
            &mut scope,
            Duration::from_millis(10),
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(matches!(err, ContainError::Io(_)));
        assert_eq!(scope.kill_calls, 1);
    }
}
