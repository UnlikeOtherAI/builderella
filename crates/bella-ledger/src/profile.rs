//! Historical execution profiles from comparable, completed attempts.
//! Provides per-machine service time forecasts and safe historical CPU and
//! memory right-sizing (with exhaustion/timeout floors so an OOM or timeout
//! never shrinks a reservation), and the memory of work that is seen to use
//! more than it reserves.
use crate::db::{all_rows, id, ms, opt_json, text, to_json, uint};
use crate::{Ledger, Result, jobs};
use bella_core::UnixMillis;
use bella_core::defaults::MIB;
use bella_core::job::{AD_HOC_RECIPE, JobSpec, Outcome};
use bella_core::platform::Platform;
use bella_core::protocol::UsageSummary;
use bella_core::{Digest, MachineId, ProjectId};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Minimum clean samples before automatic right-sizing reduces an over-reserved
/// CPU or memory envelope.
const RIGHTSIZE_MIN_SAMPLES: usize = 4;
/// Runs that say how much memory the work needs when it is more than it
/// reserves. After as many runs that need less it is no longer reserved.
const GROWTH_SAMPLES: usize = 5;
/// Use beyond the reservation that is not worth reserving.
const GROWTH_TOLERANCE_BYTES: u64 = 128 * MIB;
/// Minimum right-sized memory reservation (512 MiB).
const RIGHTSIZE_MIN_BYTES: u64 = 512 * MIB;
/// Rounding quantum for right-sized memory reservations (256 MiB).
const RIGHTSIZE_QUANTUM_BYTES: u64 = 256 * MIB;
/// Minimum right-sized CPU reservation (1.0 CPU).
const RIGHTSIZE_MIN_CPU_MILLI: u64 = 1000;
/// Rounding quantum for right-sized CPU reservations (0.5 CPU).
const RIGHTSIZE_QUANTUM_CPU_MILLI: u64 = 500;
/// Minimum run wall-clock duration (10 seconds) for CPU averaging to count
/// toward CPU right-sizing (very short jobs can have noisy CPU samples).
const CPU_RIGHTSIZE_MIN_WALL_MS: u64 = 10_000;

/// A timeout older than this no longer counts against a machine.
const TIMEOUT_MEMORY: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// Stable signature of an ad-hoc job's commands (step names, kinds, commands,
/// and working directories), ignoring volatile priority/placement/timeout/env
/// tweaks so repeated ad-hoc runs share historical speed and sizing profiles.
pub fn ad_hoc_command_signature(spec: &JobSpec) -> Digest {
    let items: Vec<_> = spec
        .steps
        .iter()
        .map(|s| (&s.name, s.kind, &s.command, &s.cwd))
        .collect();
    let bytes = serde_json::to_vec(&items).unwrap_or_default();
    Digest::of_bytes(&bytes)
}

/// How long a profile is used while no further run ends. The age of a
/// timeout and a machine's inventory count too, and change without a run.
const REMEMBERED_FOR: Duration = Duration::from_secs(5 * 60);
/// Profiles that are kept at once.
const REMEMBERED: usize = 512;

/// Typed cache key for [`Ledger::execution_profile`] — avoids per-call JSON
/// serialization and SHA-256 hashing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProfileKey {
    project: ProjectId,
    recipe: String,
    commands: Option<Digest>,
    origin: Platform,
    memory_bytes: u64,
    cpu_milli: u64,
    timeout_secs: u64,
    has_caches: bool,
}

/// A [`Profile`] and the ledger version it was computed at.
pub(crate) struct Remembered {
    finished_version: u64,
    at: UnixMillis,
    profile: Profile,
}

#[derive(Clone, Default)]
pub struct Profile {
    pub advice: Vec<String>,
    /// Offer to release includes transfer, setup, execution and collection.
    pub service_ms: BTreeMap<MachineId, u64>,
    /// The memory to reserve in bytes: more than declared when one of the
    /// latest runs used more, less when recent clean runs consistently
    /// peaked well below the declared reservation with zero memory limit
    /// exhaustions. `None` keeps the declared reservation.
    pub suggested_memory_bytes: Option<u64>,
    /// Safe right-sized CPU reservation in milli-CPUs when recent clean runs
    /// consistently averaged well below the declared CPU reservation with zero
    /// timeouts. `None` keeps the declared reservation.
    pub suggested_cpu_milli: Option<u64>,
    /// Machines whose latest runs all hit the time limit, and how many did
    /// in a row. A timeout says only that the run needed longer than the
    /// limit, so it never counts as a service time.
    pub timed_out_on: BTreeMap<MachineId, u32>,
    /// Machines that completed the work and have not timed out on it since.
    pub passed_on: BTreeSet<MachineId>,
}

