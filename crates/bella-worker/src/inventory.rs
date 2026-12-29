//! The machine's inventory as the worker reports it, and the cached
//! containment commissioning result.

use bella_contain::Containment;
use bella_core::machine::{ExecutorInfo, Inventory, OsInfo};
use bella_core::platform::{Capability, CapabilityState, IsolationLevel};
use bella_core::resources::EnforcementReport;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

const COMMISSIONING_FILE: &str = "commissioning.json";
const INVENTORY_FILE: &str = "inventory.json";
/// Consecutive failed periodic probes required before an already-`Installed`
/// capability is demoted to `Unhealthy` or removed. Prevents transient probe
/// timeouts under heavy build load (for example Xcode or Docker probes) from
/// flapping and stalling the queue.
pub(crate) const CAPABILITY_DEMOTE_THRESHOLD: u32 = 3;
/// Steady-state interval between periodic capability refreshes.
pub(crate) const NORMAL_REFRESH_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Fast confirmation interval when a previously healthy capability fails a probe.
pub(crate) const SUSPECT_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// Bounded exponential recovery backoff while any capability is `Unhealthy`,
/// so transiently timed-out or restarting tools recover quickly without polling
/// permanently broken tools every minute forever.
const UNHEALTHY_RECOVERY_INTERVALS: &[Duration] = &[
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(240),
    NORMAL_REFRESH_INTERVAL,
];

/// Hysteresis filter for periodic capability refreshes: recovery to `Installed`
/// publishes immediately, demotion from `Installed` requires
/// [`CAPABILITY_DEMOTE_THRESHOLD`] consecutive non-installed observations, and
/// `Unhealthy` capabilities use bounded exponential recovery backoff.
#[derive(Default)]
pub(crate) struct CapabilityHysteresis {
    failure_streaks: BTreeMap<String, u32>,
    unhealthy_set: BTreeSet<String>,
    unhealthy_probes: usize,
}

impl CapabilityHysteresis {
    /// Initial sleep duration before the first periodic refresh. Starts on the
    /// fast recovery cadence when startup already observed an `Unhealthy`
    /// capability (for example a service still booting).
    pub(crate) fn initial_interval(&mut self, capabilities: &[Capability]) -> Duration {
        self.recovery_interval(capabilities, false)
    }

    /// Reconcile freshly probed `observed` capabilities against `previous`.
    /// Returns `(effective_capabilities, next_interval)` where `next_interval`
    /// is 60 s while a previously healthy capability is awaiting demotion
    /// confirmation, bounded exponential backoff (`60s -> 120s -> 240s -> 600s`)
    /// while any capability is `Unhealthy`, and 10 min otherwise.
    pub(crate) fn reconcile(
        &mut self,
        previous: &[Capability],
        observed: Vec<Capability>,
    ) -> (Vec<Capability>, Duration) {
        let mut by_name: BTreeMap<String, Capability> = observed
            .into_iter()
            .map(|cap| (cap.name.clone(), cap))
            .collect();
        let mut any_suspect = false;

        for prev in previous {
            if prev.state != CapabilityState::Installed {
                continue;
            }
            let healthy_now = by_name
                .get(&prev.name)
                .is_some_and(|cap| cap.state == CapabilityState::Installed);
            if healthy_now {
                self.failure_streaks.remove(&prev.name);
            } else {
                let streak = self.failure_streaks.entry(prev.name.clone()).or_insert(0);
                *streak = streak.saturating_add(1);
                if *streak < CAPABILITY_DEMOTE_THRESHOLD {
                    let (observed_state, reason) = match by_name.get(&prev.name) {
                        Some(cap) => (
                            format!("{:?}", cap.state),
                            cap.attributes
                                .get("error")
                                .map(String::as_str)
                                .unwrap_or("unspecified"),
                        ),
                        None => ("Missing".to_string(), "not found on PATH"),
                    };
                    tracing::warn!(
                        capability = %prev.name,
                        streak = *streak,
                        threshold = CAPABILITY_DEMOTE_THRESHOLD,
                        observed_state = %observed_state,
                        reason,
                        "transient capability probe failure; preserving Installed state pending confirmation"
                    );
                    by_name.insert(prev.name.clone(), prev.clone());
                    any_suspect = true;
                } else {
                    self.failure_streaks.remove(&prev.name);
                }
            }
        }
        // Any newly healthy capability clears any prior failure counter.
        for (name, cap) in &by_name {
            if cap.state == CapabilityState::Installed
                && !previous
                    .iter()
                    .any(|p| p.name == *name && p.state == CapabilityState::Installed)
            {
                self.failure_streaks.remove(name);
            }
        }
        let effective: Vec<Capability> = by_name.into_values().collect();
        let next_interval = self.recovery_interval(&effective, any_suspect);
        (effective, next_interval)
    }

