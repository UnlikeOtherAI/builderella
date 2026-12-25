//! Pressure response: hysteresis, CPU limits and who is paused.

use crate::admission::{cpu_view, fresh_telemetry, is_offender};
use crate::format::{gib, secs};
use crate::{Action, Grant, Input, ProtectConfig};
use bella_core::job::{Priority, RetryClass};
use bella_core::machine::{PressureLevel, Telemetry};
use bella_core::{AttemptId, UnixMillis};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

/// Samples closer together than this are merged into one record, keeping
/// the worse reading, so a fast caller cannot grow the record without bound.
const MIN_SAMPLE_SPACING: Duration = Duration::from_millis(100);

/// One recorded observation, or several merged ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    /// Timestamp of the first observation in this record.
    from: UnixMillis,
    /// Timestamp of the last observation in this record.
    at: UnixMillis,
    pressure: PressureLevel,
    /// Available memory was below the policy floor.
    below_floor: bool,
    /// Free disk was below the policy floor.
    disk_low: bool,
    cpu_external_milli: u64,
}

/// Rolling record of memory pressure, floor breaches and foreground CPU
/// use, plus what the worker has applied so far.
///
/// The worker owns one `History` for the life of its protection loop. It
/// changes only through [`History::observe`] (one telemetry sample) and
/// [`History::record`] (the actions that were applied); [`actions`] reads it.
/// Durations are measured between sample timestamps, so a condition counts
/// as sustained only on the evidence of samples that actually cover that
/// time: a repeated sample adds nothing, and a hole longer than
/// `telemetry_max_age` starts the count again.
///
/// A fresh `History` (after a worker restart) has admission open and no
/// limits applied; every grace period starts over.
#[derive(Clone, Debug, Default)]
pub struct History {
    samples: VecDeque<Sample>,
    admission_stopped: Option<String>,
    /// When a grant was last paused or resumed.
    last_pause_change_at: Option<UnixMillis>,
    /// Limits recorded as applied. A started grant with no entry runs at
    /// its reservation.
    cpu_limits: BTreeMap<AttemptId, u64>,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the telemetry sample in `input`. Call once per protection
    /// interval, before [`actions`].
    ///
    /// A sample that is missing, not fresh or already recorded adds
    /// nothing. A sample older than the newest recorded one means the wall
    /// clock stepped back: the record restarts from it. State kept for
    /// attempts that no longer hold a grant is dropped.
    pub fn observe(&mut self, input: &Input) {
        let held = |id: &AttemptId| input.grants.iter().any(|g| &g.attempt_id == id);
        self.cpu_limits.retain(|id, _| held(id));

        let Ok(telemetry) = fresh_telemetry(input) else {
            return;
        };
        let sample = Sample {
            from: telemetry.sampled_at,
            at: telemetry.sampled_at,
            pressure: telemetry.memory_pressure,
            below_floor: telemetry.memory_available_bytes
                < input.policy.available_memory_floor_bytes,
            disk_low: telemetry.disk_free_bytes
                < input.policy.disk_floor_bytes(telemetry.disk_total_bytes),
            cpu_external_milli: telemetry.cpu_external_milli(),
        };
        match self.samples.back().copied() {
            Some(last) if sample.at == last.at => return,
            Some(last) if sample.at < last.at => {
                self.samples.clear();
                self.samples.push_back(sample);
            }
            Some(last) if sample.at.since(last.from) < MIN_SAMPLE_SPACING => {
                if let Some(slot) = self.samples.back_mut() {
                    slot.at = sample.at;
                    slot.pressure = slot.pressure.max(sample.pressure);
                    slot.below_floor |= sample.below_floor;
                    slot.disk_low |= sample.disk_low;
                    slot.cpu_external_milli =
                        slot.cpu_external_milli.max(sample.cpu_external_milli);
                }
            }
            _ => self.samples.push_back(sample),
        }

        // Keep twice the longest period any decision looks back over.
        let config = input.config;
        let longest = [
            config.pressure_warning_grace,
            config.pressure_critical_grace,
            config.floor_breach_grace,
            config.recovery_period,
            config.cpu_restore_delay,
        ]
        .into_iter()
        .max()
        .unwrap_or_default();
        let keep = longest
            .saturating_mul(2)
            .saturating_add(config.telemetry_max_age);
        let cutoff = sample.at.minus(keep);
        while self.samples.front().is_some_and(|s| s.at < cutoff) {
            self.samples.pop_front();
        }
    }

