//! Per-machine adaptive load tracking and rolling CPU telemetry smoothing.
//!
//! The controller observes live host telemetry, heartbeat lag, stale/unreachable
//! transitions, expired offers, pressure/thermal flags and clean attempt
//! completions. When a machine shows signs of becoming unresponsive or
//! overloaded under work, its adaptive CPU scale steps down multiplicatively
//! (AIMD) so new work spills onto healthier machines instead of piling onto an
//! overloaded box. As the machine completes clean runs without further distress,
//! its scale steps back up additively so hardware is never left underutilised.
//!
//! Memory has its own scale. It drops only when the machine had to pause an
//! attempt that was within its reservation, which means that everything on the
//! machine together needed more than there was.

use bella_core::UnixMillis;
use bella_core::api::AdaptiveLoadView;
use bella_core::ids::{AttemptId, MachineId};
use bella_core::machine::{AvailabilityFlag, Telemetry};
use bella_core::protocol::AttemptReport;
use bella_ledger::AdaptiveRecord;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

/// Full capacity in basis points (100%).
pub(crate) const MAX_SCALE_BPS: u16 = 10_000;
/// Floor for unresponsive backoff (40%). Idle machines can still accept one
/// job via idle-entry so they can prove recovery.
pub(crate) const MIN_SCALE_BPS: u16 = 4_000;
/// Floor for softer pressure/thermal backoff (50%).
const MIN_PRESSURE_SCALE_BPS: u16 = 5_000;
/// Multiplicative step on unresponsiveness (`0.85`, i.e. -15%).
const UNRESPONSIVE_MULTIPLIER_BPS: u32 = 8_500;
/// Multiplicative step on memory pressure or thermal throttling (`0.95`, -5%).
const PRESSURE_MULTIPLIER_BPS: u32 = 9_500;
/// Additive increase after clean runs or quiet recovery (+5%).
const RECOVERY_STEP_BPS: u16 = 500;
/// Clean attempt completions required for one additive recovery step.
const CLEAN_RUNS_PER_STEP: u32 = 2;
/// Minimum time between unresponsive penalties for one machine, so a single
/// stall transitioning lag -> stale -> unreachable only backs off once.
const UNRESPONSIVE_COOLDOWN: Duration = Duration::from_secs(60);
/// Minimum time between pressure/thermal penalties for one machine.
const PRESSURE_COOLDOWN: Duration = Duration::from_secs(120);
/// Wait this long after the latest distress before stepping back up via clean runs.
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(2 * 60);
/// Gentle recovery step when a connected machine stays healthy and quiet.
const QUIET_RECOVERY_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Multiplicative step when the machine ran out of memory (-15%).
const EVICTION_MULTIPLIER_BPS: u32 = 8_500;
/// Floor of the memory scale (50%).
const MIN_MEMORY_SCALE_BPS: u16 = 5_000;
/// Pauses this close together belong to one incident and count once.
const EVICTION_COOLDOWN: Duration = Duration::from_secs(60);
/// A machine that ran out of memory slows everything on it down, so memory
/// comes back more slowly than CPU: not before this long after the latest one.
const MEMORY_RECOVERY_COOLDOWN: Duration = Duration::from_secs(30 * 60);
/// Rolling window of recent heartbeat CPU samples (~30-60 s at 2-5 s cadence).
const CPU_SAMPLE_WINDOW: usize = 12;

#[derive(Clone, Debug)]
struct MachineAdaptive {
    cpu_scale_bps: u16,
    clean_runs: u32,
    distress_events: u32,
    last_distress_at: Option<UnixMillis>,
    last_distress_reason: Option<String>,
    last_recovery_at: Option<UnixMillis>,
    last_heartbeat_at: Option<UnixMillis>,
    last_pressure_flags: bool,
    cpu_samples: VecDeque<u64>,
    memory_scale_bps: u16,
    evictions: u32,
    last_eviction_at: Option<UnixMillis>,
    /// When the memory scale last changed in either direction.
    memory_step_at: Option<UnixMillis>,
    memory_clean_runs: u32,
    /// Attempts that were paused at the last heartbeat.
    paused: HashSet<AttemptId>,
}

