//! The machine's inventory as the worker reports it, and the cached
//! containment commissioning result.

use bella_contain::Containment;
use bella_core::machine::{ExecutorInfo, Inventory, OsInfo};
use bella_core::platform::{Capability, IsolationLevel};
use bella_core::resources::EnforcementReport;
use serde::{Deserialize, Serialize};
use std::path::Path;

const COMMISSIONING_FILE: &str = "commissioning.json";
const INVENTORY_FILE: &str = "inventory.json";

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
    let executor = executor_info(data_dir, containment, &os);
    let path = data_dir.join(INVENTORY_FILE);
    let previous: Option<Inventory> = read_json(&path);
    let inventory = bella_probe::inventory(worker_version, vec![executor], previous.as_ref());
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