    fn recovery_interval(&mut self, effective: &[Capability], any_suspect: bool) -> Duration {
        let current_unhealthy: BTreeSet<String> = effective
            .iter()
            .filter(|cap| cap.state == CapabilityState::Unhealthy)
            .map(|cap| cap.name.clone())
            .collect();
        if current_unhealthy.is_empty() {
            self.unhealthy_set.clear();
            self.unhealthy_probes = 0;
            return if any_suspect {
                SUSPECT_REFRESH_INTERVAL
            } else {
                NORMAL_REFRESH_INTERVAL
            };
        }
        if current_unhealthy != self.unhealthy_set {
            self.unhealthy_set = current_unhealthy;
            self.unhealthy_probes = 0;
        }
        let idx = self
            .unhealthy_probes
            .min(UNHEALTHY_RECOVERY_INTERVALS.len() - 1);
        let interval = UNHEALTHY_RECOVERY_INTERVALS[idx];
        self.unhealthy_probes = self.unhealthy_probes.saturating_add(1);
        if any_suspect {
            interval.min(SUSPECT_REFRESH_INTERVAL)
        } else {
            interval
        }
    }
}

/// The verified enforcement report of one adapter on one OS build.
#[derive(Serialize, Deserialize)]
struct Commissioning {
    mechanism: String,
    os_version: String,
    kernel: String,
    report: EnforcementReport,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) {
    let written = serde_json::to_vec_pretty(value)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            let partial = path.with_extension("json.tmp");
            std::fs::write(&partial, bytes)?;
            std::fs::rename(&partial, path)
        });
    if let Err(error) = written {
        tracing::warn!(path = %path.display(), %error, "could not store worker state");
    }
}

/// The native executor of this machine with what its adapter enforces.
///
/// The adapter's commissioning self-test runs the first time, and its
/// verified report is cached in `data_dir`. Later calls reuse the cached
/// report as long as the adapter's mechanism and the OS version and kernel
/// are unchanged, and run the self-test again otherwise. When the self-test
/// itself fails, the adapter's unverified `enforcement()` is returned with a
/// note saying why, and nothing is cached.
pub fn executor_info(data_dir: &Path, containment: &dyn Containment, os: &OsInfo) -> ExecutorInfo {
    let mechanism = containment.mechanism();
    let path = data_dir.join(COMMISSIONING_FILE);
    let cached = read_json::<Commissioning>(&path).filter(|cached| {
        cached.mechanism == mechanism
            && cached.os_version == os.os_version
            && cached.kernel == os.kernel
            && cached.report.verified
            // Reports cached before a failed dimension made a report
            // unverified: test again rather than keep the failure forever.
            && !cached
                .report
                .notes
                .iter()
                .any(|note| note.contains(": not verified: "))
    });
    let enforcement = match cached {
        Some(cached) => cached.report,
        None => match containment.self_test() {
            Ok(report) => {
                write_json(
                    &path,
                    &Commissioning {
                        mechanism: mechanism.to_string(),
                        os_version: os.os_version.clone(),
                        kernel: os.kernel.clone(),
                        report: report.clone(),
                    },
                );
                report
            }
            Err(error) => {
                tracing::warn!(%error, "containment self-test failed");
                let mut report = containment.enforcement();
                report.verified = false;
                report
                    .notes
                    .push(format!("commissioning self-test failed: {error}"));
                report
            }
        },
    };
    ExecutorInfo {
        isolation: IsolationLevel::Native,
        mechanism: mechanism.to_string(),
        enforcement,
    }
}

/// Probe the machine and number the result against the inventory stored by
/// the previous start, so the revision grows only when something changed.
pub(crate) fn build(
    data_dir: &Path,
    containment: &dyn Containment,
    worker_version: &str,
) -> Inventory {
    let os = bella_probe::os_info();
    let path = data_dir.join(INVENTORY_FILE);
    let previous: Option<Inventory> = read_json(&path);
    let (executor, hardware, capabilities) = std::thread::scope(|scope| {
        let exec_handle = scope.spawn(|| executor_info(data_dir, containment, &os));
        let hw_handle = scope.spawn(bella_probe::hardware);
        let caps = bella_probe::detect_capabilities(&bella_probe::ProbeOptions::default());
        let executor = exec_handle
            .join()
            .unwrap_or_else(|_| executor_info(data_dir, containment, &os));
        let hardware = hw_handle.join().unwrap_or_else(|_| bella_probe::hardware());
        (executor, hardware, caps)
    });
    let inventory = bella_probe::assemble_inventory(
        hardware,
        os,
        capabilities,
        vec![executor],
        worker_version,
        previous.as_ref(),
    );
    if previous.as_ref() != Some(&inventory) {
        write_json(&path, &inventory);
    }
    inventory
}