impl Default for MachineAdaptive {
    fn default() -> Self {
        Self {
            cpu_scale_bps: MAX_SCALE_BPS,
            clean_runs: 0,
            distress_events: 0,
            last_distress_at: None,
            last_distress_reason: None,
            last_recovery_at: None,
            last_heartbeat_at: None,
            last_pressure_flags: false,
            cpu_samples: VecDeque::with_capacity(CPU_SAMPLE_WINDOW),
            memory_scale_bps: MAX_SCALE_BPS,
            evictions: 0,
            last_eviction_at: None,
            memory_step_at: None,
            memory_clean_runs: 0,
            paused: HashSet::new(),
        }
    }
}

impl MachineAdaptive {
    fn to_record(&self, machine_id: &MachineId, now: UnixMillis) -> AdaptiveRecord {
        AdaptiveRecord {
            machine_id: machine_id.clone(),
            cpu_scale_bps: self.cpu_scale_bps,
            clean_runs: self.clean_runs,
            distress_events: self.distress_events,
            last_distress_at: self.last_distress_at,
            last_distress_reason: self.last_distress_reason.clone(),
            memory_scale_bps: self.memory_scale_bps,
            evictions: self.evictions,
            last_eviction_at: self.last_eviction_at,
            updated_at: now,
        }
    }

    fn raise_memory(&mut self, now: UnixMillis) {
        self.memory_scale_bps = self
            .memory_scale_bps
            .saturating_add(RECOVERY_STEP_BPS)
            .min(MAX_SCALE_BPS);
        self.memory_clean_runs = 0;
        self.memory_step_at = Some(now);
    }

    /// Whether memory last ran out long enough ago to hand some back.
    fn memory_cooled_down(&self, now: UnixMillis) -> bool {
        self.last_eviction_at
            .is_none_or(|at| now.since(at) >= MEMORY_RECOVERY_COOLDOWN)
    }

    fn avg_cpu(&self, fallback: Option<u64>) -> u64 {
        if self.cpu_samples.is_empty() {
            return fallback.unwrap_or(0);
        }
        let sum: u128 = self.cpu_samples.iter().map(|&v| u128::from(v)).sum();
        u64::try_from(sum / self.cpu_samples.len() as u128).unwrap_or(u64::MAX)
    }

    fn push_cpu(&mut self, cpu_used_milli: u64) {
        if self.cpu_samples.len() >= CPU_SAMPLE_WINDOW {
            self.cpu_samples.pop_front();
        }
        self.cpu_samples.push_back(cpu_used_milli);
    }

    fn apply_decay(
        &mut self,
        multiplier_bps: u32,
        floor_bps: u16,
        cooldown: Duration,
        reason: String,
        now: UnixMillis,
    ) -> bool {
        if self
            .last_distress_at
            .is_some_and(|at| now.since(at) < cooldown)
        {
            return false;
        }
        let scaled = u16::try_from(
            (u32::from(self.cpu_scale_bps) * multiplier_bps) / u32::from(MAX_SCALE_BPS),
        )
        .unwrap_or(floor_bps);
        // Always step down by at least 100 bps when above floor so integer
        // rounding never stalls backoff.
        let next = if self.cpu_scale_bps > floor_bps {
            scaled
                .min(self.cpu_scale_bps.saturating_sub(100))
                .max(floor_bps)
        } else {
            self.cpu_scale_bps
        };
        self.cpu_scale_bps = next;
        self.clean_runs = 0;
        self.distress_events = self.distress_events.saturating_add(1);
        self.last_distress_at = Some(now);
        self.last_distress_reason = Some(reason);
        self.last_recovery_at = Some(now);
        true
    }
}

/// Controller-side tracker for rolling CPU usage and learned per-machine load caps.
#[derive(Debug, Default)]
pub(crate) struct AdaptiveTracker {
    machines: HashMap<MachineId, MachineAdaptive>,
}