/// Recent completed-run resource utilization summary for a recipe (or matching
/// ad-hoc command), used to advise submitters at reservation time when past
/// runs used much less CPU or memory than requested.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UtilizationHistory {
    /// Comparable released successful runs with nonzero duration.
    pub completed_runs: usize,
    /// Number of clean runs with a measured nonzero memory peak.
    pub memory_samples: usize,
    /// Peak memory of the most recent measured run, in bytes.
    pub last_memory_peak_bytes: Option<u64>,
    /// Median peak memory across measured runs, in bytes.
    pub median_memory_peak_bytes: u64,
    /// Maximum peak memory across recent measured runs, in bytes.
    pub high_memory_peak_bytes: u64,
    /// Highest memory limit exhausted across recent runs (`0` if none).
    pub exhausted_memory_limit_bytes: u64,
    /// Number of clean runs (>= 10 s wall time) with measured nonzero CPU time.
    pub cpu_samples: usize,
    /// Average CPU use (milli-CPUs) of the most recent measured run.
    pub last_avg_cpu_milli: Option<u64>,
    /// Median average CPU use (milli-CPUs) across measured runs.
    pub median_avg_cpu_milli: u64,
    /// Maximum average CPU across recent measured runs, in milli-CPUs.
    pub high_avg_cpu_milli: u64,
    /// True when any recent comparable run timed out (suppresses CPU shrink advice).
    pub any_timed_out: bool,
}

#[derive(Clone)]
struct UtilizationSample {
    exec_ms: u64,
    outcome: Outcome,
    usage: Option<UsageSummary>,
}

fn memory_limit_hit(outcome: &Outcome) -> Option<u64> {
    if let Outcome::ResourceExhausted { detail } = outcome
        && detail.starts_with("the attempt hit its memory limit ")
    {
        return detail
            .split_once("against a limit of ")
            .and_then(|(_, s)| s.split_once(" bytes"))
            .and_then(|(s, _)| s.parse::<u64>().ok());
    }
    None
}

/// Summarize newest-first comparable runs into [`UtilizationHistory`].
fn summarize_utilization(samples: Vec<UtilizationSample>) -> UtilizationHistory {
    let mut history = UtilizationHistory::default();
    let mut peaks = Vec::new();
    let mut avg_cpus = Vec::new();
    for s in samples {
        if matches!(s.outcome, Outcome::TimedOut { .. }) {
            history.any_timed_out = true;
        }
        if let Some(limit) = memory_limit_hit(&s.outcome) {
            history.exhausted_memory_limit_bytes = history.exhausted_memory_limit_bytes.max(limit);
        }
        if !s.outcome.is_success() || s.exec_ms == 0 {
            continue;
        }
        history.completed_runs += 1;
        let Some(u) = s.usage else {
            continue;
        };
        if u.memory_peak_bytes > 0 {
            if history.last_memory_peak_bytes.is_none() {
                history.last_memory_peak_bytes = Some(u.memory_peak_bytes);
            }
            peaks.push(u.memory_peak_bytes);
        }
        if u.cpu_time_ms > 0 && s.exec_ms >= CPU_RIGHTSIZE_MIN_WALL_MS {
            let avg_milli = u.cpu_time_ms.saturating_mul(1000).div_ceil(s.exec_ms);
            if history.last_avg_cpu_milli.is_none() {
                history.last_avg_cpu_milli = Some(avg_milli);
            }
            avg_cpus.push(avg_milli);
        }
    }
    if !peaks.is_empty() {
        history.memory_samples = peaks.len();
        history.median_memory_peak_bytes = percentile(&mut peaks, 50);
        history.high_memory_peak_bytes = percentile(&mut peaks, 100);
    }
    if !avg_cpus.is_empty() {
        history.cpu_samples = avg_cpus.len();
        history.median_avg_cpu_milli = percentile(&mut avg_cpus, 50);
        history.high_avg_cpu_milli = percentile(&mut avg_cpus, 100);
    }
    history
}

#[derive(Clone)]
struct Sample {
    worker: MachineId,
    queue: u64,
    duration: u64,
    outcome: Outcome,
    usage: Option<UsageSummary>,
    current_inventory: bool,
    /// Finished with a time limit at least as long as today's, recently
    /// enough to still count. Only then does a timeout count.
    comparable_timeout: bool,
}

fn percentile(data: &mut [u64], percent: usize) -> u64 {
    data.sort_unstable();
    data.get((data.len() * percent).div_ceil(100).saturating_sub(1))
        .copied()
        .unwrap_or(0)
}

fn round_up(value: u64, quantum: u64) -> u64 {
    if quantum == 0 {
        return value;
    }
    value.div_ceil(quantum).saturating_mul(quantum)
}