/// Publish only observed changes. The last revision is also used by the next
/// worker process, including when no controller is connected during a refresh.
pub(crate) fn update_capabilities(
    data_dir: &Path,
    current: &tokio::sync::watch::Sender<Inventory>,
    capabilities: Vec<Capability>,
) {
    let previous = current.borrow().clone();
    if capabilities == previous.capabilities {
        return;
    }
    let updated = Inventory {
        revision: previous.revision.saturating_add(1),
        capabilities,
        ..previous
    };
    write_json(&data_dir.join(INVENTORY_FILE), &updated);
    current.send_replace(updated);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_contain::{ContainError, Limits, Scope};
    use bella_core::protocol::{ScopeIdentity, ScopeKind};
    use bella_core::resources::Enforcement;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// An adapter that only answers what commissioning asks.
    struct Counting {
        self_tests: AtomicU32,
        fail: bool,
    }

    impl Containment for Counting {
        fn kind(&self) -> ScopeKind {
            ScopeKind::UnixProcessGroup
        }
        fn mechanism(&self) -> &'static str {
            "counting"
        }
        fn enforcement(&self) -> EnforcementReport {
            EnforcementReport::none()
        }
        fn self_test(&self) -> Result<EnforcementReport, ContainError> {
            self.self_tests.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(ContainError::Unsupported("no self-test here"));
            }
            let mut report = EnforcementReport::none();
            report.process_tree = Enforcement::Advisory;
            report.verified = true;
            Ok(report)
        }
        fn create(&self, _: &str, _: &Limits) -> Result<Box<dyn Scope>, ContainError> {
            Err(ContainError::Unsupported("no scopes here"))
        }
        fn adopt(&self, _: &ScopeIdentity) -> Result<Option<Box<dyn Scope>>, ContainError> {
            Ok(None)
        }
    }

    fn os(version: &str) -> OsInfo {
        let mut os = bella_probe::os_info();
        os.os_version = version.to_string();
        os
    }

    #[test]
    fn capability_recovery_is_published_once_and_survives_restart() {
        use bella_core::platform::CapabilityState;

        let dir = tempfile::tempdir().unwrap();
        let mut pnpm = Capability {
            name: "pnpm".into(),
            version: None,
            state: CapabilityState::Unhealthy,
            attributes: Default::default(),
        };
        let initial = Inventory {
            revision: 4,
            hardware: bella_core::machine::Hardware {
                logical_cpus: 4,
                physical_cpus: None,
                cpu_model: String::new(),
                memory_bytes: 4 << 30,
                disks: vec![],
                gpus: vec![],
            },
            os: OsInfo {
                platform: bella_core::platform::Platform::current().unwrap(),
                os_version: "test".into(),
                kernel: String::new(),
                hostname: "test".into(),
            },
            capabilities: vec![pnpm.clone()],
            executors: vec![],
            worker_version: "test".into(),
        };
        let (current, mut changes) = tokio::sync::watch::channel(initial);
        pnpm.state = CapabilityState::Installed;
        pnpm.version = Some("10.12.4".into());
        update_capabilities(dir.path(), &current, vec![pnpm.clone()]);
        assert!(changes.has_changed().unwrap());
        let updated = changes.borrow_and_update().clone();
        assert_eq!(updated.revision, 5);
        assert_eq!(updated.capabilities, vec![pnpm.clone()]);
        assert_eq!(read_json(&dir.path().join(INVENTORY_FILE)), Some(updated));
        update_capabilities(dir.path(), &current, vec![pnpm]);
        assert!(!changes.has_changed().unwrap());
        update_capabilities(dir.path(), &current, vec![]);
        assert_eq!(changes.borrow().revision, 6);
        assert!(changes.borrow().capabilities.is_empty());
    }

    #[test]
    fn the_self_test_runs_once_per_adapter_and_os_version() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = Counting {
            self_tests: AtomicU32::new(0),
            fail: false,
        };
        let first = executor_info(dir.path(), &adapter, &os("1"));
        assert!(first.enforcement.verified);
        assert_eq!(first.enforcement.process_tree, Enforcement::Advisory);
        let again = executor_info(dir.path(), &adapter, &os("1"));
        assert_eq!(again, first);
        assert_eq!(adapter.self_tests.load(Ordering::SeqCst), 1, "cached");
        // An OS update runs it again.
        executor_info(dir.path(), &adapter, &os("2"));
        assert_eq!(adapter.self_tests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn capability_hysteresis_dampens_transient_timeouts_and_recovers_immediately() {
        let xcode_ok = Capability {
            name: "xcode".into(),
            version: Some("16.4".into()),
            state: CapabilityState::Installed,
            attributes: Default::default(),
        };
        let xcode_bad = Capability {
            name: "xcode".into(),
            version: None,
            state: CapabilityState::Unhealthy,
            attributes: Default::default(),
        };
        let npm_bad = Capability {
            name: "npm".into(),
            version: None,
            state: CapabilityState::Unhealthy,
            attributes: Default::default(),
        };
        let mut h = CapabilityHysteresis::default();
        assert_eq!(
            h.initial_interval(std::slice::from_ref(&xcode_ok)),
            NORMAL_REFRESH_INTERVAL
        );
        // Failure 1 and 2 preserve Installed and request fast 60s confirmation.
        let (eff1, next1) = h.reconcile(std::slice::from_ref(&xcode_ok), vec![xcode_bad.clone()]);
        assert_eq!(eff1, vec![xcode_ok.clone()]);
        assert_eq!(next1, SUSPECT_REFRESH_INTERVAL);
        let (eff2, next2) = h.reconcile(&eff1, vec![xcode_bad.clone()]);
        assert_eq!(eff2, vec![xcode_ok.clone()]);
        assert_eq!(next2, SUSPECT_REFRESH_INTERVAL);
        // Recovery before threshold resets the streak immediately.
        let (eff_rec, next_rec) = h.reconcile(&eff2, vec![xcode_ok.clone()]);
        assert_eq!(eff_rec, vec![xcode_ok.clone()]);
        assert_eq!(next_rec, NORMAL_REFRESH_INTERVAL);
        // Three consecutive failures demote cleanly and enter bounded recovery backoff.
        let (e1, n1) = h.reconcile(&eff_rec, vec![xcode_bad.clone()]);
        let (e2, n2) = h.reconcile(&e1, vec![xcode_bad.clone()]);
        let (e3, n3) = h.reconcile(&e2, vec![xcode_bad.clone()]);
        assert_eq!(n1, SUSPECT_REFRESH_INTERVAL);
        assert_eq!(n2, SUSPECT_REFRESH_INTERVAL);
        assert_eq!(e3, vec![xcode_bad.clone()]);
        assert_eq!(n3, Duration::from_secs(60));
        // Continued Unhealthy backs off 120s -> 240s -> 600s -> 600s.
        let (e4, n4) = h.reconcile(&e3, vec![xcode_bad.clone()]);
        assert_eq!(n4, Duration::from_secs(120));
        let (e5, n5) = h.reconcile(&e4, vec![xcode_bad.clone()]);
        assert_eq!(n5, Duration::from_secs(240));
        let (e6, n6) = h.reconcile(&e5, vec![xcode_bad.clone()]);
        assert_eq!(n6, NORMAL_REFRESH_INTERVAL);
        let (e7, n7) = h.reconcile(&e6, vec![xcode_bad.clone()]);
        assert_eq!(n7, NORMAL_REFRESH_INTERVAL);
        // A newly unhealthy capability resets the recovery backoff to 60s.
        let (e8, n8) = h.reconcile(&e7, vec![xcode_bad.clone(), npm_bad]);
        assert_eq!(n8, Duration::from_secs(60));
        // Recovery from Unhealthy -> Installed publishes immediately and restores 10m cadence.
        let (e9, n9) = h.reconcile(&e8, vec![xcode_ok.clone()]);
        assert_eq!(e9, vec![xcode_ok]);
        assert_eq!(n9, NORMAL_REFRESH_INTERVAL);
        // Startup with an Unhealthy capability also begins on the 60s recovery cadence.
        let mut h_boot = CapabilityHysteresis::default();
        assert_eq!(
            h_boot.initial_interval(std::slice::from_ref(&xcode_bad)),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn a_failed_self_test_is_reported_unverified_and_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = Counting {
            self_tests: AtomicU32::new(0),
            fail: true,
        };
        let info = executor_info(dir.path(), &adapter, &os("1"));
        assert!(!info.enforcement.verified);
        assert!(
            info.enforcement
                .notes
                .iter()
                .any(|note| note.contains("self-test failed"))
        );
        executor_info(dir.path(), &adapter, &os("1"));
        assert_eq!(adapter.self_tests.load(Ordering::SeqCst), 2);
    }
}
