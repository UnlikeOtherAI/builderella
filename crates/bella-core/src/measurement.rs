//! What a containment scope can tell us about a workload.
//!
//! The declaration is a ceiling on coverage. An observed daemon client or
//! missing counter cannot be upgraded to a complete measurement by a caller.
use crate::api::JobView;
use crate::job::{CommandSpec, JobSpec};
use serde::{Deserialize, Serialize};

pub(crate) const DAEMON_CLIENTS: &[&str] = &["docker", "docker-compose", "podman"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementCoverage {
    /// Counters cover processes in the worker's containment scope only.
    ProcessTree,
    /// A known client runs work in another process tree.
    ExternalDaemon,
    /// The worker could not measure the execution interval, or reported a
    /// coverage mode that this controller does not know how to interpret.
    #[serde(other)]
    Unavailable,
}

impl MeasurementCoverage {
    /// Inspect the resolved invocation, including a custom shell selected by the worker.
    pub fn for_argv(argv: &[String]) -> Self {
        if bella_command::invokes(argv, DAEMON_CLIENTS) {
            Self::ExternalDaemon
        } else {
            Self::ProcessTree
        }
    }

    /// Combine a spec and worker report, including reports from older workers.
    pub fn with_observation(self, observed: Option<Self>) -> Self {
        use MeasurementCoverage::*;
        match (self, observed) {
            (ExternalDaemon, _) | (_, Some(ExternalDaemon)) => ExternalDaemon,
            (Unavailable, _) | (_, Some(Unavailable)) => Unavailable,
            _ => ProcessTree,
        }
    }
}

impl JobSpec {
    /// Coverage expected before the first attempt. Literal command recognition
    /// supports legacy specs that omitted a daemon capability.
    pub fn measurement_coverage(&self) -> MeasurementCoverage {
        if self.compatibility.delegates_work_to_daemon()
            || self
                .steps
                .iter()
                .any(|s| s.command.delegates_work_to_daemon())
        {
            MeasurementCoverage::ExternalDaemon
        } else {
            MeasurementCoverage::ProcessTree
        }
    }
}

impl JobView {
    /// List views carry the frozen policy. Also consult a supplied spec
    /// when a view from an older controller omitted the policy field.
    pub fn delegates_work_to_daemon(&self) -> bool {
        self.delegates_to_daemon
            || self
                .spec
                .as_ref()
                .is_some_and(JobSpec::delegates_work_to_daemon)
    }
}

impl CommandSpec {
    /// Whether the literal command names a client whose workload is outside
    /// the measured process tree. No scripts are executed or expanded.
    pub fn delegates_work_to_daemon(&self) -> bool {
        match self {
            Self::Argv { argv } => bella_command::invokes(argv, DAEMON_CLIENTS),
            Self::Shell { script, shell } => {
                shell
                    .as_ref()
                    .is_some_and(|argv| bella_command::invokes(argv, DAEMON_CLIENTS))
                    || bella_command::script_invokes(script, DAEMON_CLIENTS)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::UsageSummary;

    #[test]
    fn old_and_unknown_coverage_are_distinct_and_never_override_a_daemon() {
        let old = UsageSummary::default();
        let mut wire = serde_json::to_value(old).unwrap();
        assert!(wire.get("coverage").is_none() && wire.get("execution_ms").is_none());
        assert_eq!(
            serde_json::from_value::<UsageSummary>(wire.clone())
                .unwrap()
                .coverage,
            None
        );
        wire["coverage"] = "newer_scope".into();
        let unknown = serde_json::from_value::<UsageSummary>(wire)
            .unwrap()
            .coverage;
        use MeasurementCoverage::*;
        assert_eq!(ProcessTree.with_observation(unknown), Unavailable);
        assert_eq!(ExternalDaemon.with_observation(unknown), ExternalDaemon);
        assert_eq!(
            ExternalDaemon.with_observation(Some(ProcessTree)),
            ExternalDaemon
        );
        assert_eq!(Unavailable.with_observation(Some(ProcessTree)), Unavailable);
    }

    #[test]
    fn an_explicit_daemon_shell_is_detected_before_dispatch() {
        let command = CommandSpec::Shell {
            script: "cargo build".into(),
            shell: Some(
                ["docker", "exec", "builder", "sh", "-c"]
                    .map(String::from)
                    .into(),
            ),
        };
        assert!(command.delegates_work_to_daemon());
    }
}