/// Where the work completes and where it runs out of time. `samples` are
/// newest first. An ordinary failure says nothing either way.
fn reliability(samples: &[Sample]) -> (BTreeMap<MachineId, u32>, BTreeSet<MachineId>) {
    let mut timed_out = BTreeMap::<MachineId, u32>::new();
    let mut passed = BTreeSet::new();
    let mut settled = BTreeSet::new();
    for sample in samples {
        if settled.contains(&sample.worker) {
            continue;
        }
        if sample.outcome.is_success() {
            settled.insert(sample.worker.clone());
            if !timed_out.contains_key(&sample.worker) {
                passed.insert(sample.worker.clone());
            }
        } else if matches!(sample.outcome, Outcome::TimedOut { .. }) && sample.comparable_timeout {
            *timed_out.entry(sample.worker.clone()).or_default() += 1;
        }
    }
    (timed_out, passed)
}

/// `samples` are newest first.
fn summarize(
    samples: Vec<Sample>,
    reserved_mem: u64,
    reserved_cpu_milli: u64,
    has_caches: bool,
) -> Profile {
    let (timed_out_on, passed_on) = reliability(&samples);
    // Evidence that a run needed more than it was given, whichever way the
    // worker found out. Such work is never right-sized downwards.
    let ran_out_of_memory = samples
        .iter()
        .any(|s| matches!(s.outcome, Outcome::ResourceExhausted { .. }));
    // However such a run ended, it did use that much.
    let used = samples
        .iter()
        .filter_map(|s| s.usage.as_ref())
        .map(|usage| usage.memory_peak_bytes)
        .filter(|peak| *peak > 0)
        .take(GROWTH_SAMPLES)
        .max()
        .unwrap_or(0);
    let mut workers = BTreeMap::<MachineId, Vec<u64>>::new();
    let mut workers_all = BTreeMap::<MachineId, Vec<u64>>::new();
    let (mut peaks, mut queue, mut duration, mut cpu, mut avg_cpus, mut disk) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    let mut exhausted = 0;
    let mut any_timed_out = false;
    let mut has_cold_mem_sample = false;
    let mut has_cold_cpu_sample = false;
    for s in samples {
        if matches!(s.outcome, Outcome::TimedOut { .. }) {
            any_timed_out = true;
        }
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
            workers
                .entry(s.worker.clone())
                .or_default()
                .push(s.duration);
        }
        workers_all.entry(s.worker).or_default().push(s.duration);
        queue.push(s.queue);
        duration.push(s.duration);
        if let Some(u) = s.usage {
            // A run where every declared cache was warm cannot reveal cold-build
            // resource headroom.
            let warm_only = !u.warm_caches.is_empty() && u.cold_caches.is_empty();
            if u.memory_peak_bytes > 0 {
                peaks.push(u.memory_peak_bytes);
                if !warm_only {
                    has_cold_mem_sample = true;
                }
            }
            if u.disk_bytes > 0 {
                disk.push(u.disk_bytes);
            }
            if u.cpu_time_ms > 0 {
                cpu.push(u.cpu_time_ms);
                if s.duration >= CPU_RIGHTSIZE_MIN_WALL_MS {
                    let avg_milli = u.cpu_time_ms.saturating_mul(1000).div_ceil(s.duration);
                    avg_cpus.push(avg_milli);
                    if !warm_only {
                        has_cold_cpu_sample = true;
                    }
                }
            }
        }
    }
    let mut report = Profile {
        timed_out_on,
        passed_on,
        ..Profile::default()
    };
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
            suggested.max(reserved_mem)
        } else {
            suggested
        };
        report.advice.push(format!("Advisory memory {} MiB from {} nonzero peak samples (P{level} plus 25% margin, accounting for known limit hits). Reservation unchanged.",suggested.div_ceil(1<<20),peaks.len()));
    } else {
        report.advice.push(format!("Only {} measured peaks. Keep the declared memory reservation until at least 8 samples are available.",peaks.len()));
    }
    if reserved_mem > 0 && used > reserved_mem.saturating_add(GROWTH_TOLERANCE_BYTES) {
        report.suggested_memory_bytes = Some(round_up(
            used.saturating_add(used / 10),
            RIGHTSIZE_QUANTUM_BYTES,
        ));
    } else if peaks.len() >= RIGHTSIZE_MIN_SAMPLES
        && !ran_out_of_memory
        && reserved_mem > RIGHTSIZE_MIN_BYTES
        && (!has_caches || has_cold_mem_sample)
    {
        // Always bound downward right-sizing by the true maximum (P100), never
        // P95, so rare cold builds are not dropped after a streak of warm runs.
        // Also suppress downward shrinking for bimodal workloads (max >= 2x median),
        // which indicate external or incremental caches whose cold peak jumps sharply.
        let median = percentile(&mut peaks, 50);
        let peak = percentile(&mut peaks, 100);
        let bimodal = median > 0 && peak >= median.saturating_mul(2);
        if !bimodal {
            // Add 30% safety headroom on top of observed maximum peak, round to
            // 256 MiB, and never shrink below 25% of declared or 512 MiB.
            let with_margin = peak.saturating_add(peak.saturating_mul(30).div_ceil(100));
            let floor = RIGHTSIZE_MIN_BYTES.max(reserved_mem / 4);
            let sized = round_up(with_margin.max(floor), RIGHTSIZE_QUANTUM_BYTES);
            if sized < reserved_mem {
                report.suggested_memory_bytes = Some(sized);
            }
        }
    }
    if avg_cpus.len() >= RIGHTSIZE_MIN_SAMPLES
        && !any_timed_out
        && reserved_cpu_milli > RIGHTSIZE_MIN_CPU_MILLI
        && (!has_caches || has_cold_cpu_sample)
    {
        let median = percentile(&mut avg_cpus, 50);
        let peak = percentile(&mut avg_cpus, 100);
        let bimodal = median > 0 && peak >= median.saturating_mul(2);
        if !bimodal {
            // Builds have bursty compile phases above run-average CPU: add 50%
            // headroom on top of the observed maximum, round to 0.5 CPU, and
            // never shrink below 1/3 of declared or 1.0 CPU. Retries always get
            // the full declared reservation.
            let with_margin = peak.saturating_add(peak.div_ceil(2));
            let floor = RIGHTSIZE_MIN_CPU_MILLI.max(reserved_cpu_milli / 3);
            let sized = round_up(with_margin.max(floor), RIGHTSIZE_QUANTUM_CPU_MILLI);
            if sized < reserved_cpu_milli {
                report.suggested_cpu_milli = Some(sized);
            }
        }
    }
    // Prefer samples matching the exact current inventory when enough exist;
    // otherwise fall back to recent clean runs on the same machine so routine
    // probe revision bumps do not wipe out speed forecasts.
    for (machine, mut all_times) in workers_all {
        let times = match workers.get_mut(&machine) {
            Some(exact) if exact.len() >= 2 => exact,
            _ => &mut all_times,
        };
        if times.len() >= 2 {
            let median = percentile(times, 50);
            let p90 = percentile(times, 90);
            report
                .service_ms
                .insert(machine, median.saturating_add((p90 - median) / 2));
        }
    }
    report
}

