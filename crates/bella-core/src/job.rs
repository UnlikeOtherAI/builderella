//! Jobs, attempts and their lifecycle.
//!
//! A job is user intent for one immutable snapshot and one frozen
//! specification. An attempt is one execution of it. Result outcome and
//! resource-release state are separate: tests can have passed while cleanup
//! is still blocked.

use crate::ids::Digest;
use crate::platform::{Compatibility, PlacementChoice};
use crate::resources::{ResourceEnvelope, ResourceVector};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// User-visible priority bands. Lower bands keep a guaranteed opportunity:
/// an endless stream of interactive work must not starve background work.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Maintenance,
    Background,
    #[default]
    Normal,
    Interactive,
    Urgent,
}

/// What may happen automatically after an attempt is lost or fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryClass {
    /// Compilation, lint, deterministic isolated tests.
    #[default]
    Pure,
    /// Touches only attempt-owned state, which is replaced before a retry.
    IsolatedSideEffects,
    /// Publishing, migrating a shared database, flashing hardware. Never
    /// repeated just because a heartbeat vanished.
    ExternalSideEffects,
}

/// Whether paid capacity may be created for a project's jobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudMode {
    /// Enrolled machines only; no paid resource creation.
    #[default]
    ExistingOnly,
    /// A person authorises cloud capacity for one job.
    Manual,
    /// Standing policy authorises expansion when its conditions hold.
    AutoOverflow,
    /// Automatic within its allowance, plus manual exceptions.
    Hybrid,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    /// Runs to completion; failure fails the job.
    #[default]
    Task,
    /// Started in the background and kept alive until the job's other steps
    /// finish (or its environment lease ends).
    Service,
    /// Runs to completion like a task; reported separately as test results.
    Test,
    /// Always runs, even when an earlier step failed or was cancelled.
    Cleanup,
}

