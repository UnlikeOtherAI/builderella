//! Shared evidence for live cache findings, individual jobs and historical
//! sizing. Only the reporting threshold differs for fleet-wide cache alerts.
use bella_core::UnixMillis;
use bella_core::api::{CacheStatus, JobView, SubmissionKind};
use bella_core::job::{CleanupState, JobPhase, Outcome};
use bella_core::measurement::MeasurementCoverage;
use bella_core::protocol::UsageSummary;

/// Short checks rarely benefit from a cache and give noisy utilization data.
const MIN_EXECUTION_MS: u64 = 10_000;
/// Fleet reports highlight only sustained, currently executing builds.
const LONG_BUILD_MS: u64 = 15 * 60 * 1000;

#[derive(Clone, Copy, Debug)]
pub struct Observation<'a> {
    pub elapsed_ms: u64,
    pub usage: Option<&'a UsageSummary>,
    coverage: MeasurementCoverage,
    successful: bool,
}

impl<'a> Observation<'a> {
    /// Live time is measured entirely on the controller clock.
    pub(crate) fn live(
        start: UnixMillis,
        now: UnixMillis,
        daemon: bool,
        usage: Option<&'a UsageSummary>,
    ) -> Self {
        Self::new(now.0.saturating_sub(start.0), false, daemon, usage)
    }

    /// A legacy worker has no explicit interval: compare its own two event
    /// times. Offer-to-release time includes setup and is never a substitute.
    pub(crate) fn completed(
        started: Option<UnixMillis>,
        exited: Option<UnixMillis>,
        success: bool,
        daemon: bool,
        usage: Option<&'a UsageSummary>,
    ) -> Option<Self> {
        let (start, end) = (started?, exited?);
        let elapsed = usage
            .and_then(|u| u.execution_ms)
            .unwrap_or(end.0.saturating_sub(start.0));
        Some(Self::new(elapsed, success, daemon, usage))
    }

    fn new(
        elapsed_ms: u64,
        successful: bool,
        daemon: bool,
        usage: Option<&'a UsageSummary>,
    ) -> Self {
        let declared = if daemon {
            MeasurementCoverage::ExternalDaemon
        } else {
            MeasurementCoverage::ProcessTree
        };
        Self {
            elapsed_ms,
            usage,
            coverage: declared.with_observation(usage.and_then(|u| u.coverage)),
            successful,
        }
    }

    /// A new submission, an old retry attempt and a result reuse receipt
    /// are not observations of the current run.
    pub fn for_job(job: &'a JobView, now: UnixMillis) -> Option<Self> {
        if !is_build(job) {
            return None;
        }
        let attempt = job.current_attempt()?;
        if !attempt.start_committed || attempt.uncertain || job.phase != attempt.phase {
            return None;
        }
        let daemon = job.delegates_work_to_daemon();
        let usage = attempt.usage.as_ref();
        match job.phase {
            JobPhase::Executing if attempt.outcome.is_none() && job.outcome.is_none() => Some(
                Self::live(attempt.observation_started_at?, now, daemon, usage),
            ),
            JobPhase::Finished
                if job.cleanup == CleanupState::Released
                    && attempt.cleanup == CleanupState::Released
                    && attempt.released_at.is_some() =>
            {
                Self::completed(
                    attempt.started_at,
                    attempt.exited_at,
                    matches!(job.outcome, Some(Outcome::Succeeded))
                        && matches!(attempt.outcome, Some(Outcome::Succeeded)),
                    daemon,
                    usage,
                )
            }
            _ => None,
        }
    }

    pub fn eligible(self) -> bool {
        self.coverage == MeasurementCoverage::ProcessTree && self.elapsed_ms >= MIN_EXECUTION_MS
    }

    /// A missing declaration never overrides an actual mount.
    pub fn has_mount(self) -> bool {
        self.usage.and_then(mounted_status).is_some()
    }

    pub fn uncached(self) -> bool {
        self.eligible() && !self.has_mount()
    }

    pub(crate) fn long_uncached_build(self) -> bool {
        self.uncached() && self.elapsed_ms >= LONG_BUILD_MS
    }

    /// Downward sizing needs final, nonzero counters from a successful run.
    /// Actual excess and timeout/exhaustion guards remain independent.
    pub fn utilization(self) -> Option<Utilization> {
        if !self.successful || !self.eligible() {
            return None;
        }
        let usage = self.usage?;
        let cpu = (u128::from(usage.cpu_time_ms) * 1000).div_ceil(u128::from(self.elapsed_ms));
        Some(Utilization {
            memory_peak_bytes: usage.memory_peak_bytes,
            avg_cpu_milli: u64::try_from(cpu).unwrap_or(u64::MAX),
            cold_mount: !usage.cold_caches.is_empty(),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Utilization {
    pub memory_peak_bytes: u64,
    pub avg_cpu_milli: u64,
    pub cold_mount: bool,
}

pub fn is_build(job: &JobView) -> bool {
    !job.cancel_requested
        && !matches!(
            job.outcome,
            Some(Outcome::Cancelled | Outcome::Rejected { .. })
        )
        && job.environment_id.is_none()
        && !job.is_environment
        && job.spec.as_ref().is_none_or(|s| s.environment.is_none())
        && !matches!(
            job.submission,
            Some(SubmissionKind::ReusedSuccess | SubmissionKind::JoinedRunning)
        )
}

/// Warm takes precedence for the single status. The individual cold mounts
/// remain visible in the observation, including mixed warm/cold attempts.
pub(crate) fn mounted_status(usage: &UsageSummary) -> Option<CacheStatus> {
    if !usage.warm_caches.is_empty() {
        Some(CacheStatus::WarmCache)
    } else if !usage.cold_caches.is_empty() {
        Some(CacheStatus::ColdCache)
    } else {
        None
    }
}