impl Ledger {
    /// Bound the search even for heterogeneous ad-hoc jobs. Named recipes match
    /// recent runs of the same `(project, recipe, origin)` so small input/env
    /// tweaks preserve historical speed and memory profiles; ad-hoc jobs match
    /// runs of the same commands.
    ///
    /// The scheduler asks for every queued job whenever a machine reports, so
    /// the answer is remembered until another run of the recipe ends.
    pub fn execution_profile(
        &self,
        project: &ProjectId,
        spec: &JobSpec,
        origin: Platform,
    ) -> Result<Profile> {
        let commands = spec.is_ad_hoc().then(|| ad_hoc_command_signature(spec));
        let peak = &spec.envelope.peak;
        let key = ProfileKey {
            project: project.clone(),
            recipe: spec.recipe.clone(),
            commands: commands.clone(),
            origin,
            memory_bytes: peak.memory_bytes,
            cpu_milli: peak.cpu_milli,
            timeout_secs: spec.timeout_secs,
            has_caches: !spec.caches.is_empty(),
        };
        let version = self.finished_jobs_version.load(Ordering::Acquire);
        let now = self.clock.now();
        {
            let cache = self
                .profile_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(known) = cache.get(&key)
                && known.finished_version == version
                && now.since(known.at) < REMEMBERED_FOR
            {
                return Ok(known.profile.clone());
            }
        }
        let profile = self.read_profile(project, spec, origin, commands.as_ref())?;
        let mut cache = self
            .profile_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= REMEMBERED {
            cache.retain(|_, known| now.since(known.at) < REMEMBERED_FOR);
        }
        if cache.len() < REMEMBERED {
            cache.insert(
                key,
                Remembered {
                    finished_version: version,
                    at: now,
                    profile: profile.clone(),
                },
            );
        }
        Ok(profile)
    }

