//! Advisory decisions are read-only. The ledger owns identity, lifecycle
//! and measurement eligibility, including for the scheduler's profiles.
mod cache;
mod queue;
mod sizing;
mod work_identity;

use bella_core::ProjectId;
use bella_core::UnixMillis;
use bella_core::api::{JobView, OptimizationCode, OptimizationHint, OptimizationSeverity};
use bella_core::defaults::GIB;
use bella_core::job::{JobPhase, JobSpec, is_ad_hoc_recipe};
use bella_ledger::{
    Ledger,
    observation::{Observation, is_build},
};
pub(crate) use queue::{
    queue_backlog_for_job, queue_backlog_items, scoped_backlog, unpin_suggestion,
};

/// The same projection serves receipts, detail reads and list views.
pub(crate) fn annotate_job(job: &mut JobView, now: UnixMillis) {
    cache::receipt(job);
    let mut hints = Vec::new();
    if is_build(job) {
        let observed = Observation::for_job(job, now);
        cache::advise(job, observed, &mut hints);
        if let Some(run) = observed {
            sizing::advise(job, run, &mut hints);
        }
        if let Some(pin) = queue::pin(job) {
            hints.push(pin);
        }
        if is_ad_hoc_recipe(&job.recipe)
            && (job.envelope.peak.cpu_milli >= 4000
                || job.envelope.peak.memory_bytes >= 4 * GIB
                || observed.is_some_and(|run| run.elapsed_ms >= 45_000))
        {
            hints.push(OptimizationHint {
                code: OptimizationCode::AdHocHeavyJob,
                severity: OptimizationSeverity::Info,
                title: "Heavy ad-hoc command".into(),
                message: "This command has a large reservation or a long execution time.".into(),
                action: Some("For repeated builds, define a named recipe with its inputs and resource requirements in builderella.toml.".into()),
                related_jobs: Vec::new(),
            });
        }
    }
    job.optimization_hints = hints;
}

/// Planning and a new submission consult the same completed observations.
/// An attempt of its own (including a retry) always takes precedence.
pub(crate) fn history_hints(
    ledger: &Ledger,
    project: &ProjectId,
    spec: &JobSpec,
) -> Vec<OptimizationHint> {
    if !spec.auto_size {
        return Vec::new();
    }
    let Ok(history) = ledger.utilization_history(project, spec) else {
        return Vec::new();
    };
    sizing::history(
        &spec.recipe,
        &spec.envelope.peak,
        !spec.caches.is_empty(),
        &history,
    )
}

pub(crate) fn annotate_submission(ledger: &Ledger, job: &mut JobView, spec: &JobSpec) {
    if job.phase != JobPhase::Queued
        || !is_build(job)
        || !job.attempts.is_empty()
        || job.delegates_to_daemon
    {
        return;
    }
    let Ok(history) = ledger.utilization_history(&job.project_id, spec) else {
        return;
    };
    cache::prior_runs(job, history.uncached_runs);
    if job.auto_size {
        job.optimization_hints.extend(sizing::history(
            &spec.recipe,
            &spec.envelope.peak,
            !spec.caches.is_empty(),
            &history,
        ));
    }
}

#[cfg(test)]
pub(crate) mod tests;
