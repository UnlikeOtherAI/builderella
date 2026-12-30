//! A declaration describes configuration. Only a worker can report a mount.
use bella_core::api::{
    CacheStatus, JobView, OptimizationCode, OptimizationHint, OptimizationSeverity, SubmissionKind,
};
use bella_core::job::JobPhase;
use bella_ledger::observation::Observation;

pub(super) fn receipt(job: &mut JobView) {
    job.cache_status = match job.submission {
        Some(SubmissionKind::ReusedSuccess) => Some(CacheStatus::ResultHit),
        Some(SubmissionKind::JoinedRunning) => Some(CacheStatus::SharedRunning),
        _ => job.cache_status,
    };
}

pub(super) fn advise(
    job: &JobView,
    run: Option<Observation<'_>>,
    hints: &mut Vec<OptimizationHint>,
) {
    // Show the configuration when queued, without assuming a duration,
    // a cache miss or that there is any work worth caching.
    let queued = job.phase == JobPhase::Queued;
    if queued && job.delegates_work_to_daemon() {
        return;
    }
    if !queued && !run.is_some_and(Observation::eligible) {
        return;
    }
    if let Some(usage) = run.and_then(|r| r.usage)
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
    } else if job.cache_status == Some(CacheStatus::Uncached)
        && (queued || run.is_some_and(Observation::uncached))
    {
        hints.push(OptimizationHint {
            code: OptimizationCode::UncachedBuild,
            severity: OptimizationSeverity::Info,
            title: "No Builderella-managed cache".into(),
            message: "This job has no Builderella result cache or declared workspace cache. Build tools may reuse their own caches.".into(),
            action: run.and_then(|r| r.usage).map(|_| CACHE_ACTION.to_owned()),
            related_jobs: Vec::new(),
        });
    }
}

const CACHE_ACTION: &str = "If this work repeatedly rebuilds unchanged inputs, declare a compatible workspace cache in builderella.toml. Enable result caching only for reproducible outputs with a pinned `cache_context`.";

/// A receipt may cite earlier completed runs of the very same work. It
/// never claims a cache miss or a duration for the new job.
pub(super) fn prior_runs(job: &mut JobView, count: usize) {
    if count > 0
        && let Some(hint) = job
            .optimization_hints
            .iter_mut()
            .find(|h| h.code == OptimizationCode::UncachedBuild)
    {
        hint.message.push_str(&format!(
            " Comparable completed runs without a managed cache: {count}."
        ));
        hint.action = Some(CACHE_ACTION.into());
    }
}