/// A structured command. Shell syntax is never guessed or rewritten.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommandSpec {
    /// Executable and arguments, run without a shell.
    Argv { argv: Vec<String> },
    /// An explicit script. `shell` defaults to `sh -c` on Unix and
    /// `powershell -Command` on Windows.
    Shell {
        script: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<Vec<String>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReadinessProbe {
    /// A TCP connect to loopback succeeds.
    Tcp { port: u16 },
    /// An HTTP GET to loopback returns a status below 500, or `status` exactly.
    Http {
        port: u16,
        #[serde(default)]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
    },
    /// A line of the service's output contains this text.
    LogLine { contains: String },
    /// A command exits zero.
    Command { command: CommandSpec },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readiness {
    pub probe: ReadinessProbe,
    pub timeout_secs: u64,
    #[serde(default = "default_probe_interval_ms")]
    pub interval_ms: u64,
}

fn default_probe_interval_ms() -> u64 {
    500
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSpec {
    /// Unique within the job; `[a-z0-9_-]+`.
    pub name: String,
    #[serde(default)]
    pub kind: StepKind,
    pub command: CommandSpec,
    /// Working directory relative to the materialized source set root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Steps that must have finished (tasks) or become ready (services).
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Services only: when the service counts as started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<Readiness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Maximum seconds a task step may run with no stdout/stderr output while
    /// CPU-idle before the worker stops it. `Some(0)` disables the check;
    /// `None` inherits `JobSpec::no_output_timeout_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_output_timeout_secs: Option<u64>,
    /// This step's own demand, used to compute the job's peak envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceVector>,
    /// Loopback ports a service listens on, published as environment endpoints.
    #[serde(default)]
    pub ports: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputSpec {
    /// Globs relative to the source set root, collected as artifacts.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Globs for test reports (JUnit XML and similar).
    #[serde(default)]
    pub test_reports: Vec<String>,
    pub max_log_bytes: u64,
    pub max_artifact_bytes: u64,
}

impl Default for OutputSpec {
    fn default() -> Self {
        Self {
            artifacts: Vec::new(),
            test_reports: Vec::new(),
            max_log_bytes: crate::defaults::MAX_LOG_BYTES,
            max_artifact_bytes: crate::defaults::MAX_ARTIFACT_BYTES,
        }
    }
}

/// Lease terms for an environment kept alive after its steps finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseSpec {
    pub idle_timeout_secs: u64,
    pub lease_secs: u64,
    pub max_lifetime_secs: u64,
}

impl Default for LeaseSpec {
    fn default() -> Self {
        Self {
            idle_timeout_secs: crate::defaults::ENV_IDLE_TIMEOUT.as_secs(),
            lease_secs: crate::defaults::ENV_LEASE.as_secs(),
            max_lifetime_secs: crate::defaults::ENV_MAX_LIFETIME.as_secs(),
        }
    }
}

/// Scope of a persistent workspace cache pool on a worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheScope {
    /// Shared across recipes within the same project (for example `target` or `node_modules`).
    #[default]
    Project,
    /// Isolated to this recipe within the project (for example Xcode DerivedData).
    Recipe,
}

/// How the worker exposes an exclusive persistent cache slot to an attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMountMode {
    /// Atomically move the slot into `<workspace>/src/<path>` before steps run
    /// and move it back afterwards (default; works for relative-path tools like Cargo).
    #[default]
    Move,
    /// Keep the slot at a short, stable worker-local absolute path
    /// (`<work_root>/_caches/f/<hash>/sN`) that never changes between attempts.
    /// Suits tools that record absolute paths (Unreal UBT, CMake, Xcode).
    /// Exposed via `BELLA_CACHE_<UPPER_NAME>` (and `env` if declared); if `path`
    /// is also set, a directory junction (Windows) or symlink (Unix) is placed at
    /// `<workspace>/src/<path>` pointing to the fixed slot and removed on cleanup.
    Fixed,
}

impl CacheMountMode {
    pub fn is_move(&self) -> bool {
        matches!(self, Self::Move)
    }
}

fn default_auto_size() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// A persistent directory managed by a worker-local exclusive slot pool so
/// concurrent attempts stay isolated while avoiding cold rebuilds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMount {
    /// Logical cache key; `[a-z0-9_-]{1..64}`.
    pub name: String,
    /// Relative `/`-separated directory path inside the source root.
    /// Required for `mode = "move"`; optional for `mode = "fixed"`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(default)]
    pub scope: CacheScope,
    /// How the slot is exposed (`move` into workspace or `fixed` canonical path).
    #[serde(default, skip_serializing_if = "CacheMountMode::is_move")]
    pub mode: CacheMountMode,
    /// Optional environment variable name set to the acquired cache's absolute
    /// path (in addition to `BELLA_CACHE_<UPPER_NAME>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

/// The fully resolved, frozen specification of a job. Changing a default
/// later never mutates a job that already carries one of these.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    /// Recipe name, for display and history. [`AD_HOC_RECIPE`] for a bare
    /// command.
    pub recipe: String,
    /// Digest of the resolved recipe, part of cache and result identity.
    pub recipe_digest: Digest,
    pub steps: Vec<StepSpec>,
    pub envelope: ResourceEnvelope,
    #[serde(default)]
    pub compatibility: Compatibility,
    #[serde(default)]
    pub placement: PlacementChoice,
    #[serde(default)]
    pub priority: Priority,
    #[serde(default)]
    pub retry_class: RetryClass,
    /// Total attempts allowed, including the first.
    pub max_attempts: u32,
    pub timeout_secs: u64,
    /// Default silence limit (in seconds) for task steps with no stdout/stderr
    /// output while CPU-idle. `Some(0)` disables the check; `None` uses the
    /// worker's default (`defaults::NO_OUTPUT_TIMEOUT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_output_timeout_secs: Option<u64>,
    pub cleanup_timeout_secs: u64,
    #[serde(default)]
    pub cloud: CloudMode,
    /// Source may not leave the LAN: never placed on cloud or remote workers.
    #[serde(default)]
    pub source_lan_only: bool,
    #[serde(default)]
    pub outputs: OutputSpec,
    /// `Some` keeps services alive as an environment after the other steps
    /// finish, until the lease ends or someone finishes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<LeaseSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Persistent workspace cache directories mounted exclusively per attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caches: Vec<CacheMount>,
    /// Allow automatic historical downward right-sizing of CPU/memory
    /// reservations (default `true`). Set to `false` for recipes whose warm
    /// and cold footprints differ sharply so cold builds always keep their
    /// declared headroom.
    #[serde(default = "default_auto_size", skip_serializing_if = "is_true")]
    pub auto_size: bool,
    /// How long the attempt may continue without controller contact. Capped
    /// by the machine's own `max_disconnected_secs`.
    #[serde(default)]
    pub disconnected_continuation_secs: u64,
    /// Suggested build parallelism, exported to steps as `BELLA_JOBS`.
    /// Separate from the CPU quota.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism: Option<u32>,
}

