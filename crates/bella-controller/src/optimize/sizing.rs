//! Reductions use complete observations. A live high-water mark can prove
//! an excess, but can never prove how much headroom the job will need.
use crate::warnings::duration;
use bella_core::api::{
    CacheStatus, JobView, OptimizationCode, OptimizationHint, OptimizationSeverity,
};
use bella_core::defaults::{GIB, MIB};
use bella_core::job::is_ad_hoc_recipe;
use bella_core::resources::ResourceVector;
use bella_ledger::{UtilizationHistory, observation::Observation, profile::sizing};
use std::time::Duration;

#[derive(Clone, Copy)]
enum Resource {
    Memory,
    Cpu,
}
use Resource::*;

struct PriorRuns<'a> {
    label: &'a str,
    count: usize,
    median: u64,
    last: Option<u64>,
}

impl Resource {
    fn display(self, value: u64) -> String {
        match self {
            // Show a quarter-GiB recommendation exactly. Rounding down
            // would undo part of the scheduler's headroom.
            Memory if value >= GIB && value % (GIB / 2) == GIB / 4 => {
                format!("{:.2} GiB", value as f64 / GIB as f64)
            }
            Memory if value >= GIB => format!("{:.1} GiB", value as f64 / GIB as f64),
            Memory => format!("{} MiB", value.div_ceil(MIB)),
            Cpu if value.is_multiple_of(1000) => (value / 1000).to_string(),
            Cpu => format!("{:.1}", value as f64 / 1000.0),
        }
    }

    fn reduction(
        self,
        used: u64,
        reserved: u64,
        past: Option<PriorRuns<'_>>,
    ) -> Option<OptimizationHint> {
        // Only interrupt the user for a substantial difference. The actual
        // target, including its safety floor, is the scheduler's calculation.
        let percentage = u128::from(used) * 100;
        let (code, title, setting, suggested) = match self {
            Memory if reserved >= 2 * GIB && percentage < u128::from(reserved) * 40 => (
                OptimizationCode::OverreservedMemory,
                "Over-reserved memory",
                "memory",
                sizing::reduced_memory(used, reserved)?,
            ),
            Cpu if reserved >= 2000 && percentage < u128::from(reserved) * 35 => (
                OptimizationCode::OverreservedCpu,
                "Under-utilized CPU",
                "cpu",
                sizing::reduced_cpu(used, reserved)?,
            ),
            _ => return None,
        };
        let pct = percentage / u128::from(reserved);
        let (used, reserved, suggested) = (
            self.display(used),
            self.display(reserved),
            self.display(suggested),
        );
        let (title, message) = match past {
            None => (
                title.into(),
                match self {
                    Memory => format!("Peak memory was {used} of {reserved} reserved ({pct}%)."),
                    Cpu => {
                        format!("Average CPU use was {used} of {reserved} reserved CPUs ({pct}%).")
                    }
                },
            ),
            Some(PriorRuns {
                label,
                count,
                median,
                last,
            }) => {
                let runs = if count == 1 {
                    format!("Last run of {label}")
                } else {
                    format!("Last {count} runs of {label}")
                };
                let summary = match self {
                    Memory => format!("peak memory reached {used} against {reserved} requested"),
                    Cpu => format!("average CPU use reached {used} of {reserved} requested CPUs"),
                };
                let mut message = format!("{runs}, {summary} ({pct}%).");
                if count > 1
                    && let Some(last) = last
                {
                    message.push_str(&format!(
                        " The median was {} and the latest was {}.",
                        self.display(median),
                        self.display(last)
                    ));
                }
                (format!("{title} (past runs)"), message)
            }
        };
        Some(OptimizationHint {
            code,
            severity: OptimizationSeverity::Warning,
            title,
            message,
            action: Some(format!(
                "For the next run, consider lowering `{setting}` in builderella.toml (or `--{setting}` for ad-hoc commands) to ~{suggested} if the workload is representative."
            )),
            related_jobs: Vec::new(),
        })
    }
}

