//! Lifecycle and freshness are orthogonal. A healthy preparation can have no
//! measurements, and a disconnected quarantine still needs cleanup.
use crate::Result;
use crate::db::{Ctx, flag, opt_row, opt_time, opt_uint};
use crate::telemetry::Freshness;
use bella_core::UnixMillis;
use bella_core::api::{FindingKind, JobView};
use bella_core::job::{JobPhase, JobSpec};
use bella_core::protocol::UsageSummary;
use bella_core::resources::ResourceVector;
use rusqlite::params;

/// The report projection and thread notices draw from the same clocks.
/// Values such as reservations and usage are already in the job view.
pub(crate) const COLUMNS: &str = "m.connected, a.uncertain, a.outcome IS NOT NULL AS exited,
    a.start_committed_at, a.log_truncated, a.observation_started_at,
    a.last_child_output_at, a.last_step_progress_at, a.observation_resumed_at,
    a.attempt_contact_at, a.usage_sample_at, a.measured_cpu_milli";

const FIRST_OUTPUT_MS: u64 = 120_000;
const QUIET_MS: u64 = 600_000;

/// Effective `no_output_timeout_secs` for an executing attempt, matching the
/// worker's `step.no_output_timeout_secs.or(spec.no_output_timeout_secs)` rule.
/// When no running step has been recorded yet and the job has a single step,
/// that step's override still applies.
pub(crate) fn effective_no_output_timeout_secs(
    spec: &JobSpec,
    running_step: Option<&str>,
) -> Option<u64> {
    let step_override = match running_step {
        Some(name) => spec
            .steps
            .iter()
            .find(|step| step.name == name)
            .and_then(|step| step.no_output_timeout_secs),
        None if spec.steps.len() == 1 => spec.steps[0].no_output_timeout_secs,
        None => None,
    };
    step_override.or(spec.no_output_timeout_secs)
}

fn quiet(
    now: u64,
    start: u64,
    output: Option<u64>,
    step: Option<u64>,
    no_output_timeout_secs: Option<u64>,
) -> Option<(FindingKind, String)> {
    if no_output_timeout_secs == Some(0) {
        return None;
    }
    let override_ms = no_output_timeout_secs.map(|secs| secs.saturating_mul(1000));
    let first_output_ms = override_ms.map_or(FIRST_OUTPUT_MS, |ms| FIRST_OUTPUT_MS.max(ms));
    let quiet_ms = override_ms.map_or(QUIET_MS, |ms| QUIET_MS.max(ms));
    match output {
        None if now.saturating_sub(start) >= first_output_ms => Some((
            FindingKind::NoFirstOutput,
            format!(
                "No child output received for {}s of observation after confirmed command start.",
                now.saturating_sub(start) / 1000
            ),
        )),
        Some(last) => {
            let age = now.saturating_sub(last.max(step.unwrap_or(start)).max(start));
            (age >= quiet_ms).then(|| {
                (
                    FindingKind::QuietAttempt,
                    format!(
                        "No new child output or step transition observed for {}s.",
                        age / 1000
                    ),
                )
            })
        }
        None => None,
    }
}

fn near_reservation(used: u64, reserved: u64) -> bool {
    reserved > 0 && u128::from(used) * 10 >= u128::from(reserved) * 9
}

enum Scope {
    Preparing,
    /// A Running step event can precede the worker's successful spawn.
    AwaitingSpawn,
    Executing {
        since: UnixMillis,
        sample: Freshness,
    },
    Collecting,
    Cleaning,
    Quarantined,
}

pub(crate) struct Health {
    contact: Freshness,
    /// The transport is gone or the attempt is uncertain. An overdue
    /// heartbeat alone cannot prove the machine disconnected.
    disconnected_since: Option<UnixMillis>,
    scope: Scope,
    resumed: Option<UnixMillis>,
    child_output: Option<u64>,
    step_progress: Option<u64>,
    log_truncated: bool,
    measured_cpu: Option<u64>,
}

impl Health {
    pub(crate) fn for_view(c: &Ctx<'_>, view: &JobView) -> Result<Option<Self>> {
        let Some(attempt) = view
            .current_attempt()
            .filter(|a| a.start_committed && a.released_at.is_none())
        else {
            return Ok(None);
        };
        opt_row(
            c.conn,
            &format!(
                "SELECT {COLUMNS} FROM attempts a JOIN machines m ON m.id=a.machine_id
             WHERE a.id=?1 AND a.held=1"
            ),
            params![attempt.id.as_str()],
            |row| Self::read(row, view.phase, c.now),
        )
    }

    pub(crate) fn read(row: &rusqlite::Row<'_>, phase: JobPhase, now: UnixMillis) -> Result<Self> {
        let committed = opt_time(row, "start_committed_at")?;
        let last_contact = opt_time(row, "attempt_contact_at")?;
        let disconnected = flag(row, "uncertain")? || !flag(row, "connected")?;
        let contact = if disconnected {
            Freshness::Unavailable
        } else {
            Freshness::at(now, committed, last_contact)
        };
        let scope = match phase {
            JobPhase::Executing if flag(row, "exited")? => Scope::Cleaning,
            JobPhase::Executing => match opt_time(row, "observation_started_at")? {
                Some(since) => Scope::Executing {
                    since,
                    sample: Freshness::at(now, Some(since), opt_time(row, "usage_sample_at")?),
                },
                None => Scope::AwaitingSpawn,
            },
            JobPhase::Offered | JobPhase::Preparing => Scope::Preparing,
            JobPhase::Collecting => Scope::Collecting,
            JobPhase::Cleaning => Scope::Cleaning,
            JobPhase::Quarantined => Scope::Quarantined,
            _ => {
                return Err(crate::LedgerError::Corrupt(format!(
                    "unexpected held phase {phase:?}"
                )));
            }
        };
        Ok(Self {
            contact,
            disconnected_since: last_contact.or(committed).filter(|_| disconnected),
            scope,
            resumed: opt_time(row, "observation_resumed_at")?,
            child_output: opt_uint(row, "last_child_output_at")?,
            step_progress: opt_uint(row, "last_step_progress_at")?,
            log_truncated: flag(row, "log_truncated")?,
            measured_cpu: opt_uint(row, "measured_cpu_milli")?,
        })
    }