    /// Record actions the worker has applied. Until a
    /// [`Action::StopAdmission`], limit or pause is recorded, [`actions`]
    /// keeps proposing it.
    pub fn record(&mut self, applied: &[Action], now: UnixMillis) {
        for action in applied {
            match action {
                Action::StopAdmission { reason } => {
                    self.admission_stopped = Some(reason.clone());
                }
                Action::ResumeAdmission => self.admission_stopped = None,
                Action::SetCpuLimit {
                    attempt_id,
                    cpu_milli,
                } => {
                    self.cpu_limits.insert(attempt_id.clone(), *cpu_milli);
                }
                Action::Pause { .. } | Action::Resume { .. } => {
                    self.last_pause_change_at = Some(now);
                }
            }
        }
    }

    /// The reason admission is stopped, between a recorded
    /// [`Action::StopAdmission`] and the next [`Action::ResumeAdmission`].
    /// While this is `Some` the worker refuses every offer.
    pub fn admission_stopped(&self) -> Option<&str> {
        self.admission_stopped.as_deref()
    }

    /// The CPU limit recorded as applied to this attempt, if any.
    pub fn cpu_limit(&self, attempt_id: &AttemptId) -> Option<u64> {
        self.cpu_limits.get(attempt_id).copied()
    }

    /// How long `holds` has been true of every sample up to the newest
    /// one, with no hole longer than `max_gap`. `None` when it is not true
    /// of the newest sample.
    fn run(&self, max_gap: Duration, holds: impl Fn(&Sample) -> bool) -> Option<Duration> {
        let newest = self.samples.back()?;
        if !holds(newest) {
            return None;
        }
        let mut start = newest;
        for sample in self.samples.iter().rev().skip(1) {
            if !holds(sample) || start.from.since(sample.at) > max_gap {
                break;
            }
            start = sample;
        }
        Some(newest.at.since(start.from))
    }

    /// Highest foreground CPU use among samples newer than `window`.
    fn peak_external(&self, window: Duration) -> u64 {
        let Some(newest) = self.samples.back() else {
            return 0;
        };
        self.samples
            .iter()
            .rev()
            .take_while(|s| s.at.plus(window) > newest.at)
            .map(|s| s.cpu_external_milli)
            .max()
            .unwrap_or(0)
    }
}

fn elevated(sample: &Sample) -> bool {
    sample.pressure >= PressureLevel::Warning
}

fn critical(sample: &Sample) -> bool {
    sample.pressure >= PressureLevel::Critical
}

fn below_floor(sample: &Sample) -> bool {
    sample.below_floor
}

fn disk_low(sample: &Sample) -> bool {
    sample.disk_low
}

/// `Unknown` pressure is not elevated: on a host that reports no pressure
/// level, the available-memory floor is the signal.
fn calm(sample: &Sample) -> bool {
    !elevated(sample) && !sample.below_floor
}

/// Work that ends by itself and gives its resources back then.
fn works(grant: &Grant) -> bool {
    grant.started && grant.working && !grant.paused
}

