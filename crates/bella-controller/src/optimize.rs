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
    CacheStatus, JobView, OptimizationCode, OptimizationHint, OptimizationSeverity, SubmissionKind,
    Warning, WarningCode, WarningScope,
};
use bella_core::defaults::{GIB, MIB};
use bella_core::ids::JobId;
use bella_core::job::{JobPhase, Outcome};
use bella_core::platform::PlacementChoice;
use std::collections::BTreeMap;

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

    // 1. Caching visibility & guidance.
    if !is_cancelled_or_rejected && !is_service_env {
        match job.cache_status {
            Some(CacheStatus::Uncached) => {
                let verb = if job.phase == JobPhase::Queued {
                    "is queued"
                } else if job.phase.is_terminal() {
                    "ran"
                } else {
                    "is running"
                };
                hints.push(OptimizationHint {
                    code: OptimizationCode::UncachedBuild,
                    severity: OptimizationSeverity::Warning,
                    title: "No build cache".into(),
                    message: format!(
                        "This job {verb} without result caching (`cacheable=true`) or persistent workspace caches (`caches`)."
                    ),
                    action: Some(
                        "Pass `cacheable: true` with a pinned `cache_context` for reproducible outputs, and declare `caches = [{ name = \"...\", path = \"...\" }]` in builderella.toml for heavy build directories (for example `target`, `DerivedData`, `node_modules`, or `Intermediate`).".into(),
                    ),
                    related_jobs: Vec::new(),
                });
            }
            Some(CacheStatus::ColdCache) => {
                if let Some(usage) = current.and_then(|a| a.usage.as_ref())
                    && !usage.cold_caches.is_empty()
                {
                    hints.push(OptimizationHint {
                        code: OptimizationCode::ColdCachePrime,
                        severity: OptimizationSeverity::Info,
                        title: "Cold workspace cache".into(),
                        message: format!(
                            "Workspace cache(s) [{}] started empty on this machine and are priming; subsequent runs on the same host will reuse them.",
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

    // 2. Memory and CPU over-reservation detection.
    if let Some(attempt) = current
        && let Some(usage) = attempt.usage.as_ref()
        && let Some(started_at) = attempt.started_at
        && !is_cancelled_or_rejected
    {
        let end = attempt.exited_at.unwrap_or(now);
        let wall_ms = end.0.saturating_sub(started_at.0);
        let res_mem = attempt.reserved.memory_bytes;
        if wall_ms >= MEM_EFFICIENCY_MIN_WALL_MS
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

        let res_cpu = attempt.reserved.cpu_milli;
        if wall_ms >= CPU_EFFICIENCY_MIN_WALL_MS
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
            message: format!(
                "Pinned to machine `{machine}`; cannot distribute across idle peers."
            ),
            action: Some(
                "Remove `--machine` / `machine` unless local hardware or signing requires that exact host; use `hosts` or `platform` instead.".into(),
            ),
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

/// Detect project/recipe queue backlogs where multiple queued jobs from the
/// same project (especially the same recipe) are waiting and older ones may be
/// superseded by newer commits.
///
/// Builderella never cancels queued jobs automatically; these hints and
/// warnings give humans and coding LLMs the exact older job IDs to review and
/// optionally prune with `cancel_job` / `bella cancel`.
pub(crate) fn queue_backlog(
    queued: &[JobView],
    now: UnixMillis,
) -> (Vec<OptimizationHint>, Vec<Warning>) {
    let active: Vec<&JobView> = queued
        .iter()
        .filter(|j| j.phase == JobPhase::Queued && !j.cancel_requested)
        .collect();
    if active.len() < RECIPE_BACKLOG_THRESHOLD {
        return (Vec::new(), Vec::new());
    }

    let mut by_project_recipe: BTreeMap<(&str, &str), Vec<&JobView>> = BTreeMap::new();
    let mut by_project: BTreeMap<&str, Vec<&JobView>> = BTreeMap::new();
    for job in &active {
        by_project_recipe
            .entry((job.project_name.as_str(), job.recipe.as_str()))
            .or_default()
            .push(*job);
        by_project
            .entry(job.project_name.as_str())
            .or_default()
            .push(*job);
    }

    let mut hints = Vec::new();
    let mut warnings_out = Vec::new();
    let mut projects_reported_by_recipe = std::collections::BTreeSet::new();

    for ((project, recipe), mut jobs) in by_project_recipe {
        if jobs.len() < RECIPE_BACKLOG_THRESHOLD {
            continue;
        }
        jobs.sort_by_key(|j| (j.created_at, j.id.as_str()));
        let oldest = jobs[0];
        let older_ids: Vec<JobId> = jobs[..jobs.len() - 1]
            .iter()
            .map(|j| j.id.clone())
            .collect();
        let wait_str = warnings::duration(now.since(oldest.created_at));
        let recipe_label = if recipe.is_empty() || recipe == "(ad-hoc)" {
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
            since: Some(oldest.created_at),
        });
        projects_reported_by_recipe.insert(project);
    }

    for (project, mut jobs) in by_project {
        if jobs.len() < PROJECT_BACKLOG_THRESHOLD {
            continue;
        }
        // Only emit a separate project-wide hint if the project has queued work
        // spanning multiple recipes (so we don't duplicate a single-recipe backlog).
        let unique_recipes: std::collections::BTreeSet<&str> =
            jobs.iter().map(|j| j.recipe.as_str()).collect();
        if unique_recipes.len() <= 1 && projects_reported_by_recipe.contains(project) {
            continue;
        }
        jobs.sort_by_key(|j| (j.created_at, j.id.as_str()));
        let oldest = jobs[0];
        let older_ids: Vec<JobId> = jobs[..jobs.len() - 1]
            .iter()
            .map(|j| j.id.clone())
            .collect();
        let wait_str = warnings::duration(now.since(oldest.created_at));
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
            since: Some(oldest.created_at),
        });
    }

    (hints, warnings_out)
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

    #[test]
    fn flags_uncached_and_overreserved_cpu_and_memory() {
        let mut job = make_job("a", "Nessie", "admin-build", "finished", 60_000);
        job.cache_status = Some(CacheStatus::Uncached);
        job.outcome = Some(Outcome::Succeeded);
        job.cleanup = CleanupState::Released;
        job.attempts.push(AttemptView {
            id: AttemptId::derive(b"att"),
            generation: 1,
            machine_id: MachineId::derive(b"m"),
            machine_name: "server1".into(),
            phase: JobPhase::Finished,
            outcome: Some(Outcome::Succeeded),
            cleanup: CleanupState::Released,
            uncertain: false,
            start_committed: true,
            reserved: ResourceVector::new(8000, 8 * GIB, 0),
            usage: Some(UsageSummary {
                cpu_time_ms: 40_000, // 40s CPU over 40s wall = 1.0 CPU of 8.0 reserved (12%)
                memory_current_bytes: 512 * MIB,
                memory_peak_bytes: GIB, // 1 GiB of 8 GiB reserved (12%)
                processes: 0,
                disk_bytes: 0,
                warm_caches: vec![],
                cold_caches: vec![],
            }),
            offered_at: UnixMillis(NOW - 50_000),
            started_at: Some(UnixMillis(NOW - 45_000)),
            exited_at: Some(UnixMillis(NOW - 5_000)),
            released_at: Some(UnixMillis(NOW - 4_000)),
            quarantine_reason: None,
            steps: vec![],
        });

        annotate_job(&mut job, UnixMillis(NOW));
        let codes: Vec<_> = job.optimization_hints.iter().map(|h| h.code).collect();
        assert!(
            codes.contains(&OptimizationCode::UncachedBuild),
            "{codes:?}"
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
}