/// Where a job is in its life. Reachability and uncertainty are tracked
/// separately on the attempt; a missing worker never moves a job straight
/// to `Finished`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Capturing,
    Queued,
    Offered,
    Preparing,
    Executing,
    Collecting,
    Cleaning,
    Finished,
    Quarantined,
}

impl JobPhase {
    pub fn can_transition_to(self, next: JobPhase) -> bool {
        use JobPhase::*;
        matches!(
            (self, next),
            (Capturing, Queued)
                | (Capturing, Finished) // capture failed or cancelled before upload
                | (Queued, Offered)
                | (Queued, Finished) // cancelled or rejected while queued
                | (Offered, Queued) // rejected or revoked before a start permit
                | (Offered, Preparing)
                | (Offered, Cleaning) // cancelled after preparation allocated something
                | (Preparing, Executing)
                | (Preparing, Cleaning)
                | (Executing, Collecting)
                | (Executing, Cleaning)
                | (Collecting, Cleaning)
                | (Cleaning, Finished)
                | (Cleaning, Queued) // retry after a verified release
                | (Cleaning, Quarantined)
                | (Quarantined, Cleaning)
                | (Quarantined, Finished) // operator resolved it
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, JobPhase::Finished)
    }

    /// Phases in which an attempt owns a resource reservation.
    pub fn holds_resources(self) -> bool {
        use JobPhase::*;
        matches!(
            self,
            Offered | Preparing | Executing | Collecting | Cleaning | Quarantined
        )
    }
}

/// The result of an attempt. Infrastructure failures are never reported as
/// ordinary test failures.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    Cancelled,
    TimedOut {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<String>,
    },
    /// Hit a resource limit; carries peak and limit data.
    ResourceExhausted {
        detail: String,
    },
    /// Worker lost, machine slept, cloud interruption, snapshot unavailable.
    InfraInterrupted {
        detail: String,
    },
    /// Could never run as specified.
    Rejected {
        detail: String,
    },
}

/// The recipe name of a job that runs a bare command. It contains characters
/// a recipe name cannot, so it never collides with one.
pub const AD_HOC_RECIPE: &str = "(ad-hoc)";

impl JobSpec {
    /// A bare command rather than a named recipe. Two of these share a name
    /// but not their work, so history must compare the whole specification.
    pub fn is_ad_hoc(&self) -> bool {
        self.recipe.is_empty() || self.recipe == AD_HOC_RECIPE
    }

    /// Whether this job delegates its work to a separate daemon outside its own
    /// process tree (such as `dockerd` or `podman`), either via declared
    /// `compatibility.requires` or by invoking a container daemon client in any
    /// step command (including inside shell pipelines).
    pub fn delegates_work_to_daemon(&self) -> bool {
        self.compatibility.delegates_work_to_daemon()
            || self
                .steps
                .iter()
                .any(|step| step.command.delegates_work_to_daemon())
    }

