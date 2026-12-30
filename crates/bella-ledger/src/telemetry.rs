//! Ingest contact and scope measurements independently. The worker clock is
//! used only for sample age and CPU deltas. Freshness uses the ledger clock.
use crate::Result;
use crate::db::{Ctx, clamp_int, exec, flag, ms, opt_row, opt_time, opt_uint, to_json, uint};
use bella_core::UnixMillis;
use bella_core::measurement::MeasurementCoverage;
use bella_core::protocol::{AttemptReport, Heartbeat, LocalAttemptState, UsageSummary};
use rusqlite::params;
use std::borrow::Cow;

pub(crate) const FRESH_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Freshness {
    AwaitingFirst,
    Current,
    Unavailable,
}

impl Freshness {
    pub(crate) fn at(now: UnixMillis, since: Option<UnixMillis>, last: Option<UnixMillis>) -> Self {
        match last {
            Some(t) if t <= now && now.0 - t.0 <= FRESH_MS => Self::Current,
            None if since.is_some_and(|t| t <= now && now.0 - t.0 < FRESH_MS) => {
                Self::AwaitingFirst
            }
            _ => Self::Unavailable,
        }
    }
}

/// The worker timestamp orders samples and measures the CPU interval.
/// Only the translated time is comparable to the ledger clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    worker_at: UnixMillis,
    observed_at: UnixMillis,
    cpu_ms: u64,
    milli: Option<u64>,
}

impl Sample {
    fn from_report(
        report: &AttemptReport,
        sent_at: UnixMillis,
        now: UnixMillis,
        started: Option<UnixMillis>,
    ) -> Option<Self> {
        if !matches!(
            report.state,
            LocalAttemptState::Running | LocalAttemptState::EnvironmentHeld
        ) {
            return None;
        }
        let worker_at = report.usage_sampled_at?;
        let age = sent_at.0.checked_sub(worker_at.0)?;
        if worker_at < started? || age > FRESH_MS {
            return None;
        }
        Some(Self {
            worker_at,
            observed_at: UnixMillis(now.0.saturating_sub(age)),
            cpu_ms: report.usage.as_ref()?.cpu_time_ms,
            milli: None,
        })
    }

    fn rate_since(&self, previous: Self) -> Option<u64> {
        let elapsed = self.worker_at.0.checked_sub(previous.worker_at.0)?;
        let gap = self.observed_at.0.checked_sub(previous.observed_at.0)?;
        if !(1000..=FRESH_MS).contains(&elapsed) || gap > FRESH_MS {
            return None;
        }
        let cpu = self.cpu_ms.checked_sub(previous.cpu_ms)?;
        u64::try_from(u128::from(cpu) * 1000 / u128::from(elapsed)).ok()
    }
}

struct Cursor {
    contact: Option<UnixMillis>,
    observation_started: Option<UnixMillis>,
    worker_started: Option<UnixMillis>,
    sealed: bool,
    sample: Option<Sample>,
}

impl Cursor {
    /// Preserve the last measurement across contact-only heartbeats. An
    /// equal timestamp may carry a new peak or pause flag, never a new time
    /// or CPU interval. Exit seals all counters before cleanup begins.
    fn observe<'a>(
        &mut self,
        report: &'a AttemptReport,
        sent_at: UnixMillis,
        now: UnixMillis,
    ) -> Option<Cow<'a, UsageSummary>> {
        let usage = report.usage.as_ref()?;
        if self.sealed {
            return None;
        }
        let Some(mut next) = Sample::from_report(report, sent_at, now, self.worker_started) else {
            // Expose early mount information and legacy counters, but never
            // certify these as a measurement or replace a valid baseline.
            return self.sample.is_none().then(|| {
                Cow::Owned(UsageSummary {
                    coverage: Some(
                        MeasurementCoverage::Unavailable.with_observation(usage.coverage),
                    ),
                    ..usage.clone()
                })
            });
        };
        if let Some(previous) = self.sample {
            match next.worker_at.cmp(&previous.worker_at) {
                std::cmp::Ordering::Less => return None,
                std::cmp::Ordering::Equal => return Some(Cow::Borrowed(usage)),
                std::cmp::Ordering::Greater => next.milli = next.rate_since(previous),
            }
        }
        self.sample = Some(next);
        Some(Cow::Borrowed(usage))
    }
}

pub(crate) fn accept(
    c: &Ctx<'_>,
    heartbeat: &Heartbeat,
    report: &AttemptReport,
    reconciled: bool,
) -> Result<()> {
    let attempt = &report.attempt;
    let id = attempt.attempt_id.as_str();
    // Both statements are in the same writer transaction. Ownership and
    // generation are checked before accepting either kind of evidence.
    let Some(mut cursor) = opt_row(
        c.conn,
        "SELECT attempt_contact_at, observation_started_at, started_at, outcome IS NOT NULL,
                usage_sent_at, usage_sample_at, cpu_time_ms, measured_cpu_milli
         FROM attempts WHERE id=?1 AND machine_id=?2 AND generation=?3 AND held=1 AND job_id=?4",
        params![
            id,
            heartbeat.machine_id.as_str(),
            attempt.generation,
            report.job_id.as_str()
        ],
        |row| {
            let start = opt_time(row, 1)?;
            Ok(Cursor {
                contact: opt_time(row, 0)?,
                observation_started: start,
                worker_started: opt_time(row, 2)?.filter(|_| start.is_some()),
                sealed: flag(row, 3)?,
                sample: match (opt_time(row, 4)?, opt_time(row, 5)?) {
                    (Some(worker_at), Some(observed_at)) => Some(Sample {
                        worker_at,
                        observed_at,
                        cpu_ms: uint(row, 6)?,
                        milli: opt_uint(row, 7)?,
                    }),
                    _ => None,
                },
            })
        },
    )?
    else {
        return Ok(());
    };

    let interrupted = !reconciled
        || Freshness::at(c.now, cursor.observation_started, cursor.contact)
            == Freshness::Unavailable;
    let usage = if reconciled {
        cursor
            .observe(report, heartbeat.sent_at, c.now)
            .as_deref()
            .map(to_json)
            .transpose()?
    } else {
        None
    };
    let sample = cursor.sample.filter(|_| reconciled);
    exec(c.conn,
        "UPDATE attempts SET attempt_contact_at=?2, observation_resumed_at=COALESCE(?3,observation_resumed_at),
             usage=COALESCE(?4,usage), usage_sent_at=?5, usage_sample_at=?6,
             cpu_time_ms=COALESCE(?7,cpu_time_ms), measured_cpu_milli=?8 WHERE id=?1",
        params![id, reconciled.then_some(ms(c.now)), interrupted.then_some(ms(c.now)), usage,
            sample.map(|s| ms(s.worker_at)), sample.map(|s| ms(s.observed_at)),
            sample.map(|s| clamp_int(s.cpu_ms)), sample.and_then(|s| s.milli).map(clamp_int)],
    )?;
    Ok(())
}
