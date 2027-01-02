//! Can this machine take this job, and if not, exactly why.
//!
//! Checks come in two groups. *Standing* blockers depend only on the job,
//! the machine's description and its flags; they cannot change while one
//! schedule is computed. *Load* blockers depend on what is reserved, which
//! changes as offers are planned.
//!
//! A blocker is `permanent` when waiting cannot remove it: the wrong
//! platform, a missing toolchain, a policy that excludes the job, a request
//! larger than the machine can ever grant. Permanent blockers are reported
//! in preference to temporary ones on the same machine, so "no machine can
//! ever run this" is never hidden behind "that machine is offline".

use crate::model::{FleetState, MachineState, ProjectState, QueuedJob};
use crate::share::Totals;
use crate::units;
use bella_core::job::{MachineBlocker, QueueReasonCode as Code};
use bella_core::machine::AvailabilityFlag as Flag;
use bella_core::platform::{
    Capability, CapabilityMismatch, CapabilityRequirement, CapabilityState, IsolationLevel, Os,
    PlacementChoice, PlatformSelector, closest_name,
};
use bella_core::resources::ResourceVector;
use bella_core::{MachineId, ProjectId};
use std::collections::{BTreeSet, HashMap, HashSet};

/// The total a machine can hold right now: the static ceiling, narrowed by
/// the worker's current protection budget. With a budget this is exactly
/// `ceiling.min(budget)`.
///
/// CPU, memory and disk take the smaller value. So does every token the
/// ceiling declares, and a token the budget does not name counts as zero.
/// That is safe to rely on because of what a worker reports: its budget is
/// `bella_protect::Budget::ceiling`, which always names every token the
/// worker's policy declares, at the declared count. A budget that is silent
/// about a token therefore comes from a worker whose policy does not
/// declare it yet (the controller's policy revision is newer), and that
/// worker refuses any request for the token. Offering it would only earn a
/// rejection, so none is granted until the worker reports the token.
///
/// Tokens the ceiling does not declare are never granted, whatever the
/// budget says. Without a budget the ceiling stands as it is; such a
/// machine gets no offers for another reason.
pub fn effective_capacity(
    ceiling: &ResourceVector,
    budget: Option<&ResourceVector>,
) -> ResourceVector {
    match budget {
        Some(budget) => ceiling.min(budget),
        None => ceiling.clone(),
    }
}

/// Effective capacity available to Builderella jobs after withholding active
/// external reservations.
///
/// External CPU and memory reservations reduce the static ceiling *before*
/// intersecting with the worker's live protection budget so that actual CPU or
/// memory already consumed by the external workload is never double-counted
/// while idle reserved capacity is still withheld. Explicit external scratch
/// disk reservations also subtract from the worker's reported disk budget when
/// the static disk ceiling is unbounded (`u64::MAX`).
pub fn effective_capacity_with_external(
    ceiling: &ResourceVector,
    budget: Option<&ResourceVector>,
    external: &ResourceVector,
) -> ResourceVector {
    if external.is_zero() {
        return effective_capacity(ceiling, budget);
    }
    let capped_ceiling = ResourceVector {
        cpu_milli: ceiling.cpu_milli.saturating_sub(external.cpu_milli),
        memory_bytes: ceiling.memory_bytes.saturating_sub(external.memory_bytes),
        disk_bytes: ceiling.disk_bytes.saturating_sub(external.disk_bytes),
        tokens: ceiling.tokens.clone(),
    };
    let mut cap = effective_capacity(&capped_ceiling, budget);
    if external.disk_bytes > 0 && ceiling.disk_bytes == u64::MAX {
        cap.disk_bytes = cap.disk_bytes.saturating_sub(external.disk_bytes);
    }
    cap
}

/// Normalize an adaptive CPU scale into `1000..=10_000` basis points.
/// `0` or values `>= 10_000` mean 100% (no reduction).
pub(crate) fn normalized_scale_bps(scale_bps: u16) -> u16 {
    if scale_bps == 0 || scale_bps >= 10_000 {
        10_000
    } else {
        scale_bps.max(1000)
    }
}

/// Scale a CPU capacity in milli-CPUs by `scale_bps` (in basis points),
/// never dropping below 1 CPU (or `cpu_milli` itself when smaller).
pub(crate) fn scaled_cpu_milli(cpu_milli: u64, scale_bps: u16) -> u64 {
    let scale = normalized_scale_bps(scale_bps);
    if scale >= 10_000 || cpu_milli == 0 {
        return cpu_milli;
    }
    let scaled =
        u64::try_from(u128::from(cpu_milli) * u128::from(scale) / 10_000).unwrap_or(cpu_milli);
    scaled.max(cpu_milli.min(1000))
}

/// Scale a memory capacity by a learned cap in basis points.
fn scaled_memory(bytes: u64, scale_bps: u16) -> u64 {
    u64::try_from(u128::from(bytes) * u128::from(normalized_scale_bps(scale_bps)) / 10_000)
        .unwrap_or(bytes)
}

/// Repeated timeouts in a row after which a job waits for another machine.
const TIMEOUTS_TO_AVOID: u32 = 2;

/// Total host CPU capacity in milli-CPUs from `logical_cpus`, falling back to
/// `managed_ceiling.cpu_milli`.
pub(crate) fn total_cpu_milli(machine: &MachineState) -> u64 {
    if machine.logical_cpus > 0 {
        u64::from(machine.logical_cpus) * 1000
    } else {
        machine.managed_ceiling.cpu_milli
    }
}

/// What a machine holds while a schedule is being computed.
#[derive(Clone, Debug)]
pub(crate) struct MachineLoad {
    pub physical: Option<PhysicalLoad>,
    pub capacity: ResourceVector,
    /// Capped static memory ceiling available for one single job when
    /// `held_attempts == 0` and the worker advertised `allow_idle_entry`.
    pub idle_entry_memory_ceiling: Option<u64>,
    pub reserved: ResourceVector,
    pub held_attempts: u32,
    pub live_cpu_used_milli: u64,
    pub total_cpu_milli: u64,
    pub adaptive_cpu_scale_bps: u16,
    pub adaptive_memory_scale_bps: u16,
    /// Precomputed headroom before subtracting a candidate job's peak.
    pub free_cpu: u64,
    pub free_mem: u64,
    pub free_disk: u64,
    /// Precomputed utilization ratio in basis points (`0..=20_000`).
    pub current_load_bps: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct PhysicalLoad {
    pub capacity: ResourceVector,
    pub reserved: ResourceVector,
    pub staying: ResourceVector,
    pub attempts: u32,
    pub limit: Option<u32>,
    pub live_cpu_used_milli: u64,
    pub total_cpu_milli: u64,
    pub adaptive_cpu_scale_bps: u16,
    pub adaptive_memory_scale_bps: u16,
    /// True when this machine is a cross-OS VM guest (e.g. WSL2 Linux on a
    /// Windows host) whose memory/disk are isolated inside its own VM budget.
    pub cross_os_guest: bool,
    /// Combined memory reserved across the physical host and all its guests.
    pub all_memory_reserved: u64,
    /// Combined `staying` memory across the physical host and all its guests.
    pub all_memory_staying: u64,
    /// Static physical host memory ceiling (hardware minus host foreground and external reserve).
    pub host_memory_ceiling: u64,
    /// True when the physical host advertised single-job idle-entry memory admission.
    pub host_allow_idle_entry: bool,
    /// External reservations held on the physical host.
    pub external_reserved: ResourceVector,
}

impl MachineState {
    pub(crate) fn host(&self) -> &MachineId {
        self.policy.physical_host.as_ref().unwrap_or(&self.id)
    }
}

#[inline]
fn ratio_bps(used: u64, cap: u64) -> u64 {
    if cap == 0 || used == 0 {
        0
    } else {
        u64::try_from((u128::from(used) * 10_000) / u128::from(cap))
            .unwrap_or(u64::MAX)
            .min(20_000)
    }
}

/// Zero-allocation check matching `reserved.sum_fits_within_shared(peak, capacity, include_mem_disk)`
/// with an explicit memory ceiling (used to permit single-job idle-entry on the fast path).
#[inline]
fn sum_fits_with_memory_ceiling(
    reserved: &ResourceVector,
    peak: &ResourceVector,
    capacity: &ResourceVector,
    memory_ceiling: u64,
    include_mem_disk: bool,
) -> bool {
    let add_mem = if include_mem_disk {
        peak.memory_bytes
    } else {
        0
    };
    let add_disk = if include_mem_disk { peak.disk_bytes } else { 0 };
    if reserved.cpu_milli.saturating_add(peak.cpu_milli) > capacity.cpu_milli
        || reserved.memory_bytes.saturating_add(add_mem) > memory_ceiling
        || reserved.disk_bytes.saturating_add(add_disk) > capacity.disk_bytes
    {
        return false;
    }
    if reserved.tokens.is_empty() && peak.tokens.is_empty() {
        return true;
    }
    for (name, &a) in &reserved.tokens {
        let total = if peak.tokens.is_empty() {
            a
        } else {
            a.saturating_add(peak.token(name))
        };
        if total > capacity.token(name) {
            return false;
        }
    }
    if !peak.tokens.is_empty() {
        for (name, &b) in &peak.tokens {
            if !reserved.tokens.contains_key(name) && b > capacity.token(name) {
                return false;
            }
        }
    }
    true
}

impl MachineLoad {
    pub(crate) fn of(machine: &MachineState) -> Self {
        let capacity = if machine.external_exclusive {
            ResourceVector::ZERO
        } else {
            effective_capacity_with_external(
                &machine.managed_ceiling,
                machine.effective_budget.as_ref(),
                &machine.external_reserved,
            )
        };
        let idle_entry_memory_ceiling = if !machine.external_exclusive && machine.allow_idle_entry {
            Some(
                machine
                    .managed_ceiling
                    .memory_bytes
                    .saturating_sub(machine.external_reserved.memory_bytes),
            )
        } else {
            None
        };
        let mut load = Self {
            physical: None,
            capacity,
            idle_entry_memory_ceiling,
            reserved: machine.reserved.clone(),
            held_attempts: machine.held_attempts,
            live_cpu_used_milli: machine.live_cpu_used_milli,
            total_cpu_milli: total_cpu_milli(machine),
            adaptive_cpu_scale_bps: normalized_scale_bps(machine.adaptive_cpu_scale_bps),
            adaptive_memory_scale_bps: normalized_scale_bps(machine.adaptive_memory_scale_bps),
            free_cpu: 0,
            free_mem: 0,
            free_disk: 0,
            current_load_bps: 0,
        };
        load.recompute_metrics();
        load
    }