    /// Whether Builderella may shrink this job's reservation from measured
    /// usage, or advise doing so: the recipe allows it (`auto_size`) and the
    /// measurements cover the work. Jobs that require `docker` or invoke a
    /// container daemon client (`docker`, `podman`) do their work inside the
    /// daemon, where the worker cannot measure it.
    pub fn sizes_automatically(&self) -> bool {
        self.auto_size && !self.delegates_work_to_daemon()
    }
}

const DAEMON_CLIENTS: &[&str] = &[
    "docker",
    "docker.exe",
    "docker-compose",
    "docker-compose.exe",
    "podman",
    "podman.exe",
];

fn command_basename(token: &str) -> &str {
    token.rsplit(['/', '\\']).next().unwrap_or(token)
}

fn is_daemon_client(token: &str) -> bool {
    let base = command_basename(token);
    DAEMON_CLIENTS
        .iter()
        .any(|client| base.eq_ignore_ascii_case(client))
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_posix_shell(base: &str) -> bool {
    matches!(
        base.to_ascii_lowercase().as_str(),
        "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh"
    )
}

fn is_posix_shell_command_flag(arg: &str) -> bool {
    let Some(flags) = arg.strip_prefix('-') else {
        return false;
    };
    !flags.is_empty()
        && !flags.starts_with('-')
        && flags.contains('c')
        && flags.chars().all(|c| c.is_ascii_alphabetic())
}

fn is_powershell(base: &str) -> bool {
    matches!(
        base.to_ascii_lowercase().as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    )
}

fn is_cmd_shell(base: &str) -> bool {
    matches!(base.to_ascii_lowercase().as_str(), "cmd" | "cmd.exe")
}

fn is_shell_command_prefix(token: &str) -> bool {
    matches!(
        token,
        "then"
            | "do"
            | "else"
            | "elif"
            | "if"
            | "while"
            | "until"
            | "!"
            | "time"
            | "exec"
            | "command"
            | "nohup"
            | "sudo"
            | "env"
            | "eval"
            | "{"
    )
}

fn script_delegates_work_to_daemon(script: &str) -> bool {
    let bytes = script.as_bytes();
    let mut i = 0;
    let mut at_command = true;
    let mut in_single = false;
    let mut in_double = false;
    let mut word = String::new();
    let mut word_had_quotes = false;

    let flush_word =
        |word: &mut String, word_had_quotes: &mut bool, at_command: &mut bool| -> bool {
            if word.is_empty() {
                return false;
            }
            let token = std::mem::take(word);
            let quoted = std::mem::replace(word_had_quotes, false);
            if *at_command {
                if is_daemon_client(&token) {
                    return true;
                }
                if !quoted && (is_shell_command_prefix(&token) || is_env_assignment(&token)) {
                    return false;
                }
                *at_command = false;
            }
            false
        };

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            } else {
                word.push(b as char);
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                word.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
                i += 1;
                continue;
            }
            if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                if flush_word(&mut word, &mut word_had_quotes, &mut at_command) {
                    return true;
                }
                at_command = true;
                i += 2;
                continue;
            }
            if b == b'`' {
                if flush_word(&mut word, &mut word_had_quotes, &mut at_command) {
                    return true;
                }
                at_command = true;
                i += 1;
                continue;
            }
            word.push(b as char);
            i += 1;
            continue;
        }

        match b {
            b' ' | b'\t' => {
                if flush_word(&mut word, &mut word_had_quotes, &mut at_command) {
                    return true;
                }
                i += 1;
            }
            b'>' if i + 1 < bytes.len() && bytes[i + 1] == b'&' => {
                if flush_word(&mut word, &mut word_had_quotes, &mut at_command) {
                    return true;
                }
                i += 2;
            }
            b'\n' | b'\r' | b';' | b'|' | b'&' | b'(' | b'`' => {
                if flush_word(&mut word, &mut word_had_quotes, &mut at_command) {
                    return true;
                }
                at_command = true;
                i += 1;
            }
            b')' => {
                if flush_word(&mut word, &mut word_had_quotes, &mut at_command) {
                    return true;
                }
                i += 1;
            }
            b'#' if word.is_empty() => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'\'' => {
                in_single = true;
                word_had_quotes = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                word_had_quotes = true;
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => {
                word.push(bytes[i + 1] as char);
                i += 2;
            }
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'(' => {
                if flush_word(&mut word, &mut word_had_quotes, &mut at_command) {
                    return true;
                }
                at_command = true;
                i += 2;
            }
            _ => {
                word.push(b as char);
                i += 1;
            }
        }
    }

    flush_word(&mut word, &mut word_had_quotes, &mut at_command)
}

