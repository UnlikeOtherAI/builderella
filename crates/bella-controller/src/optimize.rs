//! Deterministic optimization advisories for jobs, queues, and the fleet.
//!
//! These hints surface actionable facts Builderella can observe deterministically
//! — uncached builds, cold cache primes, over-reserved memory/CPU, single-host
//! pins, heavy ad-hoc commands, and project queue backlogs with potentially
//! superseded older jobs — without ever cancelling or rewriting user work on
//! its own. Humans see them highlighted in the dashboard and coding LLMs receive
//! them automatically via MCP and CLI responses.

use crate::warnings;
use bella_core::UnixMillis;
use bella_core::api::{
    CacheStatus, JobView, OptimizationCode, OptimizationHint, OptimizationSeverity, SessionInfo,
    SubmissionKind, Warning, WarningCode, WarningScope,
};
use bella_core::defaults::{GIB, MIB};
use bella_core::ids::{JobId, PrincipalId, ProjectId, SnapshotId};
use bella_core::job::{AD_HOC_RECIPE, JobPhase, Outcome};
use bella_core::platform::PlacementChoice;
use bella_core::resources::ResourceVector;
use bella_ledger::{QueuedWarningSummary, UtilizationHistory};
use std::collections::BTreeMap;

/// Common projection for queued items scanned by [`queue_backlog_items`],
/// avoiding full `JobView` loads or clones in `/fleet`, `/queue`, `/explain`,
/// and `POST /jobs`.
pub(crate) trait QueuedSummary {
    fn job_id(&self) -> &JobId;
    fn project_id(&self) -> &ProjectId;
    fn project_name(&self) -> &str;
    fn principal_id(&self) -> &PrincipalId;
    fn session(&self) -> Option<&SessionInfo>;
    fn snapshot_id(&self) -> &SnapshotId;
    fn recipe(&self) -> &str;
    fn work_key(&self) -> Option<&str> {
        None
    }
    fn is_active_queued(&self) -> bool;
    fn created_at(&self) -> UnixMillis;
}

impl QueuedSummary for JobView {
    fn job_id(&self) -> &JobId {
        &self.id
    }
    fn project_id(&self) -> &ProjectId {
        &self.project_id
    }
    fn project_name(&self) -> &str {
        &self.project_name
    }
    fn principal_id(&self) -> &PrincipalId {
        &self.principal_id
    }
    fn session(&self) -> Option<&SessionInfo> {
        self.session.as_ref()
    }
    fn snapshot_id(&self) -> &SnapshotId {
        &self.snapshot_id
    }
    fn recipe(&self) -> &str {
        &self.recipe
    }
    fn is_active_queued(&self) -> bool {
        self.phase == JobPhase::Queued && !self.cancel_requested
    }
    fn created_at(&self) -> UnixMillis {
        self.created_at
    }
}

impl QueuedSummary for QueuedWarningSummary {
    fn job_id(&self) -> &JobId {
        &self.id
    }
    fn project_id(&self) -> &ProjectId {
        &self.project_id
    }
    fn project_name(&self) -> &str {
        &self.project_name
    }
    fn principal_id(&self) -> &PrincipalId {
        &self.principal_id
    }
    fn session(&self) -> Option<&SessionInfo> {
        self.session.as_ref()
    }
    fn snapshot_id(&self) -> &SnapshotId {
        &self.snapshot_id
    }
    fn recipe(&self) -> &str {
        &self.recipe
    }
    fn work_key(&self) -> Option<&str> {
        self.work_key.as_deref()
    }
    fn is_active_queued(&self) -> bool {
        !self.cancel_requested
    }
    fn created_at(&self) -> UnixMillis {
        self.created_at
    }
}

/// Minimum memory reservation (2 GiB) before flagging under-utilization.
const OVERRESERVED_MEM_MIN_BYTES: u64 = 2 * GIB;
/// Flag memory when peak usage stays strictly below 40% of reserved.
const OVERRESERVED_MEM_MAX_PCT: u64 = 40;
/// Minimum CPU reservation (2.0 CPUs) before flagging under-utilization.
const OVERRESERVED_CPU_MIN_MILLI: u64 = 2000;
/// Flag CPU when average usage stays strictly below 35% of reserved.
const OVERRESERVED_CPU_MAX_PCT: u64 = 35;
/// Minimum wall time before evaluating memory usage efficiency.
const MEM_EFFICIENCY_MIN_WALL_MS: u64 = 10_000;
/// Minimum wall time before evaluating CPU usage efficiency.
const CPU_EFFICIENCY_MIN_WALL_MS: u64 = 15_000;
/// Minimum wall time before flagging a started job as missing a build cache.
const UNCACHED_HINT_MIN_WALL_MS: u64 = 10_000;
/// Same `(project, recipe)` queued count that suggests older runs may be superseded.
const RECIPE_BACKLOG_THRESHOLD: usize = 2;
/// Total queued jobs for one project that triggers a project-level prune suggestion.
const PROJECT_BACKLOG_THRESHOLD: usize = 5;
/// Maximum job IDs named inline in one message (full list stays in `related_jobs`).
const INLINE_JOB_IDS: usize = 5;

fn format_gib(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes.div_ceil(MIB))
    }
}

fn format_cpus(milli: u64) -> String {
    let cpus = milli as f64 / 1000.0;
    if (cpus - cpus.round()).abs() < 0.05 {
        format!("{}", cpus.round() as u64)
    } else {
        format!("{cpus:.1}")
    }
}