impl AdaptiveTracker {
    /// Hydrate persisted adaptive load records from the ledger on startup.
    pub(crate) fn hydrate(&mut self, records: Vec<AdaptiveRecord>) {
        for rec in records {
            let entry = self.machines.entry(rec.machine_id).or_default();
            entry.cpu_scale_bps = rec.cpu_scale_bps.clamp(MIN_SCALE_BPS, MAX_SCALE_BPS);
            entry.clean_runs = rec.clean_runs;
            entry.distress_events = rec.distress_events;
            entry.last_distress_at = rec.last_distress_at;
            entry.last_distress_reason = rec.last_distress_reason;
            entry.last_recovery_at = Some(rec.updated_at);
            entry.memory_scale_bps = rec
                .memory_scale_bps
                .clamp(MIN_MEMORY_SCALE_BPS, MAX_SCALE_BPS);
            entry.evictions = rec.evictions;
            entry.last_eviction_at = rec.last_eviction_at;
            entry.memory_step_at = Some(rec.updated_at);
        }
    }

    /// Clear per-connection heartbeat timing when a worker reconnects so a
    /// clean reconnect gap is not misread as heartbeat lag.
    pub(crate) fn reset_connection(&mut self, machine: &MachineId) {
        if let Some(entry) = self.machines.get_mut(machine) {
            entry.last_heartbeat_at = None;
            entry.last_pressure_flags = false;
        }
    }

    /// Observe one worker heartbeat. Updates rolling CPU average, detects
    /// heartbeat lag or new pressure/thermal distress under load, and performs
    /// slow quiet recovery when healthy. Returns a record to persist only when
    /// durable adaptive state changed.
    pub(crate) fn observe_heartbeat(
        &mut self,
        machine: &MachineId,
        telemetry: &Telemetry,
        flags: &[AvailabilityFlag],
        has_active_attempts: bool,
        stale_after: Duration,
        now: UnixMillis,
    ) -> Option<AdaptiveRecord> {
        let entry = self.machines.entry(machine.clone()).or_default();
        entry.push_cpu(telemetry.cpu_used_milli);

        let mut changed = false;

        // Early-warning lag detection: a heartbeat delayed past half the stale
        // window while running builds means the host is struggling to respond.
        let lag_threshold = (stale_after / 2).max(Duration::from_secs(6));
        if has_active_attempts && let Some(prev) = entry.last_heartbeat_at {
            let gap = now.since(prev);
            if gap >= lag_threshold {
                changed |= entry.apply_decay(
                    UNRESPONSIVE_MULTIPLIER_BPS,
                    MIN_SCALE_BPS,
                    UNRESPONSIVE_COOLDOWN,
                    format!(
                        "heartbeat lagged {:.1}s while running work",
                        gap.as_secs_f64()
                    ),
                    now,
                );
            }
        }
        entry.last_heartbeat_at = Some(now);

        let has_pressure = flags.iter().any(|f| {
            matches!(
                f,
                AvailabilityFlag::PressureLimited | AvailabilityFlag::Overheated
            )
        });
        if has_active_attempts && has_pressure && !entry.last_pressure_flags {
            let reason = if flags.contains(&AvailabilityFlag::Overheated) {
                "thermal throttling while running work"
            } else {
                "memory pressure while running work"
            };
            changed |= entry.apply_decay(
                PRESSURE_MULTIPLIER_BPS,
                MIN_PRESSURE_SCALE_BPS,
                PRESSURE_COOLDOWN,
                reason.to_string(),
                now,
            );
        }
        entry.last_pressure_flags = has_pressure;

        // Quiet recovery: if a scaled-down machine stays connected and calm for
        // an extended window with no distress, gently probe capacity back up.
        if !changed && !has_pressure && entry.cpu_scale_bps < MAX_SCALE_BPS {
            let anchor = entry
                .last_recovery_at
                .or(entry.last_distress_at)
                .unwrap_or(now);
            if now.since(anchor) >= QUIET_RECOVERY_INTERVAL {
                entry.cpu_scale_bps = entry
                    .cpu_scale_bps
                    .saturating_add(RECOVERY_STEP_BPS)
                    .min(MAX_SCALE_BPS);
                entry.last_recovery_at = Some(now);
                changed = true;
            }
        }
        if !has_pressure
            && entry.memory_scale_bps < MAX_SCALE_BPS
            && entry.memory_cooled_down(now)
            && entry
                .memory_step_at
                .is_none_or(|at| now.since(at) >= MEMORY_RECOVERY_COOLDOWN)
        {
            entry.raise_memory(now);
            changed = true;
        }

        changed.then(|| entry.to_record(machine, now))
    }

