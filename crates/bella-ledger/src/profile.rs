//! Read-only estimates from comparable, completed attempts. No change to
//! the requested envelope. An exhausted memory limit is censored data.
use crate::db::{all_rows, id, opt_json, text, to_json, uint};
use crate::{Ledger, Result};
use bella_core::job::{JobSpec, Outcome};
use bella_core::platform::Platform;
use bella_core::protocol::UsageSummary;
use bella_core::{MachineId, ProjectId};
use rusqlite::params;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Profile {
    pub advice: Vec<String>,
    /// Offer to release includes transfer, setup, execution and collection.
    pub service_ms: BTreeMap<MachineId, u64>,
}

struct Sample {
    worker: MachineId,
    queue: u64,
    duration: u64,
    outcome: Outcome,
    usage: Option<UsageSummary>,
    current_inventory: bool,
}

fn percentile(data: &mut [u64], percent: usize) -> u64 {
    data.sort_unstable();
    data.get((data.len() * percent).div_ceil(100).saturating_sub(1))
        .copied()
        .unwrap_or(0)
}

fn summarize(samples: Vec<Sample>, reserved: u64) -> Profile {
    let mut workers = BTreeMap::<MachineId, Vec<u64>>::new();
    let (mut peaks, mut queue, mut duration, mut cpu, mut disk) =
        (vec![], vec![], vec![], vec![], vec![]);
    let mut exhausted = 0;
    for s in samples {
        if let Outcome::ResourceExhausted { detail } = &s.outcome
            && detail.starts_with("the attempt hit its memory limit ")
            && let Some(limit) = detail
                .split_once("against a limit of ")
                .and_then(|(_, s)| s.split_once(" bytes"))
                .and_then(|(s, _)| s.parse::<u64>().ok())
        {
            exhausted = exhausted.max(limit);
        }
        if !s.outcome.is_success() || s.duration == 0 {
            continue;
        }
        if s.current_inventory {
            workers.entry(s.worker).or_default().push(s.duration);
        }
        queue.push(s.queue);
        duration.push(s.duration);
        if let Some(u) = s.usage {
            if u.memory_peak_bytes > 0 {
                peaks.push(u.memory_peak_bytes);
            }
            if u.disk_bytes > 0 {
                disk.push(u.disk_bytes);
            }
            if u.cpu_time_ms > 0 {
                cpu.push(u.cpu_time_ms);
            }
        }
    }
    let mut report = Profile::default();
    if !duration.is_empty() {
        report.advice.push(format!("{} comparable released successes. Median queue {} ms, median offer to release {} ms, P95 {} ms. Median reported CPU time {} ms, maximum observed scratch {} bytes (zero means unavailable).",
            duration.len(),percentile(&mut queue,50),percentile(&mut duration,50),percentile(&mut duration,95),percentile(&mut cpu,50),percentile(&mut disk,100)));
    }
    if exhausted > 0 {
        report.advice.push(format!("A run exhausted a memory limit of {exhausted} bytes. Treat that as a lower bound and review sizing before retrying."));
    }
    if peaks.len() >= 8 || exhausted > 0 {
        let level = if peaks.len() < 40 { 100 } else { 95 };
        let peak = percentile(&mut peaks, level).max(exhausted);
        let suggested = peak.saturating_add(peak.div_ceil(4));
        let suggested = if peaks.len() < 8 || exhausted > 0 {
            suggested.max(reserved)
        } else {
            suggested
        };
        report.advice.push(format!("Advisory memory {} MiB from {} nonzero peak samples (P{level} plus 25% margin, accounting for known limit hits). Reservation unchanged.",suggested.div_ceil(1<<20),peaks.len()));
    } else {
        report.advice.push(format!("Only {} measured peaks. Keep the declared memory reservation until at least 8 samples are available.",peaks.len()));
    }
    for (machine, mut times) in workers {
        if times.len() >= 3 {
            let median = percentile(&mut times, 50);
            let p90 = percentile(&mut times, 90);
            report
                .service_ms
                .insert(machine, median.saturating_add((p90 - median) / 2));
        }
    }
    report
}

impl Ledger {
    /// Bound the search even for heterogeneous ad-hoc jobs. Only exact
    /// resolved specifications and the same origin qualify.
    pub fn execution_profile(
        &self,
        project: &ProjectId,
        spec: &JobSpec,
        origin: Platform,
    ) -> Result<Profile> {
        const RECENT: &str = "WITH recent AS (
                SELECT id, generation, outcome, queued_at, spec, origin_platform, cleanup, cancel_requested
                FROM jobs WHERE project_id=?1 AND recipe=?2 AND phase='finished'
                ORDER BY finished_seq DESC LIMIT 128)
                SELECT a.machine_id, max(0,a.offered_at-j.queued_at),max(0,a.released_at-a.offered_at),
                       j.outcome,a.usage,coalesce(a.cache_inventory=m.inventory,0)
                FROM recent j JOIN attempts a ON a.job_id=j.id AND a.generation=j.generation
                JOIN machines m ON m.id=a.machine_id
                WHERE j.spec=?3 AND j.origin_platform=?4 AND j.cleanup='released' AND j.cancel_requested=0
                  AND a.held=0 AND a.uncertain=0 AND a.released_at IS NOT NULL AND a.start_committed_at IS NOT NULL";
        self.read(|c| {
            let samples = all_rows(
                c.conn,
                RECENT,
                params![
                    project.as_str(),
                    spec.recipe,
                    to_json(spec)?,
                    to_json(&origin)?
                ],
                |r| {
                    Ok(Sample {
                        worker: id(r, 0)?,
                        queue: uint(r, 1)?,
                        duration: uint(r, 2)?,
                        outcome: crate::db::from_json(&text(r, 3)?)?,
                        usage: opt_json(r, 4)?,
                        current_inventory: crate::db::flag(r, 5)?,
                    })
                },
            )?;
            Ok(summarize(samples, spec.envelope.peak.memory_bytes))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(peak: u64) -> Sample {
        Sample {
            worker: MachineId::derive(b"box"),
            queue: 11,
            duration: 100,
            outcome: Outcome::Succeeded,
            usage: Some(UsageSummary {
                memory_peak_bytes: peak,
                ..Default::default()
            }),
            current_inventory: true,
        }
    }
    #[test]
    fn estimates_require_evidence_and_exhaustion_is_a_floor() {
        assert!(summarize(vec![sample(0)], 0).service_ms.is_empty());
        let profile = summarize((1..=8).map(|n| sample(n << 20)).collect(), 50 << 20);
        assert_eq!(profile.service_ms.values().next(), Some(&100));
        assert!(profile.advice.iter().any(|s| s.contains("10 MiB")));
        let mut failed = sample(0);
        failed.outcome=Outcome::ResourceExhausted{detail:"the attempt hit its memory limit 1 time(s): peak 0 bytes against a limit of 16777216 bytes (1 bytes reserved)".into()};
        let profile = summarize(vec![failed], 0);
        assert!(profile.advice.iter().any(|s| s.contains("20 MiB")));
        assert!(profile.service_ms.is_empty());
    }
}