/// What the worker should do now to protect the host. Call after
/// [`History::observe`]; pass what was applied to [`History::record`].
///
/// Without a fresh sample only a paused grant that nothing is running beside
/// is resumed. Otherwise, in this order:
///
/// * [`Action::StopAdmission`] once memory pressure has stayed at `Warning`
///   or above for `pressure_warning_grace`, `Critical` for
///   `pressure_critical_grace`, or available memory below the floor for
///   `floor_breach_grace`.
/// * [`Action::SetCpuLimit`] for started grants whose limit should change.
///   When foreground CPU use exceeds its entitlement the reduced managed
///   ceiling is shared in proportion to the reservations, never below
///   `min_cpu_milli_per_attempt`, so the limits can add up to more than the
///   ceiling when that minimum binds. While admission is stopped each grant
///   is also held to `pressure_cpu_percent` of its reservation. Limits drop
///   at once and rise only after `cpu_restore_delay` of quieter foreground.
///   A boost suspends the foreground reduction, not the pressure one.
/// * At most one [`Action::Pause`], and none within `pause_cooldown` of the
///   last pause or resume, when pressure has been `Critical`, or memory or
///   disk below its floor, for the grace period, and another grant keeps
///   running.
/// * At most one [`Action::Resume`]: at once when nothing else is running,
///   whatever the pressure, and otherwise once the host has been calm for
///   `recovery_period`.
/// * [`Action::ResumeAdmission`] once pressure has been normal and memory
///   above the floor for `recovery_period`, and nothing is paused any more.
///
/// The one to pause is the first of the running grants ordered by: over its
/// reservation first, then lowest priority, then `Pure` before
/// `IsolatedSideEffects`, then most recently started. For a lack of disk
/// only grants over their disk reservation count, the biggest first. An
/// `ExternalSideEffects` grant and an environment are never paused: what
/// they talk to does not wait. Paused grants go on in the opposite order.
pub fn actions(input: &Input, history: &History) -> Vec<Action> {
    let mut out = Vec::new();
    // Something has to finish for the host to recover, so this waits for
    // neither calm nor a sample.
    let next = next_to_resume(input);
    let idle = !input.grants.iter().any(works);
    let Ok(telemetry) = fresh_telemetry(input) else {
        if idle {
            out.extend(next.map(resume));
        }
        return out;
    };
    let config = input.config;
    let floor = input.policy.available_memory_floor_bytes;
    let available = telemetry.memory_available_bytes;

    // Sustained conditions need the record to end at this very sample.
    let synced = history
        .samples
        .back()
        .is_some_and(|s| s.at == telemetry.sampled_at);
    let sustained = |grace: Duration, holds: fn(&Sample) -> bool| {
        if !synced {
            return None;
        }
        history
            .run(config.telemetry_max_age, holds)
            .filter(|run| *run >= grace)
    };
    let critical_for = sustained(config.pressure_critical_grace, critical);
    let breach_for = sustained(config.floor_breach_grace, below_floor);
    let warning_for = sustained(config.pressure_warning_grace, elevated);
    let calm_for = sustained(config.recovery_period, calm);
    let disk_low_for = sustained(config.floor_breach_grace, disk_low);
    let disk_ok_for = sustained(config.recovery_period, |s| !disk_low(s));

    // Conditions that call for a pause.
    let relief = if let Some(run) = critical_for {
        Some(format!(
            "memory pressure has been critical for {} (grace {}), available {}",
            secs(run),
            secs(config.pressure_critical_grace),
            gib(available)
        ))
    } else {
        breach_for.map(|run| {
            format!(
                "available memory {} has been below the {} floor for {} (grace {})",
                gib(available),
                gib(floor),
                secs(run),
                secs(config.floor_breach_grace)
            )
        })
    };
    let distress = relief.clone().or_else(|| {
        warning_for.map(|run| {
            format!(
                "memory pressure has been at warning or above for {} (grace {}), available {}",
                secs(run),
                secs(config.pressure_warning_grace),
                gib(available)
            )
        })
    });

    let stopped = history.admission_stopped.is_some();
    if let (false, Some(reason)) = (stopped, &distress) {
        out.push(Action::StopAdmission {
            reason: reason.clone(),
        });
    }
    let recovered = distress.is_none() && calm_for.is_some();
    let resume_admission = stopped && recovered && next.is_none();

    let throttled = distress.is_some() || (stopped && !recovered);
    for plan in cpu_plan(input, telemetry, history, synced, throttled) {
        let reserved = plan.grant.reserved.cpu_milli;
        let applied = history
            .cpu_limit(&plan.grant.attempt_id)
            .unwrap_or(reserved);
        if plan.limit == applied {
            continue;
        }
        let at_bound = plan.limit == reserved || plan.limit == plan.lowest;
        if at_bound || plan.limit.abs_diff(applied) >= config.cpu_limit_step_milli {
            out.push(Action::SetCpuLimit {
                attempt_id: plan.grant.attempt_id.clone(),
                cpu_milli: plan.limit,
            });
        }
    }

    let cooled = history
        .last_pause_change_at
        .is_none_or(|at| at > input.now || input.now.since(at) >= config.pause_cooldown);
    let calm_enough = recovered && disk_ok_for.is_some() && cooled;
    if let Some(next) = next
        && (idle || calm_enough)
    {
        out.push(resume(next));
    } else if cooled {
        let short_of_disk = disk_low_for.map(|run| {
            format!(
                "free disk {} has been below its floor for {} (grace {})",
                gib(telemetry.disk_free_bytes),
                secs(run),
                secs(config.floor_breach_grace)
            )
        });
        let chosen = match (relief, short_of_disk) {
            (Some(cause), _) => choose(
                input,
                |_| true,
                |a, b| pause_rank(a, config).cmp(&pause_rank(b, config)),
            )
            .map(|grant| (grant, cause)),
            (None, Some(cause)) => choose(
                input,
                |g| g.disk_excess() > 0,
                |a, b| b.disk_excess().cmp(&a.disk_excess()),
            )
            .map(|grant| (grant, cause)),
            (None, None) => None,
        };
        if let Some((grant, cause)) = chosen {
            out.push(Action::Pause {
                attempt_id: grant.attempt_id.clone(),
                reason: format!("{cause}; pausing {}", describe(grant, config)),
            });
        }
    }

    if resume_admission {
        out.push(Action::ResumeAdmission);
    }
    out
}