impl CommandSpec {
    /// Whether this command invokes a container daemon client (`docker`,
    /// `podman`) whose heavy work runs outside the job's process tree.
    pub fn delegates_work_to_daemon(&self) -> bool {
        match self {
            CommandSpec::Shell { script, .. } => script_delegates_work_to_daemon(script),
            CommandSpec::Argv { argv } => argv_delegates_work_to_daemon(argv),
        }
    }
}

fn argv_delegates_work_to_daemon(argv: &[String]) -> bool {
    let mut idx = 0;
    while idx < argv.len() {
        let base = command_basename(&argv[idx]);
        if base.eq_ignore_ascii_case("env") {
            idx += 1;
            while idx < argv.len() {
                let arg = argv[idx].as_str();
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if arg.starts_with('-') || is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if base.eq_ignore_ascii_case("sudo") || base.eq_ignore_ascii_case("nohup") {
            idx += 1;
            while idx < argv.len() && argv[idx].starts_with('-') {
                idx += 1;
            }
            continue;
        }
        break;
    }

    let Some(program) = argv.get(idx) else {
        return false;
    };
    if is_daemon_client(program) {
        return true;
    }

    let base = command_basename(program);
    let rest = &argv[idx + 1..];
    if is_posix_shell(base) {
        for (pos, arg) in rest.iter().enumerate() {
            if is_posix_shell_command_flag(arg)
                && let Some(script) = rest.get(pos + 1)
            {
                return script_delegates_work_to_daemon(script);
            }
        }
    } else if is_powershell(base) {
        for (pos, arg) in rest.iter().enumerate() {
            if arg.eq_ignore_ascii_case("-command") || arg.eq_ignore_ascii_case("-c") {
                let joined = rest[pos + 1..].join(" ");
                return script_delegates_work_to_daemon(&joined);
            }
        }
    } else if is_cmd_shell(base) {
        for (pos, arg) in rest.iter().enumerate() {
            if arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k") {
                let joined = rest[pos + 1..].join(" ");
                return script_delegates_work_to_daemon(&joined);
            }
        }
    }
    false
}

/// How a worker's report starts when it stopped an attempt that was within
/// its own reservation, because the machine ran short of memory.
pub const PROTECTIVE_EVICTION: &str = "evicted to protect the machine";

impl Outcome {
    pub fn is_success(&self) -> bool {
        matches!(self, Outcome::Succeeded)
    }

    /// The machine ran short of memory and gave this attempt up, although it
    /// was within its reservation.
    pub fn is_protective_eviction(&self) -> bool {
        matches!(self, Outcome::InfraInterrupted { detail } if detail.starts_with(PROTECTIVE_EVICTION))
    }

    /// May a fresh attempt be created automatically for this outcome?
    pub fn is_retryable(&self, class: RetryClass) -> bool {
        match self {
            Outcome::InfraInterrupted { .. } => class != RetryClass::ExternalSideEffects,
            _ => false,
        }
    }
}

/// Progress of cancellation and cleanup. Cancel is a request followed by
/// observed cleanup, not a declaration that cleanup already happened.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CleanupState {
    #[default]
    NotStarted,
    Requested,
    WorkerAcknowledged,
    ProcessesStopped,
    CleanupComplete,
    /// Reservation released after an accepted cleanup proof.
    Released,
    /// Cleanup could not be verified; the capacity stays held.
    Quarantined,
}