    fn read_profile(
        &self,
        project: &ProjectId,
        spec: &JobSpec,
        origin: Platform,
        commands: Option<&Digest>,
    ) -> Result<Profile> {
        // `?4` asks for the specification, which only an ad-hoc job needs.
        const RECENT: &str = "WITH recent AS (
                SELECT id, generation, outcome, queued_at, spec, spec_digest, timeout_secs,
                       origin_platform, cleanup, cancel_requested, finished_seq
                FROM jobs WHERE project_id=?1 AND recipe=?2 AND phase='finished'
                ORDER BY finished_seq DESC LIMIT 128)
                SELECT a.machine_id, max(0,a.offered_at-j.queued_at),max(0,a.released_at-a.offered_at),
                       j.outcome,a.usage,coalesce(a.cache_inventory_digest=m.inventory_digest,0),
                       (j.timeout_secs>=?5) AND a.released_at>=?6,
                       CASE WHEN ?4 THEN j.spec END,
                       CASE WHEN ?4 THEN js.spec END
                FROM recent j JOIN attempts a ON a.job_id=j.id AND a.generation=j.generation
                JOIN machines m ON m.id=a.machine_id
                LEFT JOIN job_specs js ON ?4 AND js.digest=j.spec_digest
                WHERE j.origin_platform=?3 AND j.cleanup='released' AND j.cancel_requested=0
                  AND a.held=0 AND a.uncertain=0 AND a.released_at IS NOT NULL AND a.start_committed_at IS NOT NULL
                ORDER BY j.finished_seq DESC";
        self.read_single(|c| {
            let since = UnixMillis(
                c.now
                    .0
                    .saturating_sub(u64::try_from(TIMEOUT_MEMORY.as_millis()).unwrap_or(u64::MAX)),
            );
            let samples = all_rows(
                c.conn,
                RECENT,
                params![
                    project.as_str(),
                    &spec.recipe,
                    to_json(&origin)?,
                    commands.is_some(),
                    crate::db::clamp_int(spec.timeout_secs),
                    ms(since),
                ],
                |r| {
                    // Every bare command carries the same recipe name, so its
                    // steps tell it apart.
                    if let Some(commands) = commands {
                        let raw = r.get_ref(7)?.as_str().ok();
                        let blob = r.get_ref(8)?.as_blob().ok();
                        let earlier = jobs::decode_spec_blob(raw, blob)?;
                        if ad_hoc_command_signature(&earlier) != *commands {
                            return Ok(None);
                        }
                    }
                    Ok(Some(Sample {
                        worker: id(r, 0)?,
                        queue: uint(r, 1)?,
                        duration: uint(r, 2)?,
                        outcome: crate::db::from_json(&text(r, 3)?)?,
                        usage: opt_json(r, 4)?,
                        current_inventory: crate::db::flag(r, 5)?,
                        comparable_timeout: crate::db::flag(r, 6)?,
                    }))
                },
            )?;
            Ok(summarize(
                samples.into_iter().flatten().collect(),
                spec.envelope.peak.memory_bytes,
                spec.envelope.peak.cpu_milli,
                !spec.caches.is_empty(),
            ))
        })
    }

    /// Cross-origin recent utilization statistics for `(project, recipe)` (or
    /// matching ad-hoc command signature), ordered newest first. Used at job
    /// submission and planning time to warn when requested resources exceed
    /// observed usage from previous runs.
    pub fn utilization_history(
        &self,
        project: &ProjectId,
        spec: &JobSpec,
    ) -> Result<UtilizationHistory> {
        const RECENT_RECIPE: &str = "WITH recent AS (
                SELECT id, generation, outcome, finished_seq, cleanup, cancel_requested
                FROM jobs WHERE project_id=?1 AND recipe=?2 AND phase='finished'
                ORDER BY finished_seq DESC LIMIT 32)
                SELECT CASE WHEN a.started_at IS NOT NULL AND a.exited_at IS NOT NULL AND a.exited_at > a.started_at
                            THEN a.exited_at - a.started_at
                            ELSE max(0, a.released_at - a.offered_at) END,
                       j.outcome, a.usage
                FROM recent j JOIN attempts a ON a.job_id=j.id AND a.generation=j.generation
                WHERE j.cleanup='released' AND j.cancel_requested=0
                  AND a.held=0 AND a.uncertain=0 AND a.released_at IS NOT NULL AND a.start_committed_at IS NOT NULL
                ORDER BY j.finished_seq DESC";
        const RECENT_ADHOC: &str = "WITH recent AS (
                SELECT id, generation, outcome, finished_seq, spec, spec_digest, cleanup, cancel_requested
                FROM (
                    SELECT id, generation, outcome, finished_seq, spec, spec_digest, cleanup, cancel_requested
                    FROM jobs WHERE project_id=?1 AND recipe='' AND phase='finished'
                    ORDER BY finished_seq DESC LIMIT 64
                )
                UNION ALL
                SELECT id, generation, outcome, finished_seq, spec, spec_digest, cleanup, cancel_requested
                FROM (
                    SELECT id, generation, outcome, finished_seq, spec, spec_digest, cleanup, cancel_requested
                    FROM jobs WHERE project_id=?1 AND recipe='(ad-hoc)' AND phase='finished'
                    ORDER BY finished_seq DESC LIMIT 64
                )
                ORDER BY finished_seq DESC LIMIT 64)
                SELECT CASE WHEN a.started_at IS NOT NULL AND a.exited_at IS NOT NULL AND a.exited_at > a.started_at
                            THEN a.exited_at - a.started_at
                            ELSE max(0, a.released_at - a.offered_at) END,
                       j.outcome, a.usage, j.spec, js.spec
                FROM recent j JOIN attempts a ON a.job_id=j.id AND a.generation=j.generation
                LEFT JOIN job_specs js ON js.digest=j.spec_digest
                WHERE j.cleanup='released' AND j.cancel_requested=0
                  AND a.held=0 AND a.uncertain=0 AND a.released_at IS NOT NULL AND a.start_committed_at IS NOT NULL
                ORDER BY j.finished_seq DESC";

        let target_sig = spec.is_ad_hoc().then(|| ad_hoc_command_signature(spec));
        let cache_key = (
            project.clone(),
            match &target_sig {
                Some(sig) => format!("{AD_HOC_RECIPE}:{sig}"),
                None => spec.recipe.clone(),
            },
        );
        let version = self.finished_jobs_version.load(Ordering::Acquire);
        {
            let cache = self
                .util_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((ver, hist)) = cache.get(&cache_key)
                && *ver == version
            {
                return Ok(hist.clone());
            }
        }

        let history = self.read_single(|c| {
            let map_row = |r: &rusqlite::Row<'_>| -> Result<UtilizationSample> {
                Ok(UtilizationSample {
                    exec_ms: uint(r, 0)?,
                    outcome: crate::db::from_json(&text(r, 1)?)?,
                    usage: opt_json(r, 2)?,
                })
            };
            let samples = if let Some(target_sig) = &target_sig {
                let rows = all_rows(c.conn, RECENT_ADHOC, params![project.as_str()], |r| {
                    let sample = map_row(r)?;
                    let raw = r.get_ref(3)?.as_str().ok();
                    let blob = r.get_ref(4)?.as_blob().ok();
                    let row_spec = jobs::decode_spec_blob(raw, blob)?;
                    Ok((sample, row_spec))
                })?;
                rows.into_iter()
                    .filter(|(_, row_spec)| ad_hoc_command_signature(row_spec) == *target_sig)
                    .map(|(sample, _)| sample)
                    .collect()
            } else {
                all_rows(
                    c.conn,
                    RECENT_RECIPE,
                    params![project.as_str(), &spec.recipe],
                    map_row,
                )?
            };
            Ok(summarize_utilization(samples))
        })?;
        let mut cache = self
            .util_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= REMEMBERED && !cache.contains_key(&cache_key) {
            cache.clear();
        }
        cache.insert(cache_key, (version, history.clone()));
        Ok(history)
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
            comparable_timeout: true,
        }
    }

    #[test]
    fn timeouts_count_against_a_machine_until_it_completes_the_work() {
        let on = |machine: &str, outcome: Outcome| Sample {
            worker: MachineId::derive(machine.as_bytes()),
            outcome,
            ..sample(1 << 20)
        };
        let timeout = || Outcome::TimedOut { step: None };
        let failed = || Outcome::Failed {
            step: None,
            exit_code: Some(1),
        };
        let mut raised = on("raised", timeout());
        raised.comparable_timeout = false;
        // Newest first.
        let profile = summarize(
            vec![
                on("slow", timeout()),
                on("fast", Outcome::Succeeded),
                on("slow", failed()),
                on("slow", timeout()),
                on("mixed", timeout()),
                on("recovered", Outcome::Succeeded),
                on("recovered", timeout()),
                on("mixed", Outcome::Succeeded),
                on("mixed", timeout()),
                raised,
            ],
            1 << 30,
            0,
            false,
        );
        let id = |machine: &str| MachineId::derive(machine.as_bytes());
        assert_eq!(
            profile.timed_out_on,
            BTreeMap::from([(id("slow"), 2), (id("mixed"), 1)])
        );
        assert_eq!(
            profile.passed_on,
            BTreeSet::from([id("fast"), id("recovered")])
        );
        // A run that was stopped at its limit is not a service time.
        assert!(!profile.service_ms.contains_key(&id("slow")));
    }
    #[test]
    fn estimates_require_evidence_and_exhaustion_is_a_floor() {
        assert!(
            summarize(vec![sample(0)], 0, 0, false)
                .service_ms
                .is_empty()
        );
        let profile = summarize(
            (1..=8).map(|n| sample(n << 20)).collect(),
            50 << 20,
            4000,
            false,
        );
        assert_eq!(profile.service_ms.values().next(), Some(&100));
        assert!(profile.advice.iter().any(|s| s.contains("10 MiB")));
        let mut failed = sample(0);
        failed.outcome=Outcome::ResourceExhausted{detail:"the attempt hit its memory limit 1 time(s): peak 0 bytes against a limit of 16777216 bytes (1 bytes reserved)".into()};
        let profile = summarize(vec![failed], 0, 0, false);
        assert!(profile.advice.iter().any(|s| s.contains("20 MiB")));
        assert!(profile.service_ms.is_empty());
    }

    #[test]
    fn historical_memory_and_cpu_rightsizing_shrink_overreserved_clean_runs_only() {
        const GIB: u64 = 1 << 30;
        // 4 clean runs peaking at 2 GiB against a 10 GiB reservation ->
        // 2 GiB * 1.30 = 2.6 GiB -> rounded up to 2.75 GiB (< 10 GiB).
        let profile = summarize(vec![sample(2 * GIB); 4], 10 * GIB, 4000, false);
        assert_eq!(profile.suggested_memory_bytes, Some(2 * GIB + 768 * MIB));

        // 4 clean runs averaging 1.0 CPU over 30s against an 8.0 CPU reservation ->
        // max(1.0 * 1.5 = 1.5, floor 8/3 = 2.667) -> rounded up to 3.0 CPUs.
        let mut cpu_sample = sample(2 * GIB);
        cpu_sample.duration = 30_000;
        cpu_sample.usage = Some(UsageSummary {
            memory_peak_bytes: 2 * GIB,
            cpu_time_ms: 30_000,
            ..Default::default()
        });
        let cpu_profile = summarize(vec![cpu_sample.clone(); 4], 10 * GIB, 8000, false);
        assert_eq!(cpu_profile.suggested_cpu_milli, Some(3000));

        // Any timeout disables CPU right-sizing.
        let mut with_timeout = vec![cpu_sample; 5];
        let mut timed_out = sample(2 * GIB);
        timed_out.outcome = Outcome::TimedOut {
            step: Some("build".into()),
        };
        with_timeout.push(timed_out);
        assert_eq!(
            summarize(with_timeout, 10 * GIB, 8000, false).suggested_cpu_milli,
            None
        );

        // Any memory limit exhaustion disables automatic memory shrinking.
        let mut samples = vec![sample(2 * GIB); 6];
        let mut failed = sample(2 * GIB);
        failed.outcome = Outcome::ResourceExhausted {
            detail: "the attempt hit its memory limit 1 time(s): peak 0 bytes against a limit of 2147483648 bytes (2147483648 bytes reserved)".into(),
        };
        samples.push(failed);
        assert_eq!(
            summarize(samples, 10 * GIB, 4000, false).suggested_memory_bytes,
            None
        );

        // So does being stopped for using more than the reservation.
        let mut samples = vec![sample(2 * GIB); 6];
        let mut evicted = sample(2 * GIB);
        evicted.outcome = Outcome::ResourceExhausted {
            detail: "evicted for exceeding its memory reservation: used 3 bytes".into(),
        };
        samples.push(evicted);
        assert_eq!(
            summarize(samples, 10 * GIB, 4000, false).suggested_memory_bytes,
            None
        );

        // One run that used more is enough to reserve more, however it ended,
        // until as many later runs as count needed less.
        let mut hungry = sample(11 * GIB);
        hungry.outcome = Outcome::Failed {
            step: None,
            exit_code: Some(1),
        };
        let mut samples = vec![sample(2 * GIB); 4];
        samples.push(hungry);
        let grown = summarize(samples.clone(), 10 * GIB, 4000, false).suggested_memory_bytes;
        assert_eq!(grown, Some(12 * GIB + 256 * MIB));
        samples.insert(0, sample(2 * GIB));
        let shrunk = summarize(samples, 10 * GIB, 4000, false).suggested_memory_bytes;
        assert_eq!(shrunk, Some(2 * GIB + 768 * MIB));

        // Fewer than 4 samples never shrink.
        assert_eq!(
            summarize(vec![sample(2 * GIB); 3], 10 * GIB, 4000, false).suggested_memory_bytes,
            None
        );
    }

    #[test]
    fn cold_builds_and_warm_only_cached_runs_are_never_starved_by_rightsizing() {
        const GIB: u64 = 1 << 30;
        // HorseLife scenario: 25 warm runs at 1.6 GiB / 0.5 CPU after 1 cold
        // run at 23.6 GiB / 14 CPUs against 32 GiB / 16 CPUs declared. P95
        // would drop the cold peak and slash the reservation to 8 GiB / 5.5 CPU;
        // P100 + bimodal guard keep the declared envelope intact.
        let mut warm = sample(1600 * MIB);
        warm.duration = 60_000;
        warm.usage = Some(UsageSummary {
            memory_peak_bytes: 1600 * MIB,
            cpu_time_ms: 30_000,
            ..Default::default()
        });
        let mut cold = sample(23 * GIB + 614 * MIB);
        cold.duration = 60_000;
        cold.usage = Some(UsageSummary {
            memory_peak_bytes: 23 * GIB + 614 * MIB,
            cpu_time_ms: 840_000,
            ..Default::default()
        });
        let mut mixed = vec![warm.clone(); 25];
        mixed.push(cold.clone());
        let profile = summarize(mixed, 32 * GIB, 16_000, false);
        assert_eq!(profile.suggested_memory_bytes, None);
        assert_eq!(profile.suggested_cpu_milli, None);

        // Even when the cold peak alone is below declared (e.g. 8 GiB vs 32 GiB),
        // a >= 2x spread between warm median (1.6 GiB) and max (8 GiB) signals
        // bimodal cached work and suppresses automatic downward shrinking.
        let mut bimodal = vec![warm; 6];
        bimodal.push(sample(8 * GIB));
        assert_eq!(
            summarize(bimodal, 32 * GIB, 16_000, false).suggested_memory_bytes,
            None
        );

        // A recipe declaring `caches` with only warm-cache runs observed so far
        // never shrinks below declared until at least one cold run is measured.
        let mut warm_cached = sample(2 * GIB);
        warm_cached.duration = 30_000;
        warm_cached.usage = Some(UsageSummary {
            memory_peak_bytes: 2 * GIB,
            cpu_time_ms: 30_000,
            warm_caches: vec!["cargo-target".into()],
            cold_caches: Vec::new(),
            ..Default::default()
        });
        let warm_only = summarize(vec![warm_cached.clone(); 6], 16 * GIB, 8000, true);
        assert_eq!(warm_only.suggested_memory_bytes, None);
        assert_eq!(warm_only.suggested_cpu_milli, None);

        // Once a cold run is measured with a similar footprint (not bimodal),
        // safe downward right-sizing can proceed.
        let mut cold_cached = warm_cached.clone();
        if let Some(u) = cold_cached.usage.as_mut() {
            u.warm_caches.clear();
            u.cold_caches = vec!["cargo-target".into()];
            u.memory_peak_bytes = 3 * GIB;
            u.cpu_time_ms = 45_000;
        }
        let mut with_cold = vec![warm_cached; 5];
        with_cold.push(cold_cached);
        let sized = summarize(with_cold, 16 * GIB, 8000, true);
        assert_eq!(sized.suggested_memory_bytes, Some(4 * GIB));
        assert_eq!(sized.suggested_cpu_milli, Some(3000));

        // UtilizationHistory also preserves the cold peak (max, not P95) even at >= 20 samples.
        let mut hist_samples: Vec<UtilizationSample> = (0..25)
            .map(|_| UtilizationSample {
                exec_ms: 60_000,
                outcome: Outcome::Succeeded,
                usage: Some(UsageSummary {
                    memory_peak_bytes: 1600 * MIB,
                    cpu_time_ms: 30_000,
                    ..Default::default()
                }),
            })
            .collect();
        hist_samples.push(UtilizationSample {
            exec_ms: 60_000,
            outcome: Outcome::Succeeded,
            usage: Some(UsageSummary {
                memory_peak_bytes: 24 * GIB,
                cpu_time_ms: 840_000,
                ..Default::default()
            }),
        });
        let hist = summarize_utilization(hist_samples);
        assert_eq!(hist.high_memory_peak_bytes, 24 * GIB);
        assert_eq!(hist.high_avg_cpu_milli, 14_000);
    }

    #[test]
    fn utilization_history_tracks_last_median_high_and_safety_flags() {
        const GIB: u64 = 1 << 30;
        let run = |exec_ms, peak, cpu_ms| UtilizationSample {
            exec_ms,
            outcome: Outcome::Succeeded,
            usage: Some(UsageSummary {
                memory_peak_bytes: peak,
                cpu_time_ms: cpu_ms,
                ..Default::default()
            }),
        };
        // Ordered newest-first: last run used 1 GiB and 0.5 CPU over 30s.
        let history = summarize_utilization(vec![
            run(30_000, GIB, 15_000),
            run(30_000, 2 * GIB, 30_000),
            run(30_000, 3 * GIB, 45_000),
        ]);
        assert_eq!(history.completed_runs, 3);
        assert_eq!(history.memory_samples, 3);
        assert_eq!(history.last_memory_peak_bytes, Some(GIB));
        assert_eq!(history.median_memory_peak_bytes, 2 * GIB);
        assert_eq!(history.high_memory_peak_bytes, 3 * GIB);
        assert_eq!(history.cpu_samples, 3);
        assert_eq!(history.last_avg_cpu_milli, Some(500));
        assert_eq!(history.median_avg_cpu_milli, 1000);
        assert_eq!(history.high_avg_cpu_milli, 1500);
        assert!(!history.any_timed_out);
        assert_eq!(history.exhausted_memory_limit_bytes, 0);

        // Short runs (< 10s) count toward memory but not noisy CPU averages.
        let short = summarize_utilization(vec![run(4_000, GIB, 2_000)]);
        assert_eq!(short.memory_samples, 1);
        assert_eq!(short.cpu_samples, 0);
        assert_eq!(short.last_avg_cpu_milli, None);

        // Timeouts and memory exhaustions set safety guard flags.
        let guarded = summarize_utilization(vec![
            UtilizationSample {
                exec_ms: 30_000,
                outcome: Outcome::TimedOut { step: None },
                usage: None,
            },
            UtilizationSample {
                exec_ms: 30_000,
                outcome: Outcome::ResourceExhausted {
                    detail: "the attempt hit its memory limit 1 time(s): peak 0 bytes against a limit of 4294967296 bytes (4294967296 bytes reserved)".into(),
                },
                usage: None,
            },
            run(30_000, GIB, 15_000),
        ]);
        assert!(guarded.any_timed_out);
        assert_eq!(guarded.exhausted_memory_limit_bytes, 4 * GIB);
    }
}