fn resume(grant: &Grant) -> Action {
    Action::Resume {
        attempt_id: grant.attempt_id.clone(),
    }
}

/// The paused grant that goes on first.
fn next_to_resume<'a>(input: &Input<'a>) -> Option<&'a Grant> {
    input
        .grants
        .iter()
        .filter(|g| g.started && g.paused)
        .max_by(|a, b| pause_rank(a, input.config).cmp(&pause_rank(b, input.config)))
}

/// The name `docs/architecture.md` §6.10 gives [`actions`].
pub fn pressure_actions(input: &Input, history: &History) -> Vec<Action> {
    actions(input, history)
}

struct CpuPlan<'a> {
    grant: &'a Grant,
    /// The limit the grant should run at.
    limit: u64,
    /// The lowest limit this grant may be given.
    lowest: u64,
}

/// The CPU limit each running grant should have.
fn cpu_plan<'a>(
    input: &Input<'a>,
    telemetry: &Telemetry,
    history: &History,
    synced: bool,
    throttled: bool,
) -> Vec<CpuPlan<'a>> {
    let config = input.config;
    let static_cpu = input.policy.managed_ceiling(input.hardware).cpu_milli;
    let mut external = telemetry.cpu_external_milli();
    if synced {
        external = external.max(history.peak_external(config.cpu_restore_delay));
    }
    let ceiling = u128::from(cpu_view(input, static_cpu, external).ceiling);
    let percent = u128::from(config.pressure_cpu_percent.min(100));

    let shares: Vec<(&Grant, u128)> = input
        .grants
        .iter()
        .filter(|g| g.started && !g.paused)
        .map(|g| {
            let reserved = u128::from(g.reserved.cpu_milli);
            let share = if throttled {
                reserved * percent / 100
            } else {
                reserved
            };
            (g, share)
        })
        .collect();
    let wanted: u128 = shares.iter().map(|(_, share)| share).sum();

    shares
        .into_iter()
        .map(|(grant, share)| {
            let reserved = grant.reserved.cpu_milli;
            let lowest = config.min_cpu_milli_per_attempt.min(reserved);
            let fair = if wanted > ceiling {
                ceiling * share / wanted
            } else {
                share
            };
            let limit = u64::try_from(fair)
                .unwrap_or(reserved)
                .clamp(lowest, reserved);
            CpuPlan {
                grant,
                limit,
                lowest,
            }
        })
        .collect()
}

/// The grant to pause, if any may be: the first in `order` of those that
/// `helps`. One that keeps running must remain.
fn choose<'a>(
    input: &Input<'a>,
    helps: impl Fn(&Grant) -> bool,
    order: impl Fn(&Grant, &Grant) -> Ordering,
) -> Option<&'a Grant> {
    let working: Vec<&Grant> = input.grants.iter().filter(|g| works(g)).collect();
    if working.len() < 2 {
        return None;
    }
    working
        .into_iter()
        .filter(|g| g.retry_class != RetryClass::ExternalSideEffects && helps(g))
        .min_by(|a, b| order(a, b))
}

/// Sort key of a grant; the smallest is paused first.
fn pause_rank<'a>(
    grant: &'a Grant,
    config: &ProtectConfig,
) -> (
    bool,
    Priority,
    u8,
    Reverse<UnixMillis>,
    Reverse<&'a AttemptId>,
) {
    let retry = match grant.retry_class {
        RetryClass::Pure => 0,
        RetryClass::IsolatedSideEffects => 1,
        RetryClass::ExternalSideEffects => 2,
    };
    (
        !is_offender(grant, config),
        grant.priority,
        retry,
        // An unknown start time counts as the oldest.
        Reverse(grant.started_at.unwrap_or(UnixMillis(0))),
        Reverse(&grant.attempt_id),
    )
}

fn describe(grant: &Grant, config: &ProtectConfig) -> String {
    let (used, reserved) = (gib(grant.memory_in_use()), gib(grant.reserved.memory_bytes));
    let usage = if is_offender(grant, config) {
        format!(
            "uses {used} of memory against a {reserved} reservation ({} over)",
            gib(grant.memory_excess())
        )
    } else {
        format!("uses {used} of memory within a {reserved} reservation")
    };
    format!("attempt {}, which {usage}", grant.attempt_id)
}