    pub(crate) fn recompute_metrics(&mut self) {
        let mut free_cpu = self
            .capacity
            .cpu_milli
            .saturating_sub(self.reserved.cpu_milli);
        let mut free_mem = self
            .capacity
            .memory_bytes
            .saturating_sub(self.reserved.memory_bytes);
        let mut free_disk = self
            .capacity
            .disk_bytes
            .saturating_sub(self.reserved.disk_bytes);

        let own_cpu_cap = scaled_cpu_milli(self.capacity.cpu_milli, self.adaptive_cpu_scale_bps);
        let own_total_cpu = scaled_cpu_milli(self.total_cpu_milli, self.adaptive_cpu_scale_bps);
        let mut current_load_bps = ratio_bps(self.reserved.cpu_milli, own_cpu_cap)
            .max(ratio_bps(self.live_cpu_used_milli, own_total_cpu))
            .max(ratio_bps(
                self.reserved.memory_bytes,
                self.capacity.memory_bytes,
            ));

        if let Some(p) = &self.physical {
            free_cpu = free_cpu.min(p.capacity.cpu_milli.saturating_sub(p.reserved.cpu_milli));
            if !p.cross_os_guest {
                free_mem = free_mem.min(
                    p.capacity
                        .memory_bytes
                        .saturating_sub(p.reserved.memory_bytes),
                );
                free_disk =
                    free_disk.min(p.capacity.disk_bytes.saturating_sub(p.reserved.disk_bytes));
            }
            free_mem = free_mem.min(p.host_memory_ceiling.saturating_sub(p.all_memory_reserved));

            let p_cap = scaled_cpu_milli(p.capacity.cpu_milli, p.adaptive_cpu_scale_bps);
            let p_total = scaled_cpu_milli(p.total_cpu_milli, p.adaptive_cpu_scale_bps);
            current_load_bps = current_load_bps
                .max(ratio_bps(p.reserved.cpu_milli, p_cap))
                .max(ratio_bps(p.live_cpu_used_milli, p_total))
                .max(ratio_bps(p.all_memory_reserved, p.host_memory_ceiling));
            if !p.cross_os_guest {
                current_load_bps = current_load_bps
                    .max(ratio_bps(p.reserved.memory_bytes, p.capacity.memory_bytes));
            }
        }

        self.free_cpu = free_cpu;
        self.free_mem = free_mem;
        self.free_disk = free_disk;
        self.current_load_bps = current_load_bps;
    }

    /// The learned memory cap that keeps `want` more bytes from being
    /// reserved here: the cap in percent, in bytes, and what is reserved
    /// against it. A machine with nothing running takes one job whatever
    /// the cap, so that it can show it has recovered.
    fn learned_memory_block(&self, want: u64) -> Option<(u16, u64, u64)> {
        if want == 0 {
            return None;
        }
        let over = |scale: u16, capacity: u64, reserved: u64| {
            let cap = scaled_memory(capacity, scale);
            (reserved.saturating_add(want) > cap).then_some((scale / 100, cap, reserved))
        };
        if let Some(p) = &self.physical
            && p.attempts > 0
            && p.adaptive_memory_scale_bps < 10_000
        {
            let scale = p.adaptive_memory_scale_bps;
            let shared = over(scale, p.host_memory_ceiling, p.all_memory_reserved);
            let live = if p.cross_os_guest {
                None
            } else {
                over(scale, p.capacity.memory_bytes, p.reserved.memory_bytes)
            };
            if let Some(found) = shared.or(live) {
                return Some(found);
            }
        }
        if self.held_attempts > 0 && self.adaptive_memory_scale_bps < 10_000 {
            return over(
                self.adaptive_memory_scale_bps,
                self.capacity.memory_bytes,
                self.reserved.memory_bytes,
            );
        }
        None
    }
}

/// How a `Machine` placement relates to one machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PinMatch {
    Yes,
    No,
    /// The name matches, but this many machines answer to it.
    Shared(usize),
}