pub(super) fn history(
    recipe: &str,
    requested: &ResourceVector,
    has_caches: bool,
    history: &UtilizationHistory,
) -> Vec<OptimizationHint> {
    let label = if is_ad_hoc_recipe(recipe) {
        "this command".into()
    } else {
        format!("recipe `{recipe}`")
    };
    let mut hints = Vec::new();
    if history.can_reduce_memory(has_caches) {
        hints.extend(Memory.reduction(
            history.high_memory_peak_bytes,
            requested.memory_bytes,
            Some(PriorRuns {
                label: &label,
                count: history.memory_samples,
                median: history.median_memory_peak_bytes,
                last: history.last_memory_peak_bytes,
            }),
        ));
    }
    if history.can_reduce_cpu(has_caches) {
        hints.extend(Cpu.reduction(
            history.high_avg_cpu_milli,
            requested.cpu_milli,
            Some(PriorRuns {
                label: &label,
                count: history.cpu_samples,
                median: history.median_avg_cpu_milli,
                last: history.last_avg_cpu_milli,
            }),
        ));
    }
    hints
}

pub(super) fn advise(job: &JobView, run: Observation<'_>, hints: &mut Vec<OptimizationHint>) {
    if let Some(limit) = job
        .spec
        .as_ref()
        .map(|spec| spec.timeout_secs.saturating_mul(1000))
        && limit > 0
        && run.elapsed_ms > limit
    {
        hints.push(OptimizationHint {
            code: OptimizationCode::PastTimeLimit, severity: OptimizationSeverity::Warning,
            title: "Past its time limit".into(),
            message: format!("Execution took {} against a limit of {}.", duration(Duration::from_millis(run.elapsed_ms)), duration(Duration::from_millis(limit))),
            action: Some("Check the log for progress. If the job needs this long, raise `timeout` in builderella.toml (or `--timeout`) or split the work.".into()),
            related_jobs: Vec::new(),
        });
    }
    if !run.eligible() {
        return;
    }
    let declared = &job.envelope.peak;
    let memory = declared.memory_bytes;
    if let Some(usage) = run.usage
        && memory > 0
        && usage.memory_peak_bytes > memory.saturating_add(memory / 10)
    {
        let rec = sizing::grown_memory(usage.memory_peak_bytes);
        hints.push(OptimizationHint {
            code: OptimizationCode::UnderreservedMemory, severity: OptimizationSeverity::Warning,
            title: "Under-reserved memory".into(),
            message: format!("Peak memory was {} with {} reserved by the recipe. The job may be paused if the machine runs short.", Memory.display(usage.memory_peak_bytes), Memory.display(memory)),
            action: Some(format!("Raise `memory` in builderella.toml (or `--memory` for ad-hoc commands) to ~{}, or reduce build parallelism.", Memory.display(rec))),
            related_jobs: Vec::new(),
        });
    }
    let Some(used) = run.utilization() else {
        return;
    };
    let Some(attempt) = job.current_attempt() else {
        return;
    };
    let has_caches = run.has_mount()
        || job.spec.as_ref().map_or(
            matches!(
                job.cache_status,
                Some(CacheStatus::WarmCache | CacheStatus::ColdCache) | None
            ),
            |spec| !spec.caches.is_empty(),
        );
    if !job.auto_size
        || job.spec.as_ref().is_some_and(|spec| !spec.auto_size)
        || (has_caches && !used.cold_mount)
    {
        return;
    }
    // Neither a historical growth nor a smaller actual grant is a reason
    // to blame a recipe for resources it did not request or receive.
    hints.extend(Memory.reduction(
        used.memory_peak_bytes,
        memory.min(attempt.reserved.memory_bytes),
        None,
    ));
    hints.extend(Cpu.reduction(
        used.avg_cpu_milli,
        declared.cpu_milli.min(attempt.reserved.cpu_milli),
        None,
    ));
}