    /// Record an explicit unresponsiveness event (worker went stale/unreachable
    /// while holding attempts, or an offer expired unanswered).
    pub(crate) fn record_unresponsive(
        &mut self,
        machine: &MachineId,
        reason: impl Into<String>,
        now: UnixMillis,
    ) -> Option<AdaptiveRecord> {
        let entry = self.machines.entry(machine.clone()).or_default();
        let changed = entry.apply_decay(
            UNRESPONSIVE_MULTIPLIER_BPS,
            MIN_SCALE_BPS,
            UNRESPONSIVE_COOLDOWN,
            reason.into(),
            now,
        );
        changed.then(|| entry.to_record(machine, now))
    }

    /// Notice attempts that `machine` paused since its last heartbeat. One
    /// that keeps within its reservation is paused only because everything
    /// on the machine together needs more memory than there is.
    pub(crate) fn observe_pauses(
        &mut self,
        machine: &MachineId,
        flags: &[AvailabilityFlag],
        attempts: &[AttemptReport],
        now: UnixMillis,
    ) -> Option<AdaptiveRecord> {
        let entry = self.machines.entry(machine.clone()).or_default();
        let mut paused = HashSet::new();
        let mut crowded = false;
        for report in attempts {
            let Some(usage) = report.usage.as_ref().filter(|usage| usage.paused) else {
                continue;
            };
            let id = report.attempt.attempt_id.clone();
            crowded |= !entry.paused.contains(&id)
                && usage.memory_current_bytes <= report.reserved.memory_bytes;
            paused.insert(id);
        }
        entry.paused = paused;
        // Without that flag it was the disk that ran short.
        (crowded && flags.contains(&AvailabilityFlag::PressureLimited))
            .then(|| self.record_shortage(machine, now))
    }

    /// Record that `machine` ran out of memory although everything on it kept
    /// to its reservation, and let less be reserved there side by side.
    pub(crate) fn record_shortage(
        &mut self,
        machine: &MachineId,
        now: UnixMillis,
    ) -> AdaptiveRecord {
        let entry = self.machines.entry(machine.clone()).or_default();
        let same_incident = entry
            .last_eviction_at
            .is_some_and(|at| now.since(at) < EVICTION_COOLDOWN);
        entry.evictions = entry.evictions.saturating_add(1);
        entry.last_eviction_at = Some(now);
        entry.memory_clean_runs = 0;
        if !same_incident {
            let scaled = u32::from(entry.memory_scale_bps) * EVICTION_MULTIPLIER_BPS
                / u32::from(MAX_SCALE_BPS);
            entry.memory_scale_bps = u16::try_from(scaled)
                .unwrap_or(MAX_SCALE_BPS)
                .max(MIN_MEMORY_SCALE_BPS);
            entry.memory_step_at = Some(now);
        }
        entry.to_record(machine, now)
    }

