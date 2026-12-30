//! A scope exists before materialization. Its counters protect the machine
//! immediately, but only a successful spawn opens an execution observation.
use bella_core::UnixMillis;
use bella_core::measurement::MeasurementCoverage;
use bella_core::protocol::UsageSummary;
use std::path::PathBuf;

#[derive(Default)]
pub(crate) struct Observations {
    counters: UsageSummary,
    sampled_at: Option<UnixMillis>,
    execution: Execution,
    mounts: Mounts,
}

#[derive(Default)]
struct Mounts {
    warm: Vec<String>,
    cold: Vec<String>,
    paths: Vec<PathBuf>,
}

#[derive(Default)]
enum Execution {
    #[default]
    Preparing,
    Running {
        since: UnixMillis,
        coverage: MeasurementCoverage,
    },
    /// A restart may have lost part of the counters. Continue to report
    /// live pressure, but do not use this run to lower future reservations.
    Resumed,
    Ended {
        elapsed_ms: u64,
        coverage: MeasurementCoverage,
    },
}

impl Observations {
    pub(crate) fn mounted(&mut self, warm: Vec<String>, cold: Vec<String>, paths: Vec<PathBuf>) {
        self.mounts = Mounts { warm, cold, paths };
    }

    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        self.mounts.paths.clone()
    }

    pub(crate) fn spawned(&mut self, now: UnixMillis, coverage: MeasurementCoverage) {
        match &mut self.execution {
            Execution::Preparing => {
                self.sampled_at = None;
                self.execution = Execution::Running {
                    since: now,
                    coverage,
                };
            }
            Execution::Running {
                coverage: current, ..
            } => {
                *current = current.with_observation(Some(coverage));
            }
            Execution::Resumed | Execution::Ended { .. } => {}
        }
    }

    pub(crate) fn resumed(&mut self) {
        self.execution = Execution::Resumed;
    }

    pub(crate) fn end(&mut self, now: UnixMillis) {
        if let Execution::Running { since, coverage } = self.execution {
            self.execution = Execution::Ended {
                elapsed_ms: now.0.saturating_sub(since.0),
                coverage,
            };
        }
    }

    pub(crate) fn record(&mut self, mut measured: UsageSummary, now: UnixMillis) {
        measured.memory_peak_bytes = measured
            .memory_peak_bytes
            .max(measured.memory_current_bytes)
            .max(self.counters.memory_peak_bytes);
        measured.cpu_time_ms = measured.cpu_time_ms.max(self.counters.cpu_time_ms);
        self.counters = measured;
        if !matches!(self.execution, Execution::Preparing) {
            self.sampled_at = Some(now);
        }
    }

    pub(crate) fn cpu(&self) -> (u64, Option<UnixMillis>) {
        (self.counters.cpu_time_ms, self.sampled_at)
    }

    pub(crate) fn cpu_memory(&self) -> (u64, u64) {
        (
            self.counters.cpu_time_ms,
            self.counters.memory_current_bytes,
        )
    }

    pub(crate) fn snapshot(&self) -> (UsageSummary, Option<UnixMillis>) {
        let mut usage = self.counters.clone();
        usage.warm_caches.clone_from(&self.mounts.warm);
        usage.cold_caches.clone_from(&self.mounts.cold);
        let coverage = match self.execution {
            Execution::Preparing | Execution::Resumed => MeasurementCoverage::Unavailable,
            Execution::Running { coverage, .. } => coverage,
            Execution::Ended {
                elapsed_ms,
                coverage,
            } => {
                usage.execution_ms = Some(elapsed_ms);
                coverage
            }
        };
        usage.coverage = Some(
            coverage.with_observation(
                self.sampled_at
                    .is_none()
                    .then_some(MeasurementCoverage::Unavailable),
            ),
        );
        (usage, self.sampled_at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::measurement::MeasurementCoverage::*;

    #[test]
    fn mounts_and_protection_do_not_start_execution_or_certify_a_sample() {
        let mut obs = Observations::default();
        obs.record(UsageSummary::default(), UnixMillis(1));
        obs.mounted(vec!["warm".into()], vec!["cold".into()], vec![]);
        let (usage, at) = obs.snapshot();
        assert_eq!(at, None);
        assert_eq!(usage.warm_caches, ["warm"]);
        assert_eq!(usage.cold_caches, ["cold"]);
        obs.spawned(UnixMillis(60_000), ProcessTree);
        assert_eq!(obs.snapshot().0.coverage, Some(Unavailable));
        obs.record(
            UsageSummary {
                memory_current_bytes: 10,
                ..Default::default()
            },
            UnixMillis(61_000),
        );
        obs.spawned(UnixMillis(62_000), ExternalDaemon);
        obs.spawned(UnixMillis(63_000), ProcessTree);
        obs.end(UnixMillis(70_000));
        obs.record(UsageSummary::default(), UnixMillis(100_000));
        let (usage, at) = obs.snapshot();
        assert_eq!(at, Some(UnixMillis(100_000)));
        assert_eq!(usage.coverage, Some(ExternalDaemon));
        assert_eq!(usage.execution_ms, Some(10_000));
        assert_eq!(usage.memory_peak_bytes, 10);
        assert_eq!(usage.cold_caches, ["cold"]);
    }

    #[test]
    fn reattached_counters_show_live_pressure_without_claiming_full_coverage() {
        let mut obs = Observations::default();
        obs.resumed();
        obs.record(
            UsageSummary {
                cpu_time_ms: 40,
                ..Default::default()
            },
            UnixMillis(100),
        );
        obs.spawned(UnixMillis(200), ProcessTree);
        obs.end(UnixMillis(300));
        let (usage, at) = obs.snapshot();
        assert_eq!(at, Some(UnixMillis(100)));
        assert_eq!(usage.cpu_time_ms, 40);
        assert_eq!(usage.execution_ms, None);
        assert_eq!(usage.coverage, Some(Unavailable));
    }
}