/// Inline single-capability bucket avoiding heap `Vec` for the common 1-per-name case.
pub(crate) enum CapBucket<'a> {
    One(&'a Capability),
    Many(Vec<&'a Capability>),
}

impl<'a> CapBucket<'a> {
    #[inline]
    fn push(&mut self, cap: &'a Capability) {
        match self {
            CapBucket::One(first) => {
                let first = *first;
                *self = CapBucket::Many(vec![first, cap]);
            }
            CapBucket::Many(vec) => vec.push(cap),
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[&'a Capability] {
        match self {
            CapBucket::One(cap) => std::slice::from_ref(cap),
            CapBucket::Many(vec) => vec.as_slice(),
        }
    }
}

/// Precomputed per-machine lookup tables built once per scheduling pass.
pub(crate) struct MachineIndex<'a> {
    pub label: String,
    pub caps_by_name: HashMap<&'a str, CapBucket<'a>>,
    pub builds_disabled: bool,
    pub dep_warning_eligible: bool,
    /// Machine-global temporary blocker that applies regardless of which job
    /// is evaluated (everything between capability checks and `!admitting`).
    pub global_temp: Option<(Code, String)>,
    /// Index of `machine.policy.physical_host` in `Fleet::machines`, if present.
    pub parent_idx: Option<usize>,
    /// Indices of all machines sharing `machine.host()`, empty when standalone.
    pub host_group: Vec<usize>,
}

/// Pre-evaluated capability mismatch on one machine.
struct CachedCap {
    permanent: bool,
    message: String,
    /// Extended message for `dependency_warnings` when different from `message`.
    dep_message: Option<String>,
}

/// The state, indexed: machines in id order, projects by id.
pub(crate) struct Fleet<'a> {
    pub state: &'a FleetState,
    pub machines: Vec<&'a MachineState>,
    pub machine_idx: Vec<MachineIndex<'a>>,
    pub projects: HashMap<&'a ProjectId, &'a ProjectState>,
    pub totals: Totals,
    name_counts: HashMap<&'a str, usize>,
    /// Every capability name any machine reports, in any state.
    pub capability_names: HashSet<&'a str>,
    /// Pre-evaluated capability requirements across all `machines` for every
    /// distinct requirement appearing in `state.queue`.
    cap_cache: HashMap<&'a CapabilityRequirement, Vec<Option<CachedCap>>>,
    /// Whether any machine restricts `policy.allowed_projects`.
    pub any_project_restriction: bool,
}

/// The name shown for a machine in explanations.
pub(crate) fn label(machine: &MachineState) -> String {
    if machine.name.is_empty() {
        machine.id.to_string()
    } else {
        machine.name.clone()
    }
}

fn blocker_labeled(
    machine_label: &str,
    code: Code,
    permanent: bool,
    message: impl Into<String>,
) -> MachineBlocker {
    MachineBlocker {
        machine: machine_label.to_string(),
        code,
        message: message.into(),
        permanent,
    }
}

fn blocker(
    machine: &MachineState,
    code: Code,
    permanent: bool,
    message: impl Into<String>,
) -> MachineBlocker {
    MachineBlocker {
        machine: label(machine),
        code,
        message: message.into(),
        permanent,
    }
}

fn describe(machine: &MachineState) -> String {
    if machine.os_version.is_empty() {
        machine.platform.to_string()
    } else {
        format!("{} {}", machine.platform, machine.os_version)
    }
}

fn selectors(list: &[PlatformSelector]) -> String {
    list.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether a capability that is present but unusable may become usable by
/// waiting. A missing or unauthorised one never does.
fn mismatch_is_permanent(mismatch: &CapabilityMismatch) -> bool {
    !matches!(
        mismatch,
        CapabilityMismatch::NotUsable {
            state: CapabilityState::Occupied
                | CapabilityState::Unhealthy
                | CapabilityState::Unverified,
            ..
        }
    )
}

/// What a capability mismatch means. A name no machine in the fleet reports
/// at all is not "not installed": the requirement names a capability the
/// workers never probe for, often a typo or another tool's name for it.
fn mismatch_message(
    known: &HashSet<&str>,
    requirement: &CapabilityRequirement,
    mismatch: &CapabilityMismatch,
) -> String {
    if matches!(mismatch, CapabilityMismatch::Missing { .. })
        && !known.contains(requirement.name.as_str())
    {
        return unknown_capability(known, &requirement.name);
    }
    mismatch.to_string()
}

/// The explanation for a required capability name that no machine reports.
pub(crate) fn unknown_capability(known: &HashSet<&str>, name: &str) -> String {
    let mut message = format!("no machine in this fleet reports a capability named `{name}`");
    let ordered: BTreeSet<&str> = known.iter().copied().collect();
    if let Some(close) = closest_name(name, ordered.iter().copied()) {
        message.push_str(&format!("; did you mean `{close}`?"));
    }
    message
}

fn evaluate_cap_cached(
    known: &HashSet<&str>,
    requirement: &CapabilityRequirement,
    mi_idx: &MachineIndex<'_>,
) -> Option<CachedCap> {
    let cands = mi_idx
        .caps_by_name
        .get(requirement.name.as_str())
        .map(CapBucket::as_slice)
        .unwrap_or(&[]);
    let Err(mismatch) = requirement.check_candidates(cands) else {
        return None;
    };
    let permanent = mismatch_is_permanent(&mismatch);
    let message = mismatch_message(known, requirement, &mismatch);
    let mut dep_message: Option<String> = None;
    if requirement.name == "playwright-chromium"
        && matches!(&mismatch, CapabilityMismatch::NotUsable { .. })
    {
        for &cap in cands {
            if requirement.version.as_ref().is_none_or(|v| {
                bella_core::version::satisfies(cap.version.as_deref().unwrap_or(""), v)
            }) && let Some(lib) = cap.attributes.get("missing_library")
            {
                let buf = dep_message.get_or_insert_with(|| message.clone());
                buf.push_str(&format!(
                    "; revision {} needs {}",
                    cap.version.as_deref().unwrap_or("unknown"),
                    lib
                ));
            }
        }
    }
    Some(CachedCap {
        permanent,
        message,
        dep_message,
    })
}

fn compute_global_temp(machine: &MachineState, stale_telemetry_ms: u64) -> Option<(Code, String)> {
    let has = |flag: Flag| machine.flags.contains(&flag);

    if !machine.connected {
        return Some((
            Code::MachineUnreachable,
            "not connected to the controller".to_string(),
        ));
    }
    if has(Flag::Unreachable) {
        return Some((
            Code::MachineUnreachable,
            "out of contact for too long to be offered work".to_string(),
        ));
    }
    if has(Flag::Sleeping) {
        return Some((Code::MachineUnreachable, "asleep".to_string()));
    }

    match machine.telemetry_age_ms {
        None => {
            return Some((
                Code::StaleTelemetry,
                "has not reported telemetry yet".to_string(),
            ));
        }
        Some(age) if age > stale_telemetry_ms => {
            return Some((
                Code::StaleTelemetry,
                format!(
                    "its last telemetry is {} old; offers need it newer than {}",
                    units::duration_ms(age),
                    units::duration_ms(stale_telemetry_ms)
                ),
            ));
        }
        Some(_) => {}
    }
    if has(Flag::Stale) {
        return Some((
            Code::StaleTelemetry,
            "its heartbeat is overdue, so its telemetry cannot be trusted".to_string(),
        ));
    }
    if machine.effective_budget.is_none() {
        return Some((
            Code::StaleTelemetry,
            "has not reported a protection budget yet".to_string(),
        ));
    }

    if !machine.reconciled {
        return Some((
            Code::CleanupPending,
            "its previous attempts are still being reconciled".to_string(),
        ));
    }
    if machine.external_exclusive {
        let detail = match &machine.external_reservation_summary {
            Some(summary) if !summary.is_empty() => {
                format!("reserved exclusively for external work ({summary})")
            }
            _ => "reserved exclusively for external work".to_string(),
        };
        return Some((Code::ExternalReservation, detail));
    }
    if has(Flag::Upgrading) {
        return Some((
            Code::MachineUpgrading,
            "its worker is being upgraded and accepts no new work".to_string(),
        ));
    }
    if has(Flag::UserPaused) {
        return Some((Code::MachinePaused, "paused by its owner".to_string()));
    }
    if has(Flag::Draining) {
        return Some((
            Code::MachineDraining,
            "draining: it finishes running work and accepts none".to_string(),
        ));
    }
    if has(Flag::OnBattery) {
        return Some((Code::OnBattery, "running on battery".to_string()));
    }
    if has(Flag::Overheated) {
        return Some((
            Code::Overheated,
            "overheated: thermal protection is holding back managed work".to_string(),
        ));
    }
    if has(Flag::PressureLimited) {
        return Some((Code::MemoryPressure, "under memory pressure".to_string()));
    }
    if has(Flag::DiskLow) {
        return Some((
            Code::DiskLow,
            "its work volume is below the free-space floor".to_string(),
        ));
    }
    None
}

impl<'a> Fleet<'a> {
    pub(crate) fn new(state: &'a FleetState) -> Self {
        Self::build(state, true)
    }

    /// Build a fleet index without eagerly pre-evaluating `state.queue`'s
    /// capability requirements (for single-job `evaluate`/`dependency_warnings`).
    pub(crate) fn new_single(state: &'a FleetState) -> Self {
        Self::build(state, false)
    }

    fn build(state: &'a FleetState, cache_queue_caps: bool) -> Self {
        let mut machines: Vec<&MachineState> = state.machines.iter().collect();
        machines.sort_by(|a, b| a.id.cmp(&b.id));
        machines.dedup_by(|later, earlier| later.id == earlier.id);

        let mut id_to_idx: HashMap<&'a MachineId, usize> = HashMap::with_capacity(machines.len());
        let mut any_guest = false;
        for (mi, &machine) in machines.iter().enumerate() {
            id_to_idx.insert(&machine.id, mi);
            if machine.policy.physical_host.is_some() {
                any_guest = true;
            }
        }

        let mut shared_groups: HashMap<&'a MachineId, Vec<usize>> = HashMap::new();
        if any_guest {
            let mut has_guest_for_host: HashSet<&'a MachineId> = HashSet::new();
            for &m in &machines {
                if let Some(parent) = &m.policy.physical_host {
                    has_guest_for_host.insert(parent);
                }
            }
            for (mi, &m) in machines.iter().enumerate() {
                let host = m.host();
                if has_guest_for_host.contains(host) {
                    shared_groups.entry(host).or_default().push(mi);
                }
            }
        }

        let mut name_counts: HashMap<&str, usize> = HashMap::with_capacity(machines.len());
        let mut machine_idx = Vec::with_capacity(machines.len());
        let mut capability_names: HashSet<&'a str> = HashSet::with_capacity(32);
        let stale_ms = state.config.stale_telemetry_ms;

        for &machine in &machines {
            *name_counts.entry(machine.name.as_str()).or_insert(0) += 1;

            let mut caps_by_name: HashMap<&'a str, CapBucket<'a>> =
                HashMap::with_capacity(machine.capabilities.len());
            for cap in &machine.capabilities {
                capability_names.insert(cap.name.as_str());
                match caps_by_name.entry(cap.name.as_str()) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(CapBucket::One(cap));
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        slot.get_mut().push(cap);
                    }
                }
            }

            let builds_disabled =
                !machine.policy.accept_builds || machine.flags.contains(&Flag::BuildsDisabled);
            let dep_warning_eligible = machine.connected
                && machine.reconciled
                && !machine
                    .flags
                    .iter()
                    .any(|f| matches!(f, Flag::Unreachable | Flag::Stale | Flag::Sleeping))
                && machine.telemetry_age_ms.is_some_and(|age| age <= stale_ms);
            let global_temp = compute_global_temp(machine, stale_ms);
            let parent_idx = machine
                .policy
                .physical_host
                .as_ref()
                .and_then(|parent| id_to_idx.get(parent).copied());
            let host_group = if any_guest {
                shared_groups
                    .get(machine.host())
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            machine_idx.push(MachineIndex {
                label: label(machine),
                caps_by_name,
                builds_disabled,
                dep_warning_eligible,
                global_temp,
                parent_idx,
                host_group,
            });
        }

        let mut projects = HashMap::with_capacity(state.projects.len());
        for project in &state.projects {
            projects.entry(&project.id).or_insert(project);
        }

        let totals = Totals::of(&machines);
        let any_project_restriction = machines.iter().any(|m| m.policy.allowed_projects.is_some());

        let mut cap_cache: HashMap<&'a CapabilityRequirement, Vec<Option<CachedCap>>> =
            HashMap::new();
        if cache_queue_caps {
            for job in &state.queue {
                for req in &job.spec.compatibility.requires {
                    cap_cache.entry(req).or_insert_with(|| {
                        machine_idx
                            .iter()
                            .map(|mi_idx| evaluate_cap_cached(&capability_names, req, mi_idx))
                            .collect()
                    });
                }
            }
        }

        Self {
            state,
            machines,
            machine_idx,
            projects,
            totals,
            name_counts,
            capability_names,
            cap_cache,
            any_project_restriction,
        }
    }

    /// Whether a `Machine` placement naming `wanted` means `machine`: its
    /// id, or its name. A name matches exactly when some machine has it
    /// exactly, and otherwise ignoring ASCII case, so `Maxis` finds `maxis`.
    /// A name more than one machine answers to matches none of them.
    pub(crate) fn pin_match(&self, machine: &MachineState, wanted: &str) -> PinMatch {
        if machine.id.as_str() == wanted {
            return PinMatch::Yes;
        }
        let exact = self.name_counts.get(wanted).copied().unwrap_or(0);
        let sharing = if exact > 0 {
            if machine.name != wanted {
                return PinMatch::No;
            }
            exact
        } else if machine.name.eq_ignore_ascii_case(wanted) {
            self.machines
                .iter()
                .filter(|other| other.name.eq_ignore_ascii_case(wanted))
                .count()
        } else {
            return PinMatch::No;
        };
        if sharing > 1 {
            PinMatch::Shared(sharing)
        } else {
            PinMatch::Yes
        }
    }

    pub(crate) fn load_mi(&self, mi: usize) -> MachineLoad {
        let machine = self.machines[mi];
        let mut load = MachineLoad::of(machine);
        let group_members = &self.machine_idx[mi].host_group;
        if group_members.is_empty() {
            return load;
        }
        let host_idx = match self.machine_idx[mi].parent_idx {
            Some(p) => p,
            None if machine.policy.physical_host.is_some() => return load,
            None => mi,
        };
        let host = self.machines[host_idx];
        let host_os = host.platform.os;
        let machine_os = machine.platform.os;
        let cross_os_guest = machine.policy.physical_host.is_some() && machine_os != host_os;
        let host_eff = if host.external_exclusive {
            ResourceVector::ZERO
        } else {
            effective_capacity_with_external(
                &host.managed_ceiling,
                host.effective_budget.as_ref(),
                &host.external_reserved,
            )
        };
        let capacity = if cross_os_guest {
            ResourceVector {
                cpu_milli: host_eff.cpu_milli,
                memory_bytes: u64::MAX,
                disk_bytes: u64::MAX,
                tokens: host_eff.tokens,
            }
        } else {
            host_eff
        };
        let mut group = PhysicalLoad {
            capacity,
            reserved: ResourceVector::ZERO,
            staying: ResourceVector::ZERO,
            attempts: 0,
            limit: host.policy.max_concurrent_attempts,
            live_cpu_used_milli: host.live_cpu_used_milli,
            total_cpu_milli: total_cpu_milli(host),
            adaptive_cpu_scale_bps: normalized_scale_bps(host.adaptive_cpu_scale_bps),
            adaptive_memory_scale_bps: normalized_scale_bps(host.adaptive_memory_scale_bps),
            cross_os_guest,
            all_memory_reserved: 0,
            all_memory_staying: 0,
            host_memory_ceiling: host
                .managed_ceiling
                .memory_bytes
                .saturating_sub(host.external_reserved.memory_bytes),
            host_allow_idle_entry: !host.external_exclusive && host.allow_idle_entry,
            external_reserved: host.external_reserved.clone(),
        };
        let mut guest_live_cpu = 0u64;
        for &member_idx in group_members {
            let member = self.machines[member_idx];
            if member.policy.physical_host.is_some() {
                guest_live_cpu = guest_live_cpu.saturating_add(member.live_cpu_used_milli);
            }
            group.reserved.cpu_milli = group
                .reserved
                .cpu_milli
                .saturating_add(member.reserved.cpu_milli);
            group.staying.cpu_milli = group
                .staying
                .cpu_milli
                .saturating_add(member.staying.cpu_milli);
            for (name, count) in &member.reserved.tokens {
                if let Some(slot) = group.reserved.tokens.get_mut(name) {
                    *slot += *count;
                } else {
                    group.reserved.tokens.insert(name.clone(), *count);
                }
            }
            for (name, count) in &member.staying.tokens {
                if let Some(slot) = group.staying.tokens.get_mut(name) {
                    *slot += *count;
                } else {
                    group.staying.tokens.insert(name.clone(), *count);
                }
            }
            if !cross_os_guest && member.platform.os == machine_os {
                group.reserved.memory_bytes = group
                    .reserved
                    .memory_bytes
                    .saturating_add(member.reserved.memory_bytes);
                group.reserved.disk_bytes = group
                    .reserved
                    .disk_bytes
                    .saturating_add(member.reserved.disk_bytes);
                group.staying.memory_bytes = group
                    .staying
                    .memory_bytes
                    .saturating_add(member.staying.memory_bytes);
                group.staying.disk_bytes = group
                    .staying
                    .disk_bytes
                    .saturating_add(member.staying.disk_bytes);
            }
            group.all_memory_reserved = group
                .all_memory_reserved
                .saturating_add(member.reserved.memory_bytes);
            group.all_memory_staying = group
                .all_memory_staying
                .saturating_add(member.staying.memory_bytes);
            group.attempts = group.attempts.saturating_add(member.held_attempts);
        }
        group.live_cpu_used_milli = group.live_cpu_used_milli.max(guest_live_cpu);
        load.physical = Some(group);
        load.recompute_metrics();
        load
    }

    fn host_blocks_guest(&self, host: &MachineState, machine: &MachineState) -> bool {
        let cross_os_guest = machine.platform.os != host.platform.os;
        let host_pressure_only = cross_os_guest
            && !host.admitting
            && host.flags.contains(&Flag::PressureLimited)
            && !host
                .flags
                .iter()
                .any(|f| !matches!(f, Flag::Quarantined | Flag::PressureLimited));
        let host_has_blocking_flag = host.flags.iter().any(|f| {
            if cross_os_guest {
                !matches!(f, Flag::Quarantined | Flag::PressureLimited)
            } else {
                *f != Flag::Quarantined
            }
        });
        !host.connected
            || (!host.admitting && !host_pressure_only)
            || !host.reconciled
            || host.external_exclusive
            || host.effective_budget.is_none()
            || host
                .telemetry_age_ms
                .is_none_or(|age| age > self.state.config.stale_telemetry_ms)
            || host_has_blocking_flag
    }

    fn physical_host_permanently_blocked(&self, job: &QueuedJob, mi: usize) -> bool {
        if self.machines[mi].policy.physical_host.is_none() {
            return false;
        }
        let Some(host_idx) = self.machine_idx[mi].parent_idx else {
            return false;
        };
        let host = self.machines[host_idx];
        !host.policy.accept_builds
            || host
                .policy
                .allowed_projects
                .as_ref()
                .is_some_and(|p| !p.contains(&job.project))
            || !job.spec.envelope.peak.fits_within(&host.managed_ceiling)
    }

    fn physical_host_blocked(&self, job: &QueuedJob, mi: usize) -> bool {
        let machine = self.machines[mi];
        if machine.policy.physical_host.is_none() {
            return false;
        }
        let Some(host_idx) = self.machine_idx[mi].parent_idx else {
            return true;
        };
        let host = self.machines[host_idx];
        if !host.policy.accept_builds
            || host
                .policy
                .allowed_projects
                .as_ref()
                .is_some_and(|p| !p.contains(&job.project))
            || !job.spec.envelope.peak.fits_within(&host.managed_ceiling)
        {
            return true;
        }
        self.host_blocks_guest(host, machine)
    }

    /// Zero-allocation check: whether `host_blocker` would return `Some`.
    pub(crate) fn is_host_blocked(&self, job: &QueuedJob, mi: usize) -> bool {
        let machine = self.machines[mi];
        let idx = &self.machine_idx[mi];
        let spec = &*job.spec;
        let compat = &spec.compatibility;

        if compat.build_hosts.is_empty() {
            match &spec.placement {
                PlacementChoice::Require { .. } | PlacementChoice::Machine { .. } => {}
                PlacementChoice::Prefer { platform } => {
                    if !platform.matches(machine.platform, &machine.os_version)
                        && machine.platform != job.origin_platform
                    {
                        return true;
                    }
                }
                PlacementChoice::Any | PlacementChoice::Pool { .. } => {
                    if machine.platform != job.origin_platform {
                        return true;
                    }
                }
            }
        } else if !compat
            .build_hosts
            .iter()
            .any(|sel| sel.matches(machine.platform, &machine.os_version))
        {
            return true;
        }

        if let Some(runtime) = &compat.test_runtime
            && !runtime.matches(machine.platform, &machine.os_version)
        {
            return true;
        }

        match &spec.placement {
            PlacementChoice::Any | PlacementChoice::Prefer { .. } => {}
            PlacementChoice::Require { platform } => {
                if !platform.matches(machine.platform, &machine.os_version) {
                    return true;
                }
            }
            PlacementChoice::Machine { machine: wanted } => {
                if self.pin_match(machine, wanted) != PinMatch::Yes {
                    return true;
                }
            }
            PlacementChoice::Pool { pool } => {
                if !machine.policy.in_pool(pool) {
                    return true;
                }
            }
        }

        if machine.platform.os == Os::Windows && job.snapshot_windows_incompatible.is_some() {
            return true;
        }
        if job.snapshot_case_sensitive_only && !machine.case_sensitive_fs {
            return true;
        }
        if job.snapshot_has_symlinks && !machine.supports_symlinks {
            return true;
        }
        if compat.isolation > IsolationLevel::Native {
            return true;
        }
        if idx.builds_disabled {
            return true;
        }
        let Some(project) = self.projects.get(&job.project) else {
            return true;
        };
        if let Some(allowed) = &machine.policy.allowed_projects
            && !allowed.contains(&job.project)
        {
            return true;
        }
        if !machine.policy.accepts_workload(spec) {
            return true;
        }
        // Whether a machine is on the LAN is known only from its live
        // connection; a disconnected one is held back as unreachable instead.
        if machine.connected
            && !machine.on_lan
            && (spec.source_lan_only || project.policy.source_lan_only)
        {
            return true;
        }
        if !spec.envelope.peak.fits_within(&machine.managed_ceiling) {
            return true;
        }
        false
    }

    /// Zero-allocation check: whether `machine` has any permanent blocker for `job`.
    pub(crate) fn is_permanently_blocked(&self, job: &QueuedJob, mi: usize) -> bool {
        if self.is_host_blocked(job, mi) || self.physical_host_permanently_blocked(job, mi) {
            return true;
        }
        for requirement in &job.spec.compatibility.requires {
            if let Some(cached) = self.cap_cache.get(requirement) {
                if cached[mi].as_ref().is_some_and(|c| c.permanent) {
                    return true;
                }
            } else {
                let cands = self.machine_idx[mi]
                    .caps_by_name
                    .get(requirement.name.as_str())
                    .map(CapBucket::as_slice)
                    .unwrap_or(&[]);
                if requirement.evaluate_candidates(cands) == Some(true) {
                    return true;
                }
            }
        }
        false
    }

    /// Zero-allocation shape-level standing eligibility check: whether machine
    /// `mi` passes all standing checks that depend only on `(shape, machine)`
    /// (independent of current reservations, per-job rejections, or timeout history).
    pub(crate) fn can_accept_standing_shape(&self, job: &QueuedJob, mi: usize) -> bool {
        let idx = &self.machine_idx[mi];
        let machine = self.machines[mi];
        if idx.global_temp.is_some() || !machine.admitting {
            return false;
        }
        if self.is_host_blocked(job, mi) || self.physical_host_blocked(job, mi) {
            return false;
        }
        for requirement in &job.spec.compatibility.requires {
            if let Some(cached) = self.cap_cache.get(requirement) {
                if cached[mi].is_some() {
                    return false;
                }
            } else {
                let cands = idx
                    .caps_by_name
                    .get(requirement.name.as_str())
                    .map(CapBucket::as_slice)
                    .unwrap_or(&[]);
                if !cands.iter().any(|c| requirement.matches_one(c)) {
                    return false;
                }
            }
        }
        true
    }

    /// Fast, zero-allocation dynamic + per-job admission check, assuming
    /// [`can_accept_standing_shape`](Self::can_accept_standing_shape) is already `true`.
    pub(crate) fn can_accept_now_dynamic(
        &self,
        job: &QueuedJob,
        mi: usize,
        load: &MachineLoad,
    ) -> bool {
        let machine = self.machines[mi];
        if let Some(max) = machine.policy.max_concurrent_attempts
            && load.held_attempts >= max
        {
            return false;
        }
        let peak = &job.spec.envelope.peak;
        if let Some(p) = &load.physical {
            if p.limit.is_some_and(|limit| p.attempts >= limit) {
                return false;
            }
            let p_mem_cap = if p.attempts == 0 && !p.cross_os_guest && p.host_allow_idle_entry {
                p.capacity.memory_bytes.max(p.host_memory_ceiling)
            } else {
                p.capacity.memory_bytes
            };
            if !sum_fits_with_memory_ceiling(
                &p.reserved,
                peak,
                &p.capacity,
                p_mem_cap,
                !p.cross_os_guest,
            ) {
                return false;
            }
            if p.all_memory_reserved.saturating_add(peak.memory_bytes) > p.host_memory_ceiling {
                return false;
            }
            if p.attempts > 0 && p.adaptive_cpu_scale_bps < 10_000 {
                let cap = scaled_cpu_milli(p.capacity.cpu_milli, p.adaptive_cpu_scale_bps);
                if p.reserved.cpu_milli.saturating_add(peak.cpu_milli) > cap {
                    return false;
                }
            }
        }
        let mem_cap = if load.held_attempts == 0
            && let Some(idle_mem) = load.idle_entry_memory_ceiling
        {
            load.capacity.memory_bytes.max(idle_mem)
        } else {
            load.capacity.memory_bytes
        };
        if !sum_fits_with_memory_ceiling(&load.reserved, peak, &load.capacity, mem_cap, true) {
            return false;
        }
        if load.held_attempts > 0 && load.adaptive_cpu_scale_bps < 10_000 {
            let cap = scaled_cpu_milli(load.capacity.cpu_milli, load.adaptive_cpu_scale_bps);
            if load.reserved.cpu_milli.saturating_add(peak.cpu_milli) > cap {
                return false;
            }
        }
        if load.learned_memory_block(peak.memory_bytes).is_some() {
            return false;
        }
        if !job.history.timed_out_on.is_empty() && self.avoided_after_timeouts(job, mi).is_some() {
            return false;
        }
        if !job.recently_rejected_by.is_empty() {
            let now = self.state.now;
            if job
                .recently_rejected_by
                .iter()
                .any(|(id, until, _)| *id == machine.id && *until > now)
            {
                return false;
            }
        }
        true
    }

    /// Zero-allocation check: whether `standing_blocker_mi` would return `Some`.
    pub(crate) fn has_standing_blocker_mi(&self, job: &QueuedJob, mi: usize) -> bool {
        if !self.can_accept_standing_shape(job, mi) {
            return true;
        }
        if !job.recently_rejected_by.is_empty() {
            let now = self.state.now;
            let machine = self.machines[mi];
            if job
                .recently_rejected_by
                .iter()
                .any(|(id, until, _)| *id == machine.id && *until > now)
            {
                return true;
            }
        }
        !job.history.timed_out_on.is_empty() && self.avoided_after_timeouts(job, mi).is_some()
    }

    /// Per-job standing blockers only (`recently_rejected_by` and `avoided_after_timeouts`),
    /// assuming shape-level standing blockers are absent.
    pub(crate) fn job_only_standing_blocker(
        &self,
        job: &QueuedJob,
        mi: usize,
    ) -> Option<MachineBlocker> {
        let machine = self.machines[mi];
        let idx = &self.machine_idx[mi];
        if !job.recently_rejected_by.is_empty() {
            let now = self.state.now;
            let avoid = job
                .recently_rejected_by
                .iter()
                .filter(|(id, until, _)| *id == machine.id && *until > now)
                .max_by_key(|(_, until, _)| *until);
            if let Some((_, until, setback)) = avoid {
                return Some(blocker_labeled(
                    &idx.label,
                    Code::OfferRejected,
                    false,
                    format!(
                        "{}; it is offered here again in {}",
                        setback.describe(),
                        units::duration_ms(until.0.saturating_sub(now.0))
                    ),
                ));
            }
        }
        if !job.history.timed_out_on.is_empty()
            && let Some(timeouts) = self.avoided_after_timeouts(job, mi)
        {
            return Some(blocker_labeled(
                &idx.label,
                Code::WaitingForCapacity,
                false,
                format!(
                    "the last {timeouts} runs of this work here hit the time limit; waiting for \
                     a machine that has completed it"
                ),
            ));
        }
        None
    }

    /// Shape-level standing blocker (everything before per-job rejections/timeouts).
    pub(crate) fn shape_standing_blocker_mi(
        &self,
        job: &QueuedJob,
        mi: usize,
        initial_load: Option<&MachineLoad>,
    ) -> Option<MachineBlocker> {
        let machine = self.machines[mi];
        let idx = &self.machine_idx[mi];
        if let Some(found) = self.host_blocker(job, mi) {
            return Some(found);
        }
        let mut physical_temp_blocker: Option<MachineBlocker> = None;
        if machine.policy.physical_host.is_some() {
            let Some(host_idx) = idx.parent_idx else {
                physical_temp_blocker = Some(blocker_labeled(
                    &idx.label,
                    Code::MachineUnreachable,
                    false,
                    "physical host is unavailable",
                ));
                return self.shape_standing_blocker_after_host(
                    job,
                    mi,
                    initial_load,
                    physical_temp_blocker,
                );
            };
            let host = self.machines[host_idx];
            if !host.policy.accept_builds
                || host
                    .policy
                    .allowed_projects
                    .as_ref()
                    .is_some_and(|p| !p.contains(&job.project))
            {
                return Some(blocker_labeled(
                    &idx.label,
                    Code::ProjectNotAllowed,
                    true,
                    "physical host policy excludes this job",
                ));
            }
            if !job.spec.envelope.peak.fits_within(&host.managed_ceiling) {
                return Some(blocker_labeled(
                    &idx.label,
                    Code::MachineTooSmall,
                    true,
                    "request exceeds the physical host ceiling",
                ));
            }
            if host.external_exclusive {
                let mut msg = format!(
                    "physical host {} is reserved exclusively for external work",
                    self.machine_idx[host_idx].label
                );
                if let Some(summary) = &host.external_reservation_summary
                    && !summary.is_empty()
                {
                    msg.push_str(&format!(" ({summary})"));
                }
                physical_temp_blocker = Some(blocker_labeled(
                    &idx.label,
                    Code::ExternalReservation,
                    false,
                    msg,
                ));
            } else if self.host_blocks_guest(host, machine) {
                physical_temp_blocker = Some(blocker_labeled(
                    &idx.label,
                    Code::ForegroundProtection,
                    false,
                    format!(
                        "physical host {} has no fresh, admitting budget",
                        self.machine_idx[host_idx].label
                    ),
                ));
            }
        }
        self.shape_standing_blocker_after_host(job, mi, initial_load, physical_temp_blocker)
    }

    fn shape_standing_blocker_after_host(
        &self,
        job: &QueuedJob,
        mi: usize,
        initial_load: Option<&MachineLoad>,
        physical_temp_blocker: Option<MachineBlocker>,
    ) -> Option<MachineBlocker> {
        let machine = self.machines[mi];
        let idx = &self.machine_idx[mi];

        let mut first_temp_msg: Option<std::borrow::Cow<'_, str>> = None;
        for requirement in &job.spec.compatibility.requires {
            if let Some(cached) = self.cap_cache.get(requirement) {
                if let Some(c) = &cached[mi] {
                    if c.permanent {
                        return Some(blocker_labeled(
                            &idx.label,
                            Code::MissingCapability,
                            true,
                            c.message.clone(),
                        ));
                    }
                    if first_temp_msg.is_none() {
                        first_temp_msg = Some(std::borrow::Cow::Borrowed(c.message.as_str()));
                    }
                }
            } else {
                let cands = idx
                    .caps_by_name
                    .get(requirement.name.as_str())
                    .map(CapBucket::as_slice)
                    .unwrap_or(&[]);
                if let Err(mismatch) = requirement.check_candidates(cands) {
                    if mismatch_is_permanent(&mismatch) {
                        return Some(blocker_labeled(
                            &idx.label,
                            Code::MissingCapability,
                            true,
                            mismatch_message(&self.capability_names, requirement, &mismatch),
                        ));
                    }
                    if first_temp_msg.is_none() {
                        first_temp_msg = Some(std::borrow::Cow::Owned(mismatch.to_string()));
                    }
                }
            }
        }

        if let Some(blocker) = physical_temp_blocker {
            return Some(blocker);
        }

        if let Some(msg) = first_temp_msg {
            return Some(blocker_labeled(
                &idx.label,
                Code::MissingCapability,
                false,
                msg.into_owned(),
            ));
        }

        if let Some((code, msg)) = &idx.global_temp {
            return Some(blocker_labeled(&idx.label, *code, false, msg.clone()));
        }

        if !machine.admitting {
            let owned_load;
            let load_ref = match initial_load {
                Some(l) => l,
                None => {
                    owned_load = MachineLoad::of(machine);
                    &owned_load
                }
            };
            if let Some(load) = load_blocker_labeled(job, machine, &idx.label, load_ref) {
                return Some(load);
            }
            return Some(blocker_labeled(
                &idx.label,
                Code::ForegroundProtection,
                false,
                "its worker is holding back new work to protect what the machine itself is running",
            ));
        }

        None
    }

    /// How many times in a row this work ran out of time on machine `mi`,
    /// when the job should wait for a machine that has completed it. Such a
    /// machine must be able to take the job once it has room, the wait is
    /// bounded, and a job pinned to one machine never waits for another.
    fn avoided_after_timeouts(&self, job: &QueuedJob, mi: usize) -> Option<u32> {
        let timeouts = *job.history.timed_out_on.get(&self.machines[mi].id)?;
        let waited = self.state.now.0.saturating_sub(job.queued_at.0);
        if timeouts < TIMEOUTS_TO_AVOID
            || waited >= self.state.config.timeout_avoid_ms
            || matches!(job.spec.placement, PlacementChoice::Machine { .. })
        {
            return None;
        }
        self.machines
            .iter()
            .enumerate()
            .any(|(other, machine)| {
                other != mi
                    && job.history.passed_on.contains(&machine.id)
                    && self.machine_idx[other].global_temp.is_none()
                    && !self.is_permanently_blocked(job, other)
            })
            .then_some(timeouts)
    }

    /// The first reason `machine` cannot take `job` that does not depend on
    /// what is currently reserved. A permanent reason wins over a temporary
    /// one. Checks `requires` in a single pass.
    pub(crate) fn standing_blocker_mi(
        &self,
        job: &QueuedJob,
        mi: usize,
        initial_load: Option<&MachineLoad>,
    ) -> Option<MachineBlocker> {
        self.shape_standing_blocker_mi(job, mi, initial_load)
            .or_else(|| self.job_only_standing_blocker(job, mi))
    }

    fn host_blocker(&self, job: &QueuedJob, mi: usize) -> Option<MachineBlocker> {
        let machine = self.machines[mi];
        let idx = &self.machine_idx[mi];
        let spec = &*job.spec;
        let compat = &spec.compatibility;
        let wrong_platform =
            |message: String| blocker_labeled(&idx.label, Code::WrongPlatform, true, message);
        let placement =
            |message: String| blocker_labeled(&idx.label, Code::PlacementConstraint, true, message);

        if compat.build_hosts.is_empty() {
            match &spec.placement {
                PlacementChoice::Require { .. } | PlacementChoice::Machine { .. } => {}
                PlacementChoice::Prefer { platform } => {
                    if !platform.matches(machine.platform, &machine.os_version)
                        && machine.platform != job.origin_platform
                    {
                        return Some(wrong_platform(format!(
                            "the submission prefers {platform} (or the submitting platform {}); \
                             this machine is {}",
                            job.origin_platform,
                            describe(machine)
                        )));
                    }
                }
                PlacementChoice::Any | PlacementChoice::Pool { .. } => {
                    if machine.platform != job.origin_platform {
                        return Some(wrong_platform(format!(
                            "the recipe declares no build hosts, so the job is pinned to the \
                             platform that submitted it ({}); this machine is {}",
                            job.origin_platform,
                            describe(machine)
                        )));
                    }
                }
            }
        } else if !compat
            .build_hosts
            .iter()
            .any(|sel| sel.matches(machine.platform, &machine.os_version))
        {
            return Some(wrong_platform(format!(
                "the recipe builds on {}; this machine is {}",
                selectors(&compat.build_hosts),
                describe(machine)
            )));
        }

        if let Some(runtime) = &compat.test_runtime
            && !runtime.matches(machine.platform, &machine.os_version)
        {
            return Some(wrong_platform(format!(
                "tests must run on {runtime}; this machine is {}, and a build is never \
                 reported as validated on a host other than its test runtime",
                describe(machine)
            )));
        }

        match &spec.placement {
            PlacementChoice::Any | PlacementChoice::Prefer { .. } => {}
            PlacementChoice::Require { platform } => {
                if !platform.matches(machine.platform, &machine.os_version) {
                    return Some(placement(format!(
                        "the submission requires {platform}; this machine is {}",
                        describe(machine)
                    )));
                }
            }
            PlacementChoice::Machine { machine: wanted } => match self.pin_match(machine, wanted) {
                PinMatch::Yes => {}
                PinMatch::No => {
                    return Some(placement(format!(
                        "the submission requires machine `{wanted}`"
                    )));
                }
                PinMatch::Shared(sharing) => {
                    return Some(placement(format!(
                        "the submission requires machine `{wanted}`, a name {sharing} \
                         machines share; request it by id ({})",
                        machine.id
                    )));
                }
            },
            PlacementChoice::Pool { pool } => {
                if !machine.policy.in_pool(pool) {
                    let mut pools: Vec<&str> =
                        machine.policy.pools.iter().map(String::as_str).collect();
                    for rule in machine
                        .policy
                        .dedicated_to
                        .iter()
                        .chain(&machine.policy.prefer_workloads)
                    {
                        if let bella_core::machine::DedicationRule::Pool { pool: p } = rule
                            && !pools.contains(&p.as_str())
                        {
                            pools.push(p.as_str());
                        }
                    }
                    let member_of = if pools.is_empty() {
                        "no pool".to_string()
                    } else {
                        format!("`{}`", pools.join("`, `"))
                    };
                    return Some(placement(format!(
                        "the submission requires pool `{pool}`; this machine is in {member_of}"
                    )));
                }
            }
        }

        if machine.platform.os == Os::Windows
            && let Some(why) = &job.snapshot_windows_incompatible
        {
            return Some(wrong_platform(format!(
                "the snapshot cannot be materialized on Windows: {why}"
            )));
        }
        if job.snapshot_case_sensitive_only && !machine.case_sensitive_fs {
            return Some(wrong_platform(
                "the snapshot has paths that differ only by case; this machine's work volume \
                 is case-insensitive"
                    .to_string(),
            ));
        }
        if job.snapshot_has_symlinks && !machine.supports_symlinks {
            return Some(wrong_platform(
                "the snapshot contains symbolic links; this machine cannot create them".to_string(),
            ));
        }

        if compat.isolation > IsolationLevel::Native {
            return Some(blocker_labeled(
                &idx.label,
                Code::MissingCapability,
                true,
                format!(
                    "the job requires {:?} isolation; this machine offers native execution only",
                    compat.isolation
                )
                .to_lowercase(),
            ));
        }

        if idx.builds_disabled {
            return Some(blocker_labeled(
                &idx.label,
                Code::BuildsDisabled,
                true,
                "this machine's policy does not accept builds",
            ));
        }
        let Some(project) = self.projects.get(&job.project) else {
            return Some(blocker_labeled(
                &idx.label,
                Code::ProjectNotAllowed,
                true,
                format!(
                    "project {} is not known to the scheduler, so its policy cannot be checked",
                    job.project
                ),
            ));
        };
        if let Some(allowed) = &machine.policy.allowed_projects
            && !allowed.contains(&job.project)
        {
            return Some(blocker_labeled(
                &idx.label,
                Code::ProjectNotAllowed,
                true,
                format!(
                    "project `{}` is not on this machine's list of allowed projects",
                    project.name
                ),
            ));
        }
        if !machine.policy.accepts_workload(spec) {
            return Some(placement(format!(
                "this machine is dedicated to {}",
                machine.policy.dedication_summary()
            )));
        }
        if machine.connected
            && !machine.on_lan
            && (spec.source_lan_only || project.policy.source_lan_only)
        {
            let source = if spec.source_lan_only {
                "the recipe".to_string()
            } else {
                format!("project `{}`", project.name)
            };
            return Some(blocker_labeled(
                &idx.label,
                Code::SourceLanOnly,
                true,
                format!(
                    "{source} keeps source on the local network; this machine is not on it, \
                     and no priority or override changes that"
                ),
            ));
        }

        if let Some(short) = spec.envelope.peak.first_shortfall(&machine.managed_ceiling) {
            return Some(blocker_labeled(
                &idx.label,
                Code::MachineTooSmall,
                true,
                format!(
                    "needs {}; this machine can grant at most {}{}",
                    units::amount(&short.dimension, short.requested),
                    units::bare(&short.dimension, short.available),
                    rounded_shortfall(&short.dimension, short.requested, short.available)
                ),
            ));
        }

        None
    }

    pub(crate) fn dependency_warnings(&self, job: &QueuedJob) -> Vec<MachineBlocker> {
        let mut warnings = Vec::new();
        if job.spec.compatibility.requires.is_empty() {
            return warnings;
        }
        for mi in 0..self.machines.len() {
            let idx = &self.machine_idx[mi];
            if !idx.dep_warning_eligible || self.is_host_blocked(job, mi) {
                continue;
            }
            for requirement in &job.spec.compatibility.requires {
                if let Some(cached) = self.cap_cache.get(requirement) {
                    if let Some(c) = &cached[mi] {
                        let msg = c.dep_message.as_deref().unwrap_or(c.message.as_str());
                        warnings.push(blocker_labeled(
                            &idx.label,
                            Code::MissingCapability,
                            c.permanent,
                            msg,
                        ));
                    }
                    continue;
                }
                let cands = idx
                    .caps_by_name
                    .get(requirement.name.as_str())
                    .map(CapBucket::as_slice)
                    .unwrap_or(&[]);
                if let Err(mismatch) = requirement.check_candidates(cands) {
                    let mut message =
                        mismatch_message(&self.capability_names, requirement, &mismatch);
                    if requirement.name == "playwright-chromium"
                        && matches!(&mismatch, CapabilityMismatch::NotUsable { .. })
                    {
                        for &cap in cands {
                            if requirement.version.as_ref().is_none_or(|v| {
                                bella_core::version::satisfies(
                                    cap.version.as_deref().unwrap_or(""),
                                    v,
                                )
                            }) && let Some(lib) = cap.attributes.get("missing_library")
                            {
                                message.push_str(&format!(
                                    "; revision {} needs {}",
                                    cap.version.as_deref().unwrap_or("unknown"),
                                    lib
                                ));
                            }
                        }
                    }
                    warnings.push(blocker_labeled(
                        &idx.label,
                        Code::MissingCapability,
                        mismatch_is_permanent(&mismatch),
                        message,
                    ));
                }
            }
        }
        warnings
    }
}

pub(crate) fn load_blocker_labeled(
    job: &QueuedJob,
    machine: &MachineState,
    machine_label: &str,
    load: &MachineLoad,
) -> Option<MachineBlocker> {
    if let Some(max) = machine.policy.max_concurrent_attempts
        && load.held_attempts >= max
    {
        return Some(blocker_labeled(
            machine_label,
            Code::MachineConcurrencyLimit,
            false,
            format!(
                "runs {} of at most {max} concurrent attempts",
                load.held_attempts
            ),
        ));
    }

    let peak = &job.spec.envelope.peak;
    if let Some(p) = &load.physical {
        if p.limit.is_some_and(|limit| p.attempts >= limit) {
            return Some(blocker_labeled(
                machine_label,
                Code::MachineConcurrencyLimit,
                false,
                "physical host concurrency limit reached",
            ));
        }
        let physical_cap_storage;
        let physical_cap = if p.attempts == 0
            && !p.cross_os_guest
            && p.host_allow_idle_entry
            && p.host_memory_ceiling > p.capacity.memory_bytes
        {
            let mut c = p.capacity.clone();
            c.memory_bytes = p.host_memory_ceiling;
            physical_cap_storage = c;
            &physical_cap_storage
        } else {
            &p.capacity
        };
        if let Some(short) =
            p.reserved
                .sum_first_shortfall_shared(peak, physical_cap, !p.cross_os_guest)
        {
            let dim = short.dimension.as_str();
            let wanted = if p.cross_os_guest && matches!(dim, "memory" | "disk") {
                0
            } else {
                units::dimension_of(peak, dim)
            };
            let ext_dim = units::dimension_of(&p.external_reserved, dim);
            let code = if ext_dim > 0 {
                Code::ExternalReservation
            } else {
                Code::WaitingForCapacity
            };
            let mut message = format!(
                "shared physical host budget needs {}, {} free across host and guests",
                units::amount(dim, wanted),
                units::amount(
                    dim,
                    short
                        .available
                        .saturating_sub(units::dimension_of(&p.reserved, dim))
                )
            );
            if ext_dim > 0 {
                message.push_str(&format!(
                    "; {} reserved on physical host for external work",
                    units::amount(dim, ext_dim)
                ));
            }
            return Some(blocker_labeled(machine_label, code, false, message));
        }
        if p.all_memory_reserved.saturating_add(peak.memory_bytes) > p.host_memory_ceiling {
            let code = if p.external_reserved.memory_bytes > 0 {
                Code::ExternalReservation
            } else {
                Code::WaitingForCapacity
            };
            return Some(blocker_labeled(
                machine_label,
                code,
                false,
                format!(
                    "shared physical host budget needs {}, {} free across host and guests",
                    units::amount("memory", peak.memory_bytes),
                    units::amount(
                        "memory",
                        p.host_memory_ceiling.saturating_sub(p.all_memory_reserved)
                    )
                ),
            ));
        }
        if p.attempts > 0 && p.adaptive_cpu_scale_bps < 10_000 {
            let cap = scaled_cpu_milli(p.capacity.cpu_milli, p.adaptive_cpu_scale_bps);
            if p.reserved.cpu_milli.saturating_add(peak.cpu_milli) > cap {
                let pct = p.adaptive_cpu_scale_bps / 100;
                let free = cap.saturating_sub(p.reserved.cpu_milli);
                return Some(blocker_labeled(
                    machine_label,
                    Code::WaitingForCapacity,
                    false,
                    format!(
                        "shared physical host adaptive load cap ({pct}%) needs {}; {} free ({} of {} reserved)",
                        units::amount("cpu", peak.cpu_milli),
                        units::bare("cpu", free),
                        units::bare("cpu", p.reserved.cpu_milli),
                        units::bare("cpu", cap),
                    ),
                ));
            }
        }
    }
    let idle_cap_storage;
    let check_cap = if load.held_attempts == 0
        && let Some(idle_mem) = load.idle_entry_memory_ceiling
        && idle_mem > load.capacity.memory_bytes
    {
        let mut c = load.capacity.clone();
        c.memory_bytes = idle_mem;
        idle_cap_storage = c;
        &idle_cap_storage
    } else {
        &load.capacity
    };
    if let Some(short) = load.reserved.sum_first_shortfall(peak, check_cap) {
        let dim = short.dimension.as_str();
        let capacity = short.available;
        let reserved = units::dimension_of(&load.reserved, dim);
        let wanted = units::dimension_of(peak, dim);
        let free = capacity.saturating_sub(reserved);

        let mut message = if wanted == 0 {
            format!(
                "{} is over-committed: {} reserved of {} grantable{}",
                dim.strip_prefix("token:").unwrap_or(dim),
                units::bare(dim, reserved),
                units::bare(dim, capacity),
                rounded_shortfall(dim, reserved, capacity)
            )
        } else {
            format!(
                "needs {}; {} free ({} of {} reserved){}",
                units::amount(dim, wanted),
                units::bare(dim, free),
                units::bare(dim, reserved),
                units::bare(dim, capacity),
                rounded_shortfall(dim, wanted, free)
            )
        };
        let ceiling = units::dimension_of(&machine.managed_ceiling, dim);
        let ext_reserved = units::dimension_of(&machine.external_reserved, dim);
        let mut code = Code::WaitingForCapacity;
        if ext_reserved > 0 {
            let mut without_external = units::dimension_of(
                &effective_capacity(&machine.managed_ceiling, machine.effective_budget.as_ref()),
                dim,
            );
            if dim == "memory" && load.held_attempts == 0 && machine.allow_idle_entry {
                without_external = without_external.max(machine.managed_ceiling.memory_bytes);
            }
            if reserved.saturating_add(wanted) <= without_external {
                code = Code::ExternalReservation;
            }
            if let Some(summary) = &machine.external_reservation_summary
                && !summary.is_empty()
            {
                message.push_str(&format!(
                    "; {} reserved for external work ({summary})",
                    units::amount(dim, ext_reserved)
                ));
            } else {
                message.push_str(&format!(
                    "; {} reserved for external work",
                    units::amount(dim, ext_reserved)
                ));
            }
        } else if capacity < ceiling {
            message.push_str(&format!(
                "; the worker currently grants {} of its {} ceiling",
                units::bare(dim, capacity),
                units::bare(dim, ceiling)
            ));
        }
        return Some(blocker_labeled(machine_label, code, false, message));
    }
    if load.held_attempts > 0 && load.adaptive_cpu_scale_bps < 10_000 {
        let cap = scaled_cpu_milli(load.capacity.cpu_milli, load.adaptive_cpu_scale_bps);
        if load.reserved.cpu_milli.saturating_add(peak.cpu_milli) > cap {
            let pct = load.adaptive_cpu_scale_bps / 100;
            let free = cap.saturating_sub(load.reserved.cpu_milli);
            return Some(blocker_labeled(
                machine_label,
                Code::WaitingForCapacity,
                false,
                format!(
                    "adaptive load cap ({pct}%) needs {}; {} free ({} of {} reserved)",
                    units::amount("cpu", peak.cpu_milli),
                    units::bare("cpu", free),
                    units::bare("cpu", load.reserved.cpu_milli),
                    units::bare("cpu", cap),
                ),
            ));
        }
    }
    if let Some((pct, cap, reserved)) = load.learned_memory_block(peak.memory_bytes) {
        return Some(blocker_labeled(
            machine_label,
            Code::WaitingForCapacity,
            false,
            format!(
                "learned memory cap ({pct}%, after it ran short) needs {}; {} free ({} of {} reserved)",
                units::amount("memory", peak.memory_bytes),
                units::bare("memory", cap.saturating_sub(reserved)),
                units::bare("memory", reserved),
                units::bare("memory", cap),
            ),
        ));
    }
    None
}

/// Two different byte counts can round to the same display value.
fn rounded_shortfall(dimension: &str, needed: u64, available: u64) -> String {
    if matches!(dimension, "memory" | "disk")
        && needed > available
        && units::bytes(needed) == units::bytes(available)
    {
        format!(" ({} short)", units::bytes(needed - available))
    } else {
        String::new()
    }
}

/// A blocker for a machine that is being kept free for another job.
pub(crate) fn held_back_blocker_labeled(machine_label: &str, message: String) -> MachineBlocker {
    blocker_labeled(machine_label, Code::ReservedForOlderJob, false, message)
}

/// A blocker for a machine currently held for higher-priority preferred workloads.
pub(crate) fn preferred_workload_blocker_labeled(
    machine_label: &str,
    message: String,
) -> MachineBlocker {
    blocker_labeled(machine_label, Code::WaitingForCapacity, false, message)
}

#[allow(dead_code)]
pub(crate) fn held_back_blocker(machine: &MachineState, message: String) -> MachineBlocker {
    blocker(machine, Code::ReservedForOlderJob, false, message)
}

/// Every machine, in id order, with `Ok` when it could take the job right
/// now and otherwise the reason it cannot.
pub(crate) fn evaluate(
    state: &FleetState,
    job: &QueuedJob,
) -> Vec<(MachineId, Result<(), MachineBlocker>)> {
    let fleet = Fleet::new_single(state);
    fleet
        .machines
        .iter()
        .enumerate()
        .map(|(mi, machine)| {
            let load = fleet.load_mi(mi);
            let found = fleet.standing_blocker_mi(job, mi, Some(&load)).or_else(|| {
                load_blocker_labeled(job, machine, &fleet.machine_idx[mi].label, &load)
            });
            (machine.id.clone(), found.map_or(Ok(()), Err))
        })
        .collect()
}

pub(crate) fn evaluate_batch(
    state: &FleetState,
    jobs: &[QueuedJob],
) -> Vec<Vec<(MachineId, Result<(), MachineBlocker>)>> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let fleet = Fleet::new_single(state);
    let loads: Vec<MachineLoad> = (0..fleet.machines.len())
        .map(|mi| fleet.load_mi(mi))
        .collect();
    jobs.iter()
        .map(|job| {
            fleet
                .machines
                .iter()
                .enumerate()
                .map(|(mi, machine)| {
                    let load = &loads[mi];
                    let found = fleet.standing_blocker_mi(job, mi, Some(load)).or_else(|| {
                        load_blocker_labeled(job, machine, &fleet.machine_idx[mi].label, load)
                    });
                    (machine.id.clone(), found.map_or(Ok(()), Err))
                })
                .collect()
        })
        .collect()
}

pub(crate) fn dependency_warnings_and_placement_reason(
    state: &FleetState,
    job: &QueuedJob,
) -> (Vec<MachineBlocker>, Option<bella_core::job::QueueReason>) {
    let fleet = Fleet::new_single(state);
    let warnings = fleet.dependency_warnings(job);
    let mut blockers = Vec::with_capacity(fleet.machines.len());
    for (mi, machine) in fleet.machines.iter().enumerate() {
        let load = fleet.load_mi(mi);
        let found = fleet
            .standing_blocker_mi(job, mi, Some(&load))
            .or_else(|| load_blocker_labeled(job, machine, &fleet.machine_idx[mi].label, &load));
        match found {
            None => return (warnings, None),
            Some(blocker) => blockers.push(blocker),
        }
    }
    (warnings, Some(crate::engine::summarize(blockers)))
}