    /// Record a clean attempt release on `machine`. After `CLEAN_RUNS_PER_STEP`
    /// clean runs beyond the post-distress cooldown, step capacity back up.
    pub(crate) fn record_clean_run(
        &mut self,
        machine: &MachineId,
        now: UnixMillis,
    ) -> Option<AdaptiveRecord> {
        let entry = self.machines.get_mut(machine)?;
        let mut memory_changed = false;
        if entry.memory_scale_bps < MAX_SCALE_BPS {
            entry.memory_clean_runs = entry.memory_clean_runs.saturating_add(1);
            if entry.memory_clean_runs >= CLEAN_RUNS_PER_STEP && entry.memory_cooled_down(now) {
                entry.raise_memory(now);
                memory_changed = true;
            }
        }
        if entry.cpu_scale_bps >= MAX_SCALE_BPS {
            return memory_changed.then(|| entry.to_record(machine, now));
        }
        entry.clean_runs = entry.clean_runs.saturating_add(1);
        let cooled_down = entry
            .last_distress_at
            .is_none_or(|at| now.since(at) >= RECOVERY_COOLDOWN);
        if entry.clean_runs >= CLEAN_RUNS_PER_STEP && cooled_down {
            entry.cpu_scale_bps = entry
                .cpu_scale_bps
                .saturating_add(RECOVERY_STEP_BPS)
                .min(MAX_SCALE_BPS);
            entry.clean_runs = 0;
            entry.last_recovery_at = Some(now);
        }
        Some(entry.to_record(machine, now))
    }

    /// Smoothed rolling average live CPU usage in milli-CPUs.
    pub(crate) fn live_cpu_used_milli(&self, machine: &MachineId, fallback: Option<u64>) -> u64 {
        self.machines
            .get(machine)
            .map_or_else(|| fallback.unwrap_or(0), |entry| entry.avg_cpu(fallback))
    }

    /// Learned adaptive CPU scale in basis points (`4000..=10000`).
    pub(crate) fn cpu_scale_bps(&self, machine: &MachineId) -> u16 {
        self.machines
            .get(machine)
            .map_or(MAX_SCALE_BPS, |entry| entry.cpu_scale_bps)
    }

    /// Learned share of memory that attempts may reserve side by side
    /// (`5000..=10000`).
    pub(crate) fn memory_scale_bps(&self, machine: &MachineId) -> u16 {
        self.machines
            .get(machine)
            .map_or(MAX_SCALE_BPS, |entry| entry.memory_scale_bps)
    }