/// Machine-readable reason a job is waiting, with a readable explanation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueReasonCode {
    /// About to be offered; nothing is blocking.
    Schedulable,
    /// Compatible machines exist but are fully reserved.
    WaitingForCapacity,
    /// No enrolled machine can ever run this as specified.
    NoCompatibleMachine,
    WrongPlatform,
    MissingCapability,
    /// The request exceeds what this machine could ever grant.
    MachineTooSmall,
    ForegroundProtection,
    MemoryPressure,
    DiskLow,
    StaleTelemetry,
    MachineUnreachable,
    MachinePaused,
    MachineDraining,
    OnBattery,
    Overheated,
    MachineUpgrading,
    BuildsDisabled,
    ProjectNotAllowed,
    MachineConcurrencyLimit,
    ProjectConcurrencyLimit,
    /// The project already holds its allowed number of environments.
    EnvironmentQuota,
    /// Excluded by the job's own machine, pool or required-platform choice.
    PlacementConstraint,
    FairShare,
    /// Capacity is being held back so an older, larger job can start.
    ReservedForOlderJob,
    /// Part or all of the machine is reserved for external workloads outside Builderella.
    ExternalReservation,
    PreviousAttemptUnresolved,
    CleanupPending,
    Quarantined,
    SnapshotUnavailable,
    SourceLanOnly,
    CloudManualOnly,
    ControllerReconciling,
    OfferRejected,
}

/// Why one machine cannot take a job right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineBlocker {
    pub machine: String,
    pub code: QueueReasonCode,
    pub message: String,
    /// `true` when waiting cannot fix it (wrong OS, missing SDK, too small).
    pub permanent: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueReason {
    pub code: QueueReasonCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<MachineBlocker>,
}