    pub(crate) fn disconnected_since(&self) -> Option<UnixMillis> {
        self.disconnected_since
    }

    /// A confirmed command start can establish an active run even on an
    /// older worker with no resource counters. It cannot certify usage.
    pub(crate) fn executing_since(&self) -> Option<UnixMillis> {
        match self.scope {
            Scope::Executing { since, .. } if self.disconnected_since.is_none() => Some(since),
            _ => None,
        }
    }

    pub(crate) fn has_fresh_sample(&self) -> bool {
        self.contact == Freshness::Current
            && matches!(
                self.scope,
                Scope::Executing {
                    sample: Freshness::Current,
                    ..
                }
            )
    }

    pub(crate) fn progress_at(&self) -> Option<UnixMillis> {
        if self.log_truncated || self.contact != Freshness::Current {
            return None;
        }
        let since = self.executing_since()?;
        Some(
            since
                .max(self.resumed.unwrap_or(since))
                .max(self.child_output.map(UnixMillis).unwrap_or(since))
                .max(self.step_progress.map(UnixMillis).unwrap_or(since)),
        )
    }

    pub(crate) fn findings(
        &self,
        now: UnixMillis,
        check_silence: bool,
        no_output_timeout_secs: Option<u64>,
        reservation: &ResourceVector,
        usage: Option<&UsageSummary>,
        mut add: impl FnMut(FindingKind, String),
    ) {
        if matches!(self.scope, Scope::Quarantined) {
            add(
                FindingKind::CleanupUnverified,
                "The worker could not prove cleanup. The reservation is still held.".into(),
            );
        }
        match self.contact {
            Freshness::Unavailable => {
                add(
                    FindingKind::TelemetryUnavailable,
                    "Worker contact for this attempt is unconfirmed.".into(),
                );
                return;
            }
            Freshness::AwaitingFirst => return,
            Freshness::Current => {}
        }
        let Scope::Executing { since, sample } = self.scope else {
            return;
        };
        if check_silence && no_output_timeout_secs != Some(0) {
            if self.log_truncated {
                add(
                    FindingKind::TelemetryUnavailable,
                    "The log was truncated. Child output can no longer establish progress.".into(),
                );
            } else if let Some((kind, message)) = quiet(
                now.0,
                since.max(self.resumed.unwrap_or(since)).0,
                self.child_output,
                self.step_progress,
                no_output_timeout_secs,
            ) {
                add(kind, message);
            }
        }
        match sample {
            Freshness::AwaitingFirst => return,
            Freshness::Unavailable => {
                add(
                    FindingKind::TelemetryUnavailable,
                    "No recent timestamped CPU or memory measurement for this attempt.".into(),
                );
                return;
            }
            Freshness::Current => {}
        }
        if let Some(cpu) = self.measured_cpu
            && near_reservation(cpu, reservation.cpu_milli)
        {
            add(
                FindingKind::HighCpu,
                format!(
                    "Measured {cpu} milli-CPUs against {} reserved.",
                    reservation.cpu_milli
                ),
            );
        }
        if let Some(usage) = usage
            && near_reservation(usage.memory_current_bytes, reservation.memory_bytes)
        {
            add(
                FindingKind::HighMemory,
                format!(
                    "Current memory {} bytes against {} reserved.",
                    usage.memory_current_bytes, reservation.memory_bytes
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quiet_requires_child_start_and_observed_inactivity() {
        assert!(quiet(120_000, 1, None, None, None).is_none());
        assert!(matches!(
            quiet(120_001, 1, None, None, None),
            Some((FindingKind::NoFirstOutput, _))
        ));
        assert!(quiet(700_000, 1, Some(40), Some(650_000), None).is_none());
        assert!(matches!(
            quiet(700_000, 1, Some(100_000), None, None),
            Some((FindingKind::QuietAttempt, _))
        ));
        assert!(!near_reservation(0, 0));
        assert!(near_reservation(90, 100));
    }

    #[test]
    fn quiet_respects_no_output_timeout_budget() {
        // Explicit 0 disables output-silence findings.
        assert!(quiet(10_000_000, 1, None, None, Some(0)).is_none());
        assert!(quiet(10_000_000, 1, Some(100), None, Some(0)).is_none());
        // Longer timeout (90m = 5400s) raises both first-output and quiet thresholds.
        assert!(quiet(5_400_000, 1, None, None, Some(5400)).is_none());
        assert!(matches!(
            quiet(5_400_001, 1, None, None, Some(5400)),
            Some((FindingKind::NoFirstOutput, _))
        ));
        assert!(quiet(5_499_999, 1, Some(100_000), None, Some(5400)).is_none());
        assert!(matches!(
            quiet(5_500_000, 1, Some(100_000), None, Some(5400)),
            Some((FindingKind::QuietAttempt, _))
        ));
        // Shorter timeout keeps the default floor so findings are not noisier than default.
        assert!(quiet(120_000, 1, None, None, Some(60)).is_none());
        assert!(quiet(699_999, 1, Some(100_000), None, Some(60)).is_none());
        assert!(matches!(
            quiet(700_000, 1, Some(100_000), None, Some(60)),
            Some((FindingKind::QuietAttempt, _))
        ));
    }
}