    /// Structured API view for `MachineView::adaptive`.
    pub(crate) fn view(
        &self,
        machine: &MachineId,
        logical_cpus: u32,
        fallback_cpu: Option<u64>,
    ) -> AdaptiveLoadView {
        let avg_cpu_used_milli = self.live_cpu_used_milli(machine, fallback_cpu);
        let total_milli = u64::from(logical_cpus.max(1)) * 1000;
        let avg_cpu_percent = u8::try_from(
            ((u128::from(avg_cpu_used_milli) * 100) / u128::from(total_milli)).min(100),
        )
        .unwrap_or(100);
        match self.machines.get(machine) {
            Some(entry) => AdaptiveLoadView {
                cpu_scale_bps: entry.cpu_scale_bps,
                avg_cpu_used_milli,
                avg_cpu_percent,
                clean_runs: entry.clean_runs,
                distress_events: entry.distress_events,
                last_distress_at: entry.last_distress_at,
                last_distress_reason: entry.last_distress_reason.clone(),
                memory_scale_bps: entry.memory_scale_bps,
                evictions: entry.evictions,
            },
            None => AdaptiveLoadView {
                cpu_scale_bps: MAX_SCALE_BPS,
                avg_cpu_used_milli,
                avg_cpu_percent,
                clean_runs: 0,
                distress_events: 0,
                last_distress_at: None,
                last_distress_reason: None,
                memory_scale_bps: MAX_SCALE_BPS,
                evictions: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::machine::{MeasurementQuality, PowerState, PressureLevel, ThermalState};

    fn telemetry(cpu_used_milli: u64, at: UnixMillis) -> Telemetry {
        Telemetry {
            sampled_at: at,
            cpu_used_milli,
            cpu_managed_milli: cpu_used_milli,
            memory_total_bytes: 32 << 30,
            memory_available_bytes: 16 << 30,
            memory_managed_bytes: 0,
            swap_used_bytes: 0,
            memory_pressure: PressureLevel::Normal,
            disk_total_bytes: 500 << 30,
            disk_free_bytes: 200 << 30,
            power: PowerState::default(),
            thermal: ThermalState::Nominal,
            quality: MeasurementQuality::Good,
        }
    }

    #[test]
    fn only_a_new_pause_within_the_reservation_lowers_the_memory_cap() {
        use bella_core::protocol::{AttemptRef, LocalAttemptState, UsageSummary};
        use bella_core::resources::ResourceVector;
        let mut tracker = AdaptiveTracker::default();
        let id = MachineId::derive(b"box");
        let report = |seed: &[u8], used: u64, paused: bool| AttemptReport {
            attempt: AttemptRef {
                attempt_id: AttemptId::derive(seed),
                generation: 1,
            },
            job_id: bella_core::JobId::derive(seed),
            state: LocalAttemptState::Running,
            last_event_seq: 1,
            reserved: ResourceVector::new(1000, 4 << 30, 0),
            usage: Some(UsageSummary {
                memory_current_bytes: used << 30,
                paused,
                ..UsageSummary::default()
            }),
            usage_sampled_at: None,
        };
        let short = [AvailabilityFlag::PressureLimited];
        let mut beat = |flags: &[AvailabilityFlag], reports: &[AttemptReport], at: u64| {
            tracker
                .observe_pauses(&id, flags, reports, UnixMillis(at * 1000))
                .map(|record| (record.memory_scale_bps, record.evictions))
        };
        assert_eq!(beat(&short, &[report(b"a", 3, false)], 0), None);
        // One that uses more than it reserved says nothing about the others.
        assert_eq!(beat(&short, &[report(b"a", 5, true)], 1), None);
        // Paused for lack of disk.
        assert_eq!(beat(&[], &[report(b"b", 3, true)], 2), None);
        assert_eq!(beat(&short, &[], 3), None);
        let paused = [report(b"c", 3, true)];
        assert_eq!(beat(&short, &paused, 4), Some((8500, 1)));
        // It is still the same pause at the next heartbeat.
        assert_eq!(beat(&short, &paused, 6), None);
        assert_eq!(beat(&short, &[], 300), None);
        assert_eq!(beat(&short, &paused, 302), Some((7225, 2)));
    }

    #[test]
    fn shortages_lower_the_memory_cap_and_it_recovers_slowly() {
        let mut tracker = AdaptiveTracker::default();
        let id = MachineId::derive(b"box");
        let t0 = UnixMillis(1_000_000);
        let secs = |s: u64| t0.plus(Duration::from_secs(s));
        let minutes = |m: u64| secs(m * 60);

        assert_eq!(tracker.record_shortage(&id, t0).memory_scale_bps, 8500);
        // A second one in the same incident counts but does not cut again.
        let same = tracker.record_shortage(&id, secs(3));
        assert_eq!((same.memory_scale_bps, same.evictions), (8500, 2));
        let next = tracker.record_shortage(&id, minutes(5));
        assert_eq!((next.memory_scale_bps, next.evictions), (7225, 3));
        assert_eq!(tracker.cpu_scale_bps(&id), MAX_SCALE_BPS);

        // Clean runs soon after it do not hand memory back.
        for m in 6..12 {
            assert!(tracker.record_clean_run(&id, minutes(m)).is_none());
        }
        let raised = tracker
            .record_clean_run(&id, minutes(36))
            .expect("the cooldown is over");
        assert_eq!(raised.memory_scale_bps, 7725);

        // An idle machine recovers too, one step per quiet half hour.
        let stale = Duration::from_secs(15);
        let mut beat = |m: u64| {
            tracker.observe_heartbeat(
                &id,
                &telemetry(1000, minutes(m)),
                &[],
                false,
                stale,
                minutes(m),
            )
        };
        assert!(beat(40).is_none());
        assert_eq!(beat(66).map(|r| r.memory_scale_bps), Some(8225));

        // The floor holds however often it happens.
        for n in 0..10 {
            tracker.record_shortage(&id, minutes(100 + n * 2));
        }
        assert_eq!(tracker.memory_scale_bps(&id), MIN_MEMORY_SCALE_BPS);
    }

    #[test]
    fn rolling_cpu_average_smooths_samples() {
        let mut tracker = AdaptiveTracker::default();
        let id = MachineId::derive(b"box");
        let stale = Duration::from_secs(15);
        for (i, cpu) in [4000u64, 8000, 12000, 16000].into_iter().enumerate() {
            let at = UnixMillis(100_000 + i as u64 * 2_000);
            tracker.observe_heartbeat(&id, &telemetry(cpu, at), &[], true, stale, at);
        }
        assert_eq!(tracker.live_cpu_used_milli(&id, None), 10_000);
    }

    #[test]
    fn unresponsive_backoff_deduplicates_within_cooldown_and_recovers_after_clean_runs() {
        let mut tracker = AdaptiveTracker::default();
        let id = MachineId::derive(b"maxis");
        let t0 = UnixMillis(1_000_000);

        // First unresponsive event drops 100% -> 85%.
        let rec = tracker
            .record_unresponsive(&id, "went stale while running work", t0)
            .expect("first distress persists");
        assert_eq!(rec.cpu_scale_bps, 8500);
        assert_eq!(rec.distress_events, 1);

        // Another event 20s later (within 60s cooldown) is deduplicated.
        assert!(
            tracker
                .record_unresponsive(&id, "became unreachable", t0.plus(Duration::from_secs(20)))
                .is_none()
        );
        assert_eq!(tracker.cpu_scale_bps(&id), 8500);

        // A second distinct incident 90s later drops 85% -> 72.25%.
        let rec2 = tracker
            .record_unresponsive(&id, "offer expired", t0.plus(Duration::from_secs(90)))
            .expect("second incident persists");
        assert_eq!(rec2.cpu_scale_bps, 7225);
        assert_eq!(rec2.distress_events, 2);

        // Clean runs inside the 2-minute cooldown accumulate but do not raise scale yet.
        let t_early = t0.plus(Duration::from_secs(120));
        tracker.record_clean_run(&id, t_early);
        tracker.record_clean_run(&id, t_early.plus(Duration::from_secs(5)));
        assert_eq!(tracker.cpu_scale_bps(&id), 7225);

        // Once past the 2-minute post-distress cooldown, the next clean run steps up by +5%.
        let t_cool = t0.plus(Duration::from_secs(90 + 125));
        let recovered = tracker
            .record_clean_run(&id, t_cool)
            .expect("recovery persists");
        assert_eq!(recovered.cpu_scale_bps, 7725);
        assert_eq!(recovered.clean_runs, 0);
    }

    #[test]
    fn heartbeat_lag_and_pressure_trigger_adaptive_backoff() {
        let mut tracker = AdaptiveTracker::default();
        let id = MachineId::derive(b"minis");
        let stale = Duration::from_secs(15);
        let t0 = UnixMillis(1_000_000);

        // Normal heartbeat.
        assert!(
            tracker
                .observe_heartbeat(&id, &telemetry(12_000, t0), &[], true, stale, t0)
                .is_none()
        );
        // Delayed heartbeat (10s >= 7.5s) while running work triggers -15%.
        let t1 = t0.plus(Duration::from_secs(10));
        let lag = tracker
            .observe_heartbeat(&id, &telemetry(15_000, t1), &[], true, stale, t1)
            .expect("lag triggers backoff");
        assert_eq!(lag.cpu_scale_bps, 8500);

        // Normal heartbeat keeps connection fresh past the 120s pressure cooldown,
        // then a fresh pressure flag 2s later trims another -5% (8500 -> 8075).
        let t_mid = t1.plus(Duration::from_secs(128));
        tracker.observe_heartbeat(&id, &telemetry(14_000, t_mid), &[], false, stale, t_mid);
        let t2 = t_mid.plus(Duration::from_secs(2));
        let pres = tracker
            .observe_heartbeat(
                &id,
                &telemetry(14_000, t2),
                &[AvailabilityFlag::PressureLimited],
                true,
                stale,
                t2,
            )
            .expect("pressure triggers gentle backoff");
        assert_eq!(pres.cpu_scale_bps, 8075);
    }
}