impl QueueReason {
    pub fn new(code: QueueReasonCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            blockers: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_work_is_never_sized_from_measured_usage() {
        use crate::platform::CapabilityRequirement;
        let requirement = |name: &str| CapabilityRequirement {
            name: name.into(),
            version: None,
            attributes: BTreeMap::new(),
        };
        let mut compatibility = Compatibility::default();
        assert!(!compatibility.delegates_work_to_daemon());
        compatibility.requires = vec![requirement("git"), requirement("node")];
        assert!(!compatibility.delegates_work_to_daemon());
        compatibility.requires.push(requirement("Docker"));
        assert!(compatibility.delegates_work_to_daemon());
    }

    #[test]
    fn docker_commands_without_requires_still_disable_auto_sizing() {
        let argv = |parts: &[&str]| CommandSpec::Argv {
            argv: parts.iter().map(|s| (*s).into()).collect(),
        };
        let shell = |script: &str| CommandSpec::Shell {
            script: script.into(),
            shell: None,
        };

        assert!(argv(&["docker", "build", "."]).delegates_work_to_daemon());
        assert!(argv(&["/usr/bin/docker", "run", "--rm", "alpine"]).delegates_work_to_daemon());
        assert!(
            argv(&["C:\\Program Files\\Docker\\docker.exe", "build", "."])
                .delegates_work_to_daemon()
        );
        assert!(
            argv(&["env", "DOCKER_BUILDKIT=1", "docker", "build", "."]).delegates_work_to_daemon()
        );
        assert!(argv(&["podman", "build", "."]).delegates_work_to_daemon());
        assert!(argv(&[
            "sh",
            "-ec",
            "tar -cf - *.js | docker run --rm -i --cpus=4 --memory=4g node:24-alpine sh -ec 'npm test'"
        ])
        .delegates_work_to_daemon());
        assert!(
            argv(&["bash", "-lc", "DOCKER_BUILDKIT=1 docker build ."]).delegates_work_to_daemon()
        );
        assert!(
            argv(&["powershell.exe", "-NoProfile", "-Command", "docker build ."])
                .delegates_work_to_daemon()
        );
        assert!(argv(&["cmd.exe", "/C", "docker build ."]).delegates_work_to_daemon());
        assert!(shell("id=$(docker build -q .) && echo $id").delegates_work_to_daemon());

        assert!(!argv(&["node", "scripts/docker-check.js"]).delegates_work_to_daemon());
        assert!(!argv(&["cargo", "test", "docker"]).delegates_work_to_daemon());
        assert!(!argv(&["sh", "-ec", "echo docker && cat Dockerfile"]).delegates_work_to_daemon());
        assert!(!shell("# docker run alpine\nnpm test").delegates_work_to_daemon());
        assert!(!shell("docker-check --strict").delegates_work_to_daemon());

        let mut spec = JobSpec {
            recipe: AD_HOC_RECIPE.into(),
            recipe_digest: Digest::of_bytes(b"ad-hoc-docker-test"),
            steps: vec![StepSpec {
                name: "main".into(),
                kind: StepKind::Task,
                command: argv(&[
                    "sh",
                    "-ec",
                    "tar -cf - . | docker run --rm -i node:24-alpine npm test",
                ]),
                cwd: None,
                env: BTreeMap::new(),
                depends_on: Vec::new(),
                readiness: None,
                timeout_secs: None,
                no_output_timeout_secs: None,
                resources: None,
                ports: Vec::new(),
            }],
            envelope: ResourceEnvelope::fixed(ResourceVector::new(
                4000,
                5 * crate::defaults::GIB,
                0,
            )),
            compatibility: Compatibility::default(),
            placement: PlacementChoice::Any,
            priority: Priority::Normal,
            retry_class: RetryClass::Pure,
            max_attempts: 1,
            timeout_secs: 60,
            no_output_timeout_secs: None,
            cleanup_timeout_secs: 60,
            cloud: CloudMode::ExistingOnly,
            source_lan_only: true,
            outputs: OutputSpec::default(),
            environment: None,
            env: BTreeMap::new(),
            caches: Vec::new(),
            auto_size: true,
            disconnected_continuation_secs: 0,
            parallelism: None,
        };
        assert!(spec.delegates_work_to_daemon());
        assert!(!spec.sizes_automatically());

        spec.steps[0].command = argv(&["npm", "test"]);
        assert!(!spec.delegates_work_to_daemon());
        assert!(spec.sizes_automatically());
    }

    #[test]
    fn priority_orders_by_urgency() {
        assert!(Priority::Urgent > Priority::Interactive);
        assert!(Priority::Interactive > Priority::Normal);
        assert!(Priority::Background > Priority::Maintenance);
    }

    #[test]
    fn a_job_cannot_skip_cleanup() {
        assert!(!JobPhase::Executing.can_transition_to(JobPhase::Finished));
        assert!(!JobPhase::Preparing.can_transition_to(JobPhase::Queued));
        assert!(JobPhase::Offered.can_transition_to(JobPhase::Queued));
        assert!(JobPhase::Cleaning.can_transition_to(JobPhase::Quarantined));
        assert!(!JobPhase::Finished.can_transition_to(JobPhase::Queued));
    }

    #[test]
    fn external_side_effects_are_not_retried() {
        let lost = Outcome::InfraInterrupted {
            detail: "worker lost".into(),
        };
        assert!(lost.is_retryable(RetryClass::Pure));
        assert!(!lost.is_retryable(RetryClass::ExternalSideEffects));
        assert!(
            !Outcome::Failed {
                step: None,
                exit_code: Some(1)
            }
            .is_retryable(RetryClass::Pure)
        );
    }
}