fn format_job_list(ids: &[JobId]) -> String {
    let mut out = ids
        .iter()
        .take(INLINE_JOB_IDS)
        .map(JobId::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if ids.len() > INLINE_JOB_IDS {
        out.push_str(&format!(" and {} more", ids.len() - INLINE_JOB_IDS));
    }
    out
}

/// Finalize `cache_status` and compute per-job optimization hints.
pub(crate) fn annotate_job(job: &mut JobView, now: UnixMillis) {
    // Submission receipts can refine cache status to ResultHit / SharedRunning.
    match job.submission {
        Some(SubmissionKind::ReusedSuccess) => {
            job.cache_status = Some(CacheStatus::ResultHit);
        }
        Some(SubmissionKind::JoinedRunning) => {
            job.cache_status = Some(CacheStatus::SharedRunning);
        }
        _ => {}
    }

    let mut hints = Vec::new();
    let current = job.current_attempt();
    let is_cancelled_or_rejected = job.cancel_requested
        || matches!(
            job.outcome,
            Some(Outcome::Cancelled | Outcome::Rejected { .. })
        );
    let is_service_env =
        job.environment_id.is_some() || job.spec.as_ref().is_some_and(|s| s.environment.is_some());
    let delegates_to_daemon = job.delegates_to_daemon
        || job
            .spec
            .as_ref()
            .is_some_and(|s| s.compatibility.delegates_work_to_daemon());

    // 1. Caching visibility & guidance.
    if !is_cancelled_or_rejected && !is_service_env {
        match job.cache_status {
            Some(CacheStatus::Uncached) if !delegates_to_daemon => {
                let short_run = current
                    .and_then(|attempt| {
                        let started_at = attempt.started_at?;
                        let end = attempt.exited_at.unwrap_or(now);
                        Some(end.0.saturating_sub(started_at.0) < UNCACHED_HINT_MIN_WALL_MS)
                    })
                    .unwrap_or(false);
                if !short_run {
                    let verb = if job.phase == JobPhase::Queued {
                        "is queued"
                    } else if job.phase.is_terminal() {
                        "ran"
                    } else {
                        "is running"
                    };
                    hints.push(OptimizationHint {
                        code: OptimizationCode::UncachedBuild,
                        severity: OptimizationSeverity::Info,
                        title: "No Builderella-managed cache".into(),
                        message: format!(
                            "This job {verb} without a Builderella result cache or declared workspace cache. Build tools may reuse their own caches."
                        ),
                        action: Some(
                            "If this work repeatedly rebuilds unchanged inputs, declare a compatible workspace cache in builderella.toml. Enable result caching only for reproducible outputs with a pinned `cache_context`.".into(),
                        ),
                        related_jobs: Vec::new(),
                    });
                }
            }
            Some(CacheStatus::ColdCache | CacheStatus::WarmCache) => {
                if let Some(usage) = current.and_then(|a| a.usage.as_ref())
                    && !usage.cold_caches.is_empty()
                {
                    hints.push(OptimizationHint {
                        code: OptimizationCode::ColdCachePrime,
                        severity: OptimizationSeverity::Info,
                        title: "Cold workspace cache".into(),
                        message: format!(
                            "These workspace caches started empty on this machine: {}.",
                            usage.cold_caches.join(", ")
                        ),
                        action: None,
                        related_jobs: Vec::new(),
                    });
                }
            }
            _ => {}
        }
    }

    let auto_size = job.auto_size && job.spec.as_ref().is_none_or(|s| s.sizes_automatically());

    // 2. Resource and runtime guidance.
    if let Some(attempt) = current
        && let Some(usage) = attempt.usage.as_ref()
        && let Some(started_at) = attempt.started_at
        && !is_cancelled_or_rejected
    {
        let end = attempt.exited_at.unwrap_or(now);
        let wall_ms = end.0.saturating_sub(started_at.0);
        // What the job itself asked for: Builderella may have reserved less
        // (downward right-sizing) or more (historical growth) than that.
        // Never blame the recipe for memory Builderella itself added above
        // what the recipe declared.
        // A run waiting on a lock or stopped by an error can miss its expensive phase.
        let can_recommend_smaller = auto_size
            && attempt.exited_at.is_some()
            && matches!(job.outcome, Some(Outcome::Succeeded));
        let declared = job.envelope.peak.memory_bytes;
        let res_mem = if declared > 0 {
            attempt.reserved.memory_bytes.min(declared)
        } else {
            attempt.reserved.memory_bytes
        };
        if can_recommend_smaller
            && wall_ms >= MEM_EFFICIENCY_MIN_WALL_MS
            && res_mem >= OVERRESERVED_MEM_MIN_BYTES
            && usage.memory_peak_bytes > 0
            && u128::from(usage.memory_peak_bytes) * 100
                < u128::from(res_mem) * u128::from(OVERRESERVED_MEM_MAX_PCT)
        {
            let pct = (u128::from(usage.memory_peak_bytes) * 100 / u128::from(res_mem)) as u64;
            let rec_raw = usage
                .memory_peak_bytes
                .saturating_mul(135)
                .div_ceil(100)
                .max(512 * MIB);
            let rec = rec_raw.div_ceil(256 * MIB).saturating_mul(256 * MIB);
            hints.push(OptimizationHint {
                code: OptimizationCode::OverreservedMemory,
                severity: OptimizationSeverity::Warning,
                title: "Over-reserved memory".into(),
                message: format!(
                    "Peak memory was {} of {} reserved ({pct}%).",
                    format_gib(usage.memory_peak_bytes),
                    format_gib(res_mem)
                ),
                action: Some(format!(
                    "Lower `memory` in builderella.toml (or `--memory` for ad-hoc commands) to ~{} so more jobs fit concurrently (Builderella also auto-right-sizes after 4 clean runs).",
                    format_gib(rec)
                )),
                related_jobs: Vec::new(),
            });
        }

        if declared > 0 && usage.memory_peak_bytes > declared.saturating_add(declared / 10) {
            let rec = usage
                .memory_peak_bytes
                .saturating_mul(110)
                .div_ceil(100)
                .div_ceil(256 * MIB)
                .saturating_mul(256 * MIB);
            hints.push(OptimizationHint {
                code: OptimizationCode::UnderreservedMemory,
                severity: OptimizationSeverity::Warning,
                title: "Under-reserved memory".into(),
                message: format!(
                    "Peak memory was {} with {} reserved. The job is not stopped for that, but it is the first to be paused when its machine runs short, and it slows down whatever runs beside it.",
                    format_gib(usage.memory_peak_bytes),
                    format_gib(declared)
                ),
                action: Some(format!(
                    "Raise `memory` in builderella.toml (or `--memory` for ad-hoc commands) to ~{}, or use less, for example with fewer parallel build processes. Until then Builderella reserves more for the next runs by itself, as far as the machines that can run it have it.",
                    format_gib(rec)
                )),
                related_jobs: Vec::new(),
            });
        }
        if let Some(limit_ms) = job
            .spec
            .as_ref()
            .filter(|spec| spec.environment.is_none())
            .map(|spec| spec.timeout_secs.saturating_mul(1000))
            && limit_ms > 0
            && wall_ms > limit_ms
        {
            hints.push(OptimizationHint {
                code: OptimizationCode::PastTimeLimit,
                severity: OptimizationSeverity::Warning,
                title: "Past its time limit".into(),
                message: format!(
                    "The job has run for {} with a time limit of {}. It is stopped only when it also stops printing and using CPU.",
                    warnings::duration(std::time::Duration::from_millis(wall_ms)),
                    warnings::duration(std::time::Duration::from_millis(limit_ms))
                ),
                action: Some(
                    "Check in the log that it makes progress. If it needs this long, raise `timeout` in builderella.toml (or `--timeout`), split the job, or give it more CPU.".into(),
                ),
                related_jobs: Vec::new(),
            });
        }

        let declared_cpu = job.envelope.peak.cpu_milli;
        let res_cpu = if declared_cpu > 0 {
            attempt.reserved.cpu_milli.min(declared_cpu)
        } else {
            attempt.reserved.cpu_milli
        };
        if can_recommend_smaller
            && wall_ms >= CPU_EFFICIENCY_MIN_WALL_MS
            && res_cpu >= OVERRESERVED_CPU_MIN_MILLI
            && usage.cpu_time_ms > 0
        {
            let avg_cpu_milli = usage.cpu_time_ms.saturating_mul(1000) / wall_ms;
            if avg_cpu_milli * 100 < res_cpu * OVERRESERVED_CPU_MAX_PCT {
                let pct = avg_cpu_milli * 100 / res_cpu;
                let rec_raw = avg_cpu_milli.saturating_mul(150).div_ceil(100).max(1000);
                let rec = rec_raw.div_ceil(500).saturating_mul(500);
                hints.push(OptimizationHint {
                    code: OptimizationCode::OverreservedCpu,
                    severity: OptimizationSeverity::Warning,
                    title: "Under-utilized CPU".into(),
                    message: format!(
                        "Average CPU use was {} of {} reserved CPUs ({pct}%).",
                        format_cpus(avg_cpu_milli),
                        format_cpus(res_cpu)
                    ),
                    action: Some(format!(
                        "Lower `cpu` in builderella.toml to ~{} (or raise build tool concurrency) so idle CPU capacity is freed for other builds.",
                        format_cpus(rec)
                    )),
                    related_jobs: Vec::new(),
                });
            }
        }
    }

    // 3. Single-host pin detection (from full spec or list-view pinned_machine).
    let pinned_machine = job
        .spec
        .as_ref()
        .and_then(|spec| match &spec.placement {
            PlacementChoice::Machine { machine } => Some(machine.as_str()),
            _ => None,
        })
        .or(job.pinned_machine.as_deref());
    if let Some(machine) = pinned_machine {
        hints.push(OptimizationHint {
            code: OptimizationCode::SingleHostPin,
            severity: OptimizationSeverity::Warning,
            title: "Pinned to one machine".into(),
            message: format!("Only machine `{machine}` can take this submission."),
            action: Some(format!(
                "Run `bella explain {}` (explain_queue over MCP) while the job is queued to check whether removing the pin would open other workers.",
                job.id
            )),
            related_jobs: Vec::new(),
        });
    }

    // 4. Heavy ad-hoc job detection.
    if (job.recipe.is_empty() || job.recipe == "(ad-hoc)") && !is_cancelled_or_rejected {
        let wall_ms = current
            .and_then(|a| Some(a.exited_at.unwrap_or(now).0.saturating_sub(a.started_at?.0)))
            .unwrap_or(0);
        let heavy = job.envelope.peak.cpu_milli >= 4000
            || job.envelope.peak.memory_bytes >= 4 * GIB
            || wall_ms >= 45_000;
        if heavy {
            hints.push(OptimizationHint {
                code: OptimizationCode::AdHocHeavyJob,
                severity: OptimizationSeverity::Info,
                title: "Heavy ad-hoc command".into(),
                message: "Heavy work ran as an ad-hoc command instead of a named recipe.".into(),
                action: Some(
                    "Move repeated builds into builderella.toml with `inputs`, `caches`, and right-sized `cpu`/`memory` so Builderella can cache and schedule them automatically.".into(),
                ),
                related_jobs: Vec::new(),
            });
        }
    }

    job.optimization_hints = hints;
}

/// Compute historical over-reservation hints comparing a requested resource
/// envelope against observed utilization from recent completed runs of the
/// same recipe (or ad-hoc command signature).
pub(crate) fn submit_history_hints(
    recipe: &str,
    requested: &ResourceVector,
    history: &UtilizationHistory,
) -> Vec<OptimizationHint> {
    let mut hints = Vec::new();
    let label = if recipe.is_empty() || recipe == "(ad-hoc)" {
        "this command".to_string()
    } else {
        format!("recipe `{recipe}`")
    };

    let res_mem = requested.memory_bytes;
    let bimodal_mem = history.memory_samples >= 2
        && history.median_memory_peak_bytes > 0
        && history.high_memory_peak_bytes >= history.median_memory_peak_bytes.saturating_mul(2);
    if res_mem >= OVERRESERVED_MEM_MIN_BYTES
        && history.memory_samples >= 1
        && history.exhausted_memory_limit_bytes == 0
        && !bimodal_mem
        && history.high_memory_peak_bytes > 0
        && u128::from(history.high_memory_peak_bytes) * 100
            < u128::from(res_mem) * u128::from(OVERRESERVED_MEM_MAX_PCT)
    {
        let pct = (u128::from(history.high_memory_peak_bytes) * 100 / u128::from(res_mem)) as u64;
        let rec_raw = history
            .high_memory_peak_bytes
            .saturating_mul(135)
            .div_ceil(100)
            .max(512 * MIB);
        let rec = rec_raw.div_ceil(256 * MIB).saturating_mul(256 * MIB);
        if rec < res_mem {
            let message = if history.memory_samples == 1 {
                format!(
                    "Last run of {label} peaked at {} against {} requested ({pct}%).",
                    format_gib(history.high_memory_peak_bytes),
                    format_gib(res_mem)
                )
            } else {
                let last = history
                    .last_memory_peak_bytes
                    .unwrap_or(history.high_memory_peak_bytes);
                format!(
                    "Last {} runs of {label} peaked at {} (max, median {}, last {}) against {} requested ({pct}%).",
                    history.memory_samples,
                    format_gib(history.high_memory_peak_bytes),
                    format_gib(history.median_memory_peak_bytes),
                    format_gib(last),
                    format_gib(res_mem)
                )
            };
            hints.push(OptimizationHint {
                code: OptimizationCode::OverreservedMemory,
                severity: OptimizationSeverity::Warning,
                title: "Over-reserved memory (past runs)".into(),
                message,
                action: Some(format!(
                    "For the next run, consider lowering `memory` in builderella.toml (or `--memory` / `memory`) to ~{} so more jobs fit concurrently.",
                    format_gib(rec)
                )),
                related_jobs: Vec::new(),
            });
        }
    }

    let res_cpu = requested.cpu_milli;
    let bimodal_cpu = history.cpu_samples >= 2
        && history.median_avg_cpu_milli > 0
        && history.high_avg_cpu_milli >= history.median_avg_cpu_milli.saturating_mul(2);
    if res_cpu >= OVERRESERVED_CPU_MIN_MILLI
        && history.cpu_samples >= 1
        && !history.any_timed_out
        && !bimodal_cpu
        && history.high_avg_cpu_milli > 0
        && history.high_avg_cpu_milli * 100 < res_cpu * OVERRESERVED_CPU_MAX_PCT
    {
        let pct = history.high_avg_cpu_milli * 100 / res_cpu;
        let rec_raw = history
            .high_avg_cpu_milli
            .saturating_mul(150)
            .div_ceil(100)
            .max(1000);
        let rec = rec_raw.div_ceil(500).saturating_mul(500);
        if rec < res_cpu {
            let message = if history.cpu_samples == 1 {
                format!(
                    "Last run of {label} averaged {} of {} requested CPUs ({pct}%).",
                    format_cpus(history.high_avg_cpu_milli),
                    format_cpus(res_cpu)
                )
            } else {
                let last = history
                    .last_avg_cpu_milli
                    .unwrap_or(history.high_avg_cpu_milli);
                format!(
                    "Last {} runs of {label} averaged {} (max, median {}, last {}) of {} requested CPUs ({pct}%).",
                    history.cpu_samples,
                    format_cpus(history.high_avg_cpu_milli),
                    format_cpus(history.median_avg_cpu_milli),
                    format_cpus(last),
                    format_cpus(res_cpu)
                )
            };
            hints.push(OptimizationHint {
                code: OptimizationCode::OverreservedCpu,
                severity: OptimizationSeverity::Warning,
                title: "Under-utilized CPU (past runs)".into(),
                message,
                action: Some(format!(
                    "For the next run, consider lowering `cpu` in builderella.toml (or `--cpu` / `cpu`) to ~{} (or raising build tool concurrency) so idle CPU capacity is freed for other builds.",
                    format_cpus(rec)
                )),
                related_jobs: Vec::new(),
            });
        }
    }

    hints
}

/// Attach historical over-reservation hints to a newly submitted job before it
/// has its own measured attempt usage.
pub(crate) fn annotate_submit_history(job: &mut JobView, history: &UtilizationHistory) {
    let is_cancelled_or_rejected = job.cancel_requested
        || matches!(
            job.outcome,
            Some(Outcome::Cancelled | Outcome::Rejected { .. })
        );
    let is_service_env =
        job.environment_id.is_some() || job.spec.as_ref().is_some_and(|s| s.environment.is_some());
    if job.current_attempt().is_some()
        || is_cancelled_or_rejected
        || is_service_env
        || !job.auto_size
        || job.spec.as_ref().is_some_and(|s| !s.sizes_automatically())
        || matches!(
            job.submission,
            Some(SubmissionKind::ReusedSuccess | SubmissionKind::JoinedRunning)
        )
    {
        return;
    }
    for hint in submit_history_hints(&job.recipe, &job.envelope.peak, history) {
        if !job.optimization_hints.iter().any(|h| h.code == hint.code) {
            job.optimization_hints.push(hint);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BacklogOwner<'a> {
    Thread(&'a str),
    Session(&'a str),
    Principal(&'a str),
}

fn backlog_owner<T: QueuedSummary + ?Sized>(job: &T) -> BacklogOwner<'_> {
    if let Some(session) = job.session() {
        if let Some(thread_ref) = session
            .thread_ref
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return BacklogOwner::Thread(thread_ref);
        }
        let session_id = session.id.as_str().trim();
        if !session_id.is_empty() {
            return BacklogOwner::Session(session_id);
        }
    }
    BacklogOwner::Principal(job.principal_id().as_str())
}

fn is_ad_hoc_recipe(recipe: &str) -> bool {
    recipe.is_empty() || recipe == AD_HOC_RECIPE
}

/// Detect per-owner project/recipe queue backlogs where multiple queued jobs
/// from the same thread/session (or principal when no session is attached) are
/// waiting and older ones may be superseded by newer commits.
///
/// Independent threads working on separate branches in the same project do not
/// supersede each other, and a single multi-recipe component submission on one
/// snapshot does not supersede its own sibling recipes.
///
/// Builderella never cancels queued jobs automatically; these hints and
/// warnings give humans and coding LLMs the exact older job IDs to review and
/// optionally prune with `cancel_job` / `bella cancel`.
#[cfg(test)]
pub(crate) fn queue_backlog(
    queued: &[JobView],
    now: UnixMillis,
) -> (Vec<OptimizationHint>, Vec<Warning>) {
    queue_backlog_items(queued, now)
}

pub(crate) fn queue_backlog_items<T: QueuedSummary>(
    queued: &[T],
    now: UnixMillis,
) -> (Vec<OptimizationHint>, Vec<Warning>) {
    let active: Vec<&T> = queued.iter().filter(|j| j.is_active_queued()).collect();
    if active.len() < RECIPE_BACKLOG_THRESHOLD {
        return (Vec::new(), Vec::new());
    }

    type RecipeGroup<'a> = (&'a str, &'a str, BacklogOwner<'a>, Option<&'a str>);
    let mut by_project_recipe: BTreeMap<RecipeGroup<'_>, Vec<&T>> = BTreeMap::new();
    let mut by_project: BTreeMap<(&str, BacklogOwner<'_>), Vec<&T>> = BTreeMap::new();
    for job in active {
        let project = job.project_name();
        let recipe = job.recipe();
        let owner = backlog_owner(job);
        let work_key = if is_ad_hoc_recipe(recipe) {
            let Some(key) = job.work_key() else {
                continue;
            };
            Some(key)
        } else {
            by_project.entry((project, owner)).or_default().push(job);
            None
        };
        by_project_recipe
            .entry((project, recipe, owner, work_key))
            .or_default()
            .push(job);
    }

    let mut hints = Vec::new();
    let mut warnings_out = Vec::new();
    let mut owners_reported_by_recipe = std::collections::BTreeSet::new();

    for ((project, recipe, owner, work_key), mut jobs) in by_project_recipe {
        if jobs.len() < RECIPE_BACKLOG_THRESHOLD {
            continue;
        }
        jobs.sort_by_key(|j| (j.created_at(), j.job_id().as_str()));
        let ad_hoc = is_ad_hoc_recipe(recipe);
        let (oldest, older_ids): (&T, Vec<JobId>) = if ad_hoc {
            // This group runs the same ad-hoc work. Only flag older snapshots.
            let newest_snapshot = jobs[jobs.len() - 1].snapshot_id();
            let older: Vec<&T> = jobs
                .iter()
                .copied()
                .filter(|j| j.snapshot_id() != newest_snapshot)
                .collect();
            let Some(&first) = older.first() else {
                continue;
            };
            (
                first,
                older.into_iter().map(|j| j.job_id().clone()).collect(),
            )
        } else {
            (
                jobs[0],
                jobs[..jobs.len() - 1]
                    .iter()
                    .map(|j| j.job_id().clone())
                    .collect(),
            )
        };
        let wait_str = warnings::duration(now.since(oldest.created_at()));
        let recipe_label = if ad_hoc {
            "ad-hoc".to_string()
        } else {
            format!("`{recipe}`")
        };
        let message = format!(
            "Project `{project}` has {} queued {recipe_label} jobs (oldest waiting {wait_str}); {} older job(s) may be superseded: {}.",
            jobs.len(),
            older_ids.len(),
            format_job_list(&older_ids)
        );
        let action = "Review whether the older queued jobs are from superseded commits and cancel obsolete ones with cancel_job (`bella cancel <id>`) to free queue capacity. Builderella does not cancel them automatically.".to_string();
        hints.push(OptimizationHint {
            code: OptimizationCode::ProjectQueueBacklog,
            severity: OptimizationSeverity::Warning,
            title: format!("Queue backlog: {project} / {recipe}"),
            message: message.clone(),
            action: Some(action.clone()),
            related_jobs: older_ids.clone(),
        });
        warnings_out.push(Warning {
            scope: WarningScope::Fleet,
            code: WarningCode::ProjectQueueBacklog,
            message,
            fix: Some(action),
            jobs: older_ids,
            machines: Vec::new(),
            since: Some(oldest.created_at()),
        });
        if work_key.is_none() {
            owners_reported_by_recipe.insert((project, owner));
        }
    }

    for ((project, owner), mut jobs) in by_project {
        if jobs.len() < PROJECT_BACKLOG_THRESHOLD {
            continue;
        }
        // Only emit a separate project-wide hint if the owner has queued work
        // spanning multiple recipes (so we don't duplicate a single-recipe backlog).
        let unique_recipes: std::collections::BTreeSet<&str> =
            jobs.iter().map(|j| j.recipe()).collect();
        if unique_recipes.len() <= 1 && owners_reported_by_recipe.contains(&(project, owner)) {
            continue;
        }
        jobs.sort_by_key(|j| (j.created_at(), j.job_id().as_str()));
        // A multi-recipe submission on a single snapshot does not supersede its
        // own sibling recipes; only flag older snapshots when the same owner
        // has queued work spanning >= 2 snapshots.
        let newest_snapshot = jobs[jobs.len() - 1].snapshot_id();
        let older_jobs: Vec<&T> = jobs
            .iter()
            .copied()
            .filter(|j| j.snapshot_id() != newest_snapshot)
            .collect();
        let Some(&oldest) = older_jobs.first() else {
            continue;
        };
        let older_ids: Vec<JobId> = older_jobs.into_iter().map(|j| j.job_id().clone()).collect();
        let wait_str = warnings::duration(now.since(oldest.created_at()));
        let message = format!(
            "Project `{project}` has {} jobs queued across {} recipes (oldest waiting {wait_str}); oldest queued: {}.",
            jobs.len(),
            unique_recipes.len(),
            format_job_list(&older_ids)
        );
        let action = "Check if older queued builds for this project are superseded and prune obsolete ones with cancel_job (`bella cancel <id>`). Builderella leaves cancellation to the caller.".to_string();
        hints.push(OptimizationHint {
            code: OptimizationCode::ProjectQueueBacklog,
            severity: OptimizationSeverity::Warning,
            title: format!("Project queue backlog: {project}"),
            message: message.clone(),
            action: Some(action.clone()),
            related_jobs: older_ids.clone(),
        });
        warnings_out.push(Warning {
            scope: WarningScope::Fleet,
            code: WarningCode::ProjectQueueBacklog,
            message,
            fix: Some(action),
            jobs: older_ids,
            machines: Vec::new(),
            since: Some(oldest.created_at()),
        });
    }

    (hints, warnings_out)
}

/// Compute queue backlog hints scoped strictly to `target`'s project and
/// session/thread owner, for per-job `submit` and `explain` responses.
pub(crate) fn queue_backlog_for_job<T: QueuedSummary + Clone>(
    queued: &[T],
    target: &JobView,
    now: UnixMillis,
) -> Vec<OptimizationHint> {
    let owner = backlog_owner(target);
    let scoped: Vec<T> = queued
        .iter()
        .filter(|j| j.project_id() == &target.project_id && backlog_owner(*j) == owner)
        .cloned()
        .collect();
    queue_backlog_items(&scoped, now).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::api::{AttemptView, JobView};
    use bella_core::job::CleanupState;
    use bella_core::protocol::UsageSummary;
    use bella_core::resources::{ResourceEnvelope, ResourceVector};
    use bella_core::{AttemptId, MachineId, PrincipalId, ProjectId};
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;

    fn make_job(seed: &str, project: &str, recipe: &str, phase: &str, age_ms: u64) -> JobView {
        serde_json::from_value(json!({
            "id": JobId::derive(seed.as_bytes()),
            "project_id": ProjectId::derive(project.as_bytes()),
            "project_name": project,
            "principal_id": PrincipalId::derive(b"p"),
            "snapshot_id": "aa".repeat(32),
            "recipe": recipe,
            "priority": "normal",
            "phase": phase,
            "cleanup": "not_started",
            "cancel_requested": false,
            "envelope": ResourceEnvelope::fixed(ResourceVector::new(8000, 8 * GIB, 0)),
            "created_at": NOW - age_ms,
            "updated_at": NOW - age_ms,
            "last_event": 1,
        }))
        .unwrap()
    }

    fn warning_summary(job: JobView, work_key: Option<&str>) -> QueuedWarningSummary {
        QueuedWarningSummary {
            id: job.id,
            project_id: job.project_id,
            project_name: job.project_name,
            principal_id: job.principal_id,
            session: job.session,
            snapshot_id: job.snapshot_id,
            recipe: job.recipe,
            work_key: work_key.map(str::to_owned),
            cancel_requested: job.cancel_requested,
            created_at: job.created_at,
            queued_at: job.created_at,
            queue_reason: job.queue_reason,
        }
    }

    #[test]
    fn only_successful_runs_get_downward_sizing_hints() {
        let mut job = make_job("a", "Nessie", "admin-build", "executing", 60_000);
        job.cache_status = Some(CacheStatus::Uncached);
        job.attempts.push(AttemptView {
            id: AttemptId::derive(b"att"),
            generation: 1,
            machine_id: MachineId::derive(b"m"),
            machine_name: "server1".into(),
            phase: JobPhase::Executing,
            outcome: None,
            cleanup: CleanupState::NotStarted,
            uncertain: false,
            start_committed: true,
            reserved: ResourceVector::new(8000, 8 * GIB, 0),
            usage: Some(UsageSummary {
                cpu_time_ms: 40_000, // 40s CPU over 40s wall = 1.0 CPU of 8.0 reserved (12%)
                memory_current_bytes: 512 * MIB,
                memory_peak_bytes: GIB, // 1 GiB of 8 GiB reserved (12%)
                processes: 0,
                disk_bytes: 0,
                ..UsageSummary::default()
            }),
            offered_at: UnixMillis(NOW - 50_000),
            started_at: Some(UnixMillis(NOW - 45_000)),
            exited_at: None,
            released_at: None,
            release_reason: None,
            rejection_detail: None,
            quarantine_reason: None,
            steps: vec![],
        });

        annotate_job(&mut job, UnixMillis(NOW));
        assert!(
            !job.optimization_hints.iter().any(|hint| matches!(
                hint.code,
                OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
            )),
            "partial usage cannot justify cutting the reservation"
        );

        let failure = Outcome::Failed {
            step: Some("compile".into()),
            exit_code: Some(1),
        };
        job.phase = JobPhase::Finished;
        job.outcome = Some(failure.clone());
        job.cleanup = CleanupState::Released;
        let attempt = &mut job.attempts[0];
        attempt.phase = JobPhase::Finished;
        attempt.outcome = Some(failure);
        attempt.cleanup = CleanupState::Released;
        attempt.exited_at = Some(UnixMillis(NOW - 5_000));
        attempt.released_at = Some(UnixMillis(NOW - 4_000));

        annotate_job(&mut job, UnixMillis(NOW));
        assert!(
            !job.optimization_hints.iter().any(|hint| matches!(
                hint.code,
                OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
            )),
            "a failed run may have skipped expensive work"
        );

        job.outcome = Some(Outcome::Succeeded);
        job.attempts[0].outcome = Some(Outcome::Succeeded);
        annotate_job(&mut job, UnixMillis(NOW));
        let codes: Vec<_> = job.optimization_hints.iter().map(|h| h.code).collect();
        let cache_hint = job
            .optimization_hints
            .iter()
            .find(|hint| hint.code == OptimizationCode::UncachedBuild)
            .unwrap();
        assert_eq!(cache_hint.severity, OptimizationSeverity::Info);
        assert_eq!(cache_hint.title, "No Builderella-managed cache");
        assert!(
            cache_hint
                .message
                .contains("Build tools may reuse their own caches")
        );
        assert!(
            codes.contains(&OptimizationCode::OverreservedMemory),
            "{codes:?}"
        );
        assert!(
            codes.contains(&OptimizationCode::OverreservedCpu),
            "{codes:?}"
        );
    }

    #[test]
    fn names_cold_slots_when_other_workspace_caches_are_warm() {
        let mut job = make_job("a", "nessie", "admin-typecheck", "executing", 60_000);
        job.cache_status = Some(CacheStatus::WarmCache);
        job.attempts.push(
            serde_json::from_value(json!({
                "id": AttemptId::derive(b"att"),
                "generation": 1,
                "machine_id": MachineId::derive(b"m"),
                "machine_name": "minis",
                "phase": "executing",
                "cleanup": "not_started",
                "uncertain": false,
                "start_committed": true,
                "reserved": ResourceVector::new(2000, 8 * GIB, 0),
                "usage": UsageSummary {
                    warm_caches: vec!["node-modules".into()],
                    cold_caches: vec!["turbo".into()],
                    ..UsageSummary::default()
                },
                "offered_at": NOW - 50_000,
                "started_at": NOW - 45_000,
            }))
            .unwrap(),
        );

        annotate_job(&mut job, UnixMillis(NOW));

        let hint = job
            .optimization_hints
            .iter()
            .find(|hint| hint.code == OptimizationCode::ColdCachePrime)
            .unwrap();
        assert_eq!(
            hint.message,
            "These workspace caches started empty on this machine: turbo."
        );
        assert_eq!(job.cache_status, Some(CacheStatus::WarmCache));
    }

    #[test]
    fn a_job_that_took_more_than_it_asked_for_says_what_to_change() {
        let mut job = make_job("a", "app", "build", "executing", 60_000);
        job.envelope = ResourceEnvelope::fixed(ResourceVector::new(1000, 2 * GIB, 0));
        // What was reserved for it says nothing about what it asked for.
        job.attempts.push(
            serde_json::from_value(json!({
                "id": AttemptId::derive(b"att"),
                "generation": 1,
                "machine_id": MachineId::derive(b"m"),
                "machine_name": "server1",
                "phase": "executing",
                "cleanup": "not_started",
                "uncertain": false,
                "start_committed": true,
                "reserved": ResourceVector::new(1000, 8 * GIB, 0),
                "usage": UsageSummary {
                    memory_peak_bytes: 5 * GIB,
                    ..UsageSummary::default()
                },
                "offered_at": NOW - 50_000,
                "started_at": NOW - 45_000,
            }))
            .unwrap(),
        );
        annotate_job(&mut job, UnixMillis(NOW));
        let hint = job
            .optimization_hints
            .iter()
            .find(|hint| hint.code == OptimizationCode::UnderreservedMemory)
            .unwrap();
        assert!(hint.message.contains("5.0 GiB with 2.0 GiB reserved"));
        assert!(hint.action.as_ref().unwrap().contains("~5.5 GiB"));

        job.envelope = ResourceEnvelope::fixed(ResourceVector::new(1000, 5 * GIB, 0));
        annotate_job(&mut job, UnixMillis(NOW));
        assert!(
            !job.optimization_hints
                .iter()
                .any(|hint| hint.code == OptimizationCode::UnderreservedMemory)
        );
    }

    #[test]
    fn auto_grown_reservation_does_not_trigger_false_overreserved_hint() {
        let mut job = make_job("grown", "nessie", "mobile-ios-app", "finished", 60_000);
        job.envelope = ResourceEnvelope::fixed(ResourceVector::new(2000, 8 * GIB, 0));
        job.outcome = Some(Outcome::Succeeded);
        job.cleanup = CleanupState::Released;
        job.attempts.push(AttemptView {
            id: AttemptId::derive(b"att-grown"),
            generation: 1,
            machine_id: MachineId::derive(b"m"),
            machine_name: "dictator".into(),
            phase: JobPhase::Finished,
            outcome: Some(Outcome::Succeeded),
            cleanup: CleanupState::Released,
            uncertain: false,
            start_committed: true,
            // Builderella historically grew memory from 8 GiB to 20.5 GiB
            // (and suppose CPU from 2 to 8). Actual usage is healthy against
            // what builderella.toml declared (5.3 GiB / 8 GiB = 66%, 1.0 / 2.0 = 50%).
            reserved: ResourceVector::new(8000, 20 * GIB + 512 * MIB, 0),
            usage: Some(UsageSummary {
                cpu_time_ms: 40_000,
                memory_current_bytes: 0,
                memory_peak_bytes: 5 * GIB + 310 * MIB,
                processes: 0,
                disk_bytes: 0,
                ..UsageSummary::default()
            }),
            offered_at: UnixMillis(NOW - 50_000),
            started_at: Some(UnixMillis(NOW - 45_000)),
            exited_at: Some(UnixMillis(NOW - 5_000)),
            released_at: Some(UnixMillis(NOW - 4_000)),
            release_reason: None,
            rejection_detail: None,
            quarantine_reason: None,
            steps: vec![],
        });

        annotate_job(&mut job, UnixMillis(NOW));
        assert!(
            !job.optimization_hints.iter().any(|hint| matches!(
                hint.code,
                OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
            )),
            "auto-grown attempt reservation should not trigger shrink advice when usage fits declared envelope: {:?}",
            job.optimization_hints
        );

        // When peak usage is genuinely below 35% of the declared 8 GiB envelope,
        // the hint still fires against the declared 8 GiB rather than the grown 20.5 GiB.
        job.attempts[0].usage.as_mut().unwrap().memory_peak_bytes = GIB;
        annotate_job(&mut job, UnixMillis(NOW));
        let mem = job
            .optimization_hints
            .iter()
            .find(|hint| hint.code == OptimizationCode::OverreservedMemory)
            .expect("expected OverreservedMemory when peak is well below declared memory");
        assert!(
            mem.message.contains("1.0 GiB of 8.0 GiB reserved (12%)"),
            "{}",
            mem.message
        );
    }

    #[test]
    fn detects_project_recipe_queue_backlog_and_names_older_jobs() {
        let older1 = make_job("old1", "Nessie", "mobile-ios-app", "queued", 600_000);
        let older2 = make_job("old2", "Nessie", "mobile-ios-app", "queued", 300_000);
        let newest = make_job("new1", "Nessie", "mobile-ios-app", "queued", 10_000);
        let other = make_job("other", "HorseLife", "windows-game", "queued", 60_000);

        let (hints, warns) = queue_backlog(
            &[newest.clone(), older2.clone(), older1.clone(), other],
            UnixMillis(NOW),
        );
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].code, OptimizationCode::ProjectQueueBacklog);
        assert_eq!(
            hints[0].related_jobs,
            vec![older1.id.clone(), older2.id.clone()]
        );
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].code, WarningCode::ProjectQueueBacklog);
        assert_eq!(warns[0].jobs, vec![older1.id, older2.id]);
    }

    #[test]
    fn submit_history_hints_advise_from_past_utilization_and_respect_safety_guards() {
        let mut job = make_job("sub1", "Nessie", "admin-build", "queued", 1_000);
        let history = UtilizationHistory {
            completed_runs: 3,
            memory_samples: 3,
            last_memory_peak_bytes: Some(GIB),
            median_memory_peak_bytes: GIB + 512 * MIB,
            high_memory_peak_bytes: 2 * GIB,
            exhausted_memory_limit_bytes: 0,
            cpu_samples: 3,
            last_avg_cpu_milli: Some(600),
            median_avg_cpu_milli: 800,
            high_avg_cpu_milli: 1000,
            any_timed_out: false,
        };
        annotate_submit_history(&mut job, &history);
        let mem = job
            .optimization_hints
            .iter()
            .find(|h| h.code == OptimizationCode::OverreservedMemory)
            .expect("expected memory advice");
        assert!(
            mem.message.contains("Last 3 runs of recipe `admin-build`"),
            "{}",
            mem.message
        );
        assert!(mem.message.contains("25%"), "{}", mem.message);
        assert!(
            mem.action
                .as_deref()
                .unwrap_or("")
                .contains("For the next run"),
            "{:?}",
            mem.action
        );
        let cpu = job
            .optimization_hints
            .iter()
            .find(|h| h.code == OptimizationCode::OverreservedCpu)
            .expect("expected cpu advice");
        assert!(
            cpu.message.contains("Last 3 runs of recipe `admin-build`"),
            "{}",
            cpu.message
        );
        assert!(cpu.message.contains("12%"), "{}", cpu.message);

        // Exhaustion suppresses memory shrink advice; timeout suppresses CPU shrink advice.
        let mut guarded = make_job("sub2", "Nessie", "admin-build", "queued", 1_000);
        let guarded_history = UtilizationHistory {
            exhausted_memory_limit_bytes: 4 * GIB,
            any_timed_out: true,
            ..history
        };
        annotate_submit_history(&mut guarded, &guarded_history);
        assert!(guarded.optimization_hints.is_empty());

        // Right-sized reservation produces no over-reservation hints.
        let mut sized = make_job("sub3", "Nessie", "admin-build", "queued", 1_000);
        sized.envelope = ResourceEnvelope::fixed(ResourceVector::new(2000, 3 * GIB, 0));
        annotate_submit_history(&mut sized, &history);
        assert!(sized.optimization_hints.is_empty());

        // Bimodal warm/cold spread suppresses submit-time shrink advice.
        let mut bimodal = make_job("sub4", "HorseLife", "windows-game", "queued", 1_000);
        bimodal.envelope = ResourceEnvelope::fixed(ResourceVector::new(16_000, 32 * GIB, 0));
        let bimodal_history = UtilizationHistory {
            completed_runs: 10,
            memory_samples: 10,
            last_memory_peak_bytes: Some(1600 * MIB),
            median_memory_peak_bytes: 1600 * MIB,
            high_memory_peak_bytes: 8 * GIB,
            exhausted_memory_limit_bytes: 0,
            cpu_samples: 10,
            last_avg_cpu_milli: Some(500),
            median_avg_cpu_milli: 500,
            high_avg_cpu_milli: 4000,
            any_timed_out: false,
        };
        annotate_submit_history(&mut bimodal, &bimodal_history);
        assert!(bimodal.optimization_hints.is_empty());
    }

    #[test]
    fn flags_single_host_pin_without_loaded_spec() {
        let mut job = make_job("pin1", "nessie", "calendar-check", "queued", 30_000);
        job.spec = None;
        job.pinned_machine = Some("server1".into());
        annotate_job(&mut job, UnixMillis(NOW));
        let pin = job
            .optimization_hints
            .iter()
            .find(|h| h.code == OptimizationCode::SingleHostPin)
            .expect("single_host_pin hint should appear on list views");
        assert!(pin.message.contains("server1"), "{}", pin.message);
    }

    fn with_session(
        mut job: JobView,
        session_seed: &str,
        thread_ref: Option<&str>,
        snap_byte: u8,
    ) -> JobView {
        use bella_core::api::SessionInfo;
        use bella_core::ids::{Digest, SessionId, SnapshotId};
        job.session = Some(SessionInfo {
            id: SessionId::derive(session_seed.as_bytes()),
            label: None,
            agent: Some("mcp".into()),
            origin_machine: Some("Minis".into()),
            thread_ref: thread_ref.map(str::to_string),
        });
        job.snapshot_id = SnapshotId(Digest::of_bytes(&[snap_byte]));
        job
    }

    #[test]
    fn queue_backlog_ignores_independent_threads_and_single_snapshot_batches() {
        // 5 independent PR threads each queuing `erp/check` must NOT look superseded.
        let threads: Vec<JobView> = (0..5)
            .map(|i| {
                with_session(
                    make_job(
                        &format!("pr{i}"),
                        "erp",
                        "check",
                        "queued",
                        60_000 * (5 - i),
                    ),
                    &format!("ses-{i}"),
                    Some(&format!("t3:thread-{i}")),
                    0x10 + i as u8,
                )
            })
            .collect();
        let (hints, warns) = queue_backlog(&threads, UnixMillis(NOW));
        assert!(
            hints.is_empty(),
            "independent threads should not warn: {hints:?}"
        );
        assert!(
            warns.is_empty(),
            "independent threads should not warn: {warns:?}"
        );

        // One thread queuing 5 distinct recipes on ONE snapshot (component build)
        // must NOT look superseded either.
        let batch: Vec<JobView> = ["types", "api", "admin", "worker", "lint"]
            .iter()
            .enumerate()
            .map(|(i, recipe)| {
                with_session(
                    make_job(
                        &format!("b{i}"),
                        "nessie",
                        recipe,
                        "queued",
                        30_000 - i as u64 * 1_000,
                    ),
                    "ses-batch",
                    Some("t3:batch-thread"),
                    0xaa,
                )
            })
            .collect();
        let (hints, warns) = queue_backlog(&batch, UnixMillis(NOW));
        assert!(
            hints.is_empty(),
            "single-snapshot component batch should not warn: {hints:?}"
        );
        assert!(
            warns.is_empty(),
            "single-snapshot component batch should not warn: {warns:?}"
        );

        // Parallel ad-hoc commands from one thread on the SAME snapshot do not trigger.
        let adhoc_same_snap = [
            with_session(
                make_job("ah1", "erp", "(ad-hoc)", "queued", 60_000),
                "ses-ah",
                Some("t3:ah"),
                0xbb,
            ),
            with_session(
                make_job("ah2", "erp", "(ad-hoc)", "queued", 50_000),
                "ses-ah",
                Some("t3:ah"),
                0xbb,
            ),
        ];
        let adhoc_same_snap = adhoc_same_snap.map(|job| warning_summary(job, Some("test")));
        let (hints, warns) = queue_backlog_items(&adhoc_same_snap, UnixMillis(NOW));
        assert!(
            hints.is_empty(),
            "same-snapshot ad-hoc commands should not warn: {hints:?}"
        );
        assert!(warns.is_empty());
    }

    #[test]
    fn queue_backlog_flags_same_thread_across_sessions_and_isolates_per_job_hints() {
        // Same thread_ref reconnects with a new session ID and submits a newer commit
        // of `erp/check`; another thread on `erp` and another project `erp-demo` stay unaffected.
        let old_check = with_session(
            make_job("old-chk", "erp", "check", "queued", 180_000),
            "ses-a1",
            Some("t3:thread-a"),
            0x01,
        );
        let new_check = with_session(
            make_job("new-chk", "erp", "check", "queued", 10_000),
            "ses-a2",
            Some("t3:thread-a"),
            0x02,
        );
        let peer_thread = with_session(
            make_job("peer-chk", "erp", "check", "queued", 120_000),
            "ses-b1",
            Some("t3:thread-b"),
            0x03,
        );
        let prefix_project = with_session(
            make_job("demo-chk", "erp-demo", "check", "queued", 90_000),
            "ses-a1",
            Some("t3:thread-a"),
            0x04,
        );

        let all = vec![
            old_check.clone(),
            new_check.clone(),
            peer_thread.clone(),
            prefix_project.clone(),
        ];
        let (hints, warns) = queue_backlog(&all, UnixMillis(NOW));
        assert_eq!(hints.len(), 1, "{hints:?}");
        assert_eq!(hints[0].related_jobs, vec![old_check.id.clone()]);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert_eq!(warns[0].jobs, vec![old_check.id.clone()]);

        // Per-job lookup surfaces the backlog only to thread-a on `erp`, not to
        // thread-b or `erp-demo`.
        assert_eq!(
            queue_backlog_for_job(&all, &new_check, UnixMillis(NOW)).len(),
            1
        );
        assert!(queue_backlog_for_job(&all, &peer_thread, UnixMillis(NOW)).is_empty());
        assert!(queue_backlog_for_job(&all, &prefix_project, UnixMillis(NOW)).is_empty());

        // Ad-hoc jobs across two snapshots from the same thread flag only the older snapshot.
        let ah_old = with_session(
            make_job("ah-old", "erp", "(ad-hoc)", "queued", 120_000),
            "ses-ah",
            Some("t3:thread-ah"),
            0x21,
        );
        let ah_new1 = with_session(
            make_job("ah-new1", "erp", "(ad-hoc)", "queued", 20_000),
            "ses-ah",
            Some("t3:thread-ah"),
            0x22,
        );
        let ah_new2 = with_session(
            make_job("ah-new2", "erp", "(ad-hoc)", "queued", 10_000),
            "ses-ah",
            Some("t3:thread-ah"),
            0x22,
        );
        let older_id = ah_old.id.clone();
        let queued = [
            warning_summary(ah_old, Some("test")),
            warning_summary(ah_new1, Some("test")),
            warning_summary(ah_new2, Some("build")),
        ];
        let (hints, _) = queue_backlog_items(&queued, UnixMillis(NOW));
        assert_eq!(hints.len(), 1, "{hints:?}");
        assert_eq!(hints[0].related_jobs, vec![older_id]);
    }

    #[test]
    fn unrelated_ad_hoc_commands_on_different_snapshots_do_not_suggest_pruning() {
        let queued: Vec<_> = (0..PROJECT_BACKLOG_THRESHOLD)
            .map(|i| {
                let work_key = format!("command-{i}");
                let job = with_session(
                    make_job(
                        &work_key,
                        "nessie",
                        AD_HOC_RECIPE,
                        "queued",
                        30_000 - i as u64,
                    ),
                    "same-session",
                    Some("t3:same-thread"),
                    u8::try_from(i).unwrap(),
                );
                warning_summary(job, Some(&work_key))
            })
            .collect();
        let (hints, warns) = queue_backlog_items(&queued, UnixMillis(NOW));
        assert!(hints.is_empty(), "{hints:?}");
        assert!(warns.is_empty(), "{warns:?}");
    }

    #[test]
    fn multi_recipe_project_backlog_names_only_older_snapshot_jobs() {
        let mut jobs = Vec::new();
        let mut older_snap_ids = Vec::new();
        for (i, recipe) in ["r1", "r2", "r3"].iter().enumerate() {
            let j = with_session(
                make_job(
                    &format!("old-{i}"),
                    "nessie",
                    recipe,
                    "queued",
                    300_000 - i as u64 * 1_000,
                ),
                "ses-m",
                Some("t3:multi"),
                0x31,
            );
            older_snap_ids.push(j.id.clone());
            jobs.push(j);
        }
        for (i, recipe) in ["r4", "r5"].iter().enumerate() {
            jobs.push(with_session(
                make_job(
                    &format!("new-{i}"),
                    "nessie",
                    recipe,
                    "queued",
                    20_000 - i as u64 * 1_000,
                ),
                "ses-m",
                Some("t3:multi"),
                0x32,
            ));
        }
        let (hints, warns) = queue_backlog(&jobs, UnixMillis(NOW));
        assert_eq!(hints.len(), 1, "{hints:?}");
        assert_eq!(hints[0].related_jobs, older_snap_ids);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert_eq!(warns[0].jobs, older_snap_ids);
    }

    #[test]
<<<<<<< HEAD
    fn skips_uncached_hint_for_short_runs_and_keeps_it_for_queued_or_longer_runs() {
        let make_attempt =
            |phase: JobPhase, started_offset: u64, exited_offset: Option<u64>| AttemptView {
                id: AttemptId::derive(b"att-short"),
                generation: 1,
                machine_id: MachineId::derive(b"m"),
                machine_name: "server1".into(),
                phase,
                outcome: exited_offset.map(|_| Outcome::Succeeded),
                cleanup: if exited_offset.is_some() {
                    CleanupState::Released
                } else {
                    CleanupState::NotStarted
                },
                uncertain: false,
                start_committed: true,
                reserved: ResourceVector::new(2000, 2 * GIB, 0),
                usage: Some(UsageSummary::default()),
                offered_at: UnixMillis(NOW - started_offset - 500),
                started_at: Some(UnixMillis(NOW - started_offset)),
                exited_at: exited_offset.map(|o| UnixMillis(NOW - o)),
                released_at: exited_offset.map(|o| UnixMillis(NOW - o)),
                release_reason: None,
                rejection_detail: None,
                quarantine_reason: None,
                steps: vec![],
            };

        // Fast finished check (270ms): should not warn about missing workspace caches.
        let mut fast_done = make_job("fast-done", "app", "upload-checks", "finished", 5_000);
        fast_done.cache_status = Some(CacheStatus::Uncached);
        fast_done.outcome = Some(Outcome::Succeeded);
        fast_done.cleanup = CleanupState::Released;
        fast_done
            .attempts
            .push(make_attempt(JobPhase::Finished, 1_270, Some(1_000)));
        annotate_job(&mut fast_done, UnixMillis(NOW));
        assert!(
            !fast_done
=======
    fn daemon_delegated_jobs_skip_uncached_build_warning() {
        use bella_core::job::JobSpec;
        use bella_core::platform::CapabilityRequirement;
        use std::collections::BTreeMap;

        // List-view job (`spec: None`) with `delegates_to_daemon = true` suppresses UncachedBuild.
        let mut list_docker = make_job(
            "docker-list",
            "nessie",
            "prod-image-web",
            "finished",
            90_000,
        );
        list_docker.cache_status = Some(CacheStatus::Uncached);
        list_docker.delegates_to_daemon = true;
        list_docker.auto_size = false;
        list_docker.outcome = Some(Outcome::Succeeded);
        list_docker.cleanup = CleanupState::Released;
        annotate_job(&mut list_docker, UnixMillis(NOW));
        assert!(
            !list_docker
>>>>>>> 28cf394 (fix(optimize,reports): skip UncachedBuild warnings for daemon-delegated jobs)
                .optimization_hints
                .iter()
                .any(|h| h.code == OptimizationCode::UncachedBuild),
            "{:?}",
<<<<<<< HEAD
            fast_done.optimization_hints
        );

        // Freshly started executing job (3s): waits until threshold before warning.
        let mut early_exec = make_job("early-exec", "app", "upload-checks", "executing", 4_000);
        early_exec.cache_status = Some(CacheStatus::Uncached);
        early_exec
            .attempts
            .push(make_attempt(JobPhase::Executing, 3_000, None));
        annotate_job(&mut early_exec, UnixMillis(NOW));
        assert!(
            !early_exec
=======
            list_docker.optimization_hints
        );

        // Detail-view job whose spec requires `docker` also suppresses UncachedBuild.
        let mut detail_docker = make_job(
            "docker-detail",
            "auditor",
            "tool-images",
            "finished",
            90_000,
        );
        detail_docker.cache_status = Some(CacheStatus::Uncached);
        let mut spec: JobSpec = serde_json::from_value(json!({
            "recipe": "tool-images",
            "recipe_digest": "bb".repeat(32),
            "steps": [{
                "name": "main",
                "kind": "task",
                "command": { "type": "shell", "script": "docker build ." }
            }],
            "envelope": ResourceEnvelope::fixed(ResourceVector::new(2000, 4 * GIB, 0)),
            "max_attempts": 1,
            "timeout_secs": 1800,
            "cleanup_timeout_secs": 60
        }))
        .unwrap();
        spec.compatibility.requires.push(CapabilityRequirement {
            name: "docker".into(),
            version: None,
            attributes: BTreeMap::new(),
        });
        detail_docker.spec = Some(spec);
        annotate_job(&mut detail_docker, UnixMillis(NOW));
        assert!(
            !detail_docker
>>>>>>> 28cf394 (fix(optimize,reports): skip UncachedBuild warnings for daemon-delegated jobs)
                .optimization_hints
                .iter()
                .any(|h| h.code == OptimizationCode::UncachedBuild),
            "{:?}",
<<<<<<< HEAD
            early_exec.optimization_hints
        );

        // Longer executing job (12s): emits UncachedBuild warning.
        let mut long_exec = make_job("long-exec", "app", "build", "executing", 13_000);
        long_exec.cache_status = Some(CacheStatus::Uncached);
        long_exec
            .attempts
            .push(make_attempt(JobPhase::Executing, 12_000, None));
        annotate_job(&mut long_exec, UnixMillis(NOW));
        assert!(
            long_exec
=======
            detail_docker.optimization_hints
        );

        // A non-daemon uncached job still emits UncachedBuild.
        let mut plain = make_job("plain-uncached", "nessie", "t3-check", "finished", 90_000);
        plain.cache_status = Some(CacheStatus::Uncached);
        annotate_job(&mut plain, UnixMillis(NOW));
        assert!(
            plain
>>>>>>> 28cf394 (fix(optimize,reports): skip UncachedBuild warnings for daemon-delegated jobs)
                .optimization_hints
                .iter()
                .any(|h| h.code == OptimizationCode::UncachedBuild),
            "{:?}",
<<<<<<< HEAD
            long_exec.optimization_hints
        );

        // Queued uncached job (no attempt started yet): keeps UncachedBuild advisory.
        let mut queued = make_job("queued-uncached", "app", "build", "queued", 1_000);
        queued.cache_status = Some(CacheStatus::Uncached);
        annotate_job(&mut queued, UnixMillis(NOW));
        assert!(
            queued
                .optimization_hints
                .iter()
                .any(|h| h.code == OptimizationCode::UncachedBuild),
            "{:?}",
            queued.optimization_hints
=======
            plain.optimization_hints
>>>>>>> 28cf394 (fix(optimize,reports): skip UncachedBuild warnings for daemon-delegated jobs)
        );
    }
}
