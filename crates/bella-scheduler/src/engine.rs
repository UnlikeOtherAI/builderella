//! One scheduling pass: order the queue, place what fits, explain the rest.
//!
//! The algorithm is described in the crate documentation. Everything here
//! iterates in a fixed order (machines by id, jobs by queue time then id,
//! projects and sessions by id), so equal inputs give equal outputs however
//! the caller ordered its vectors.

use crate::eligibility::{
    Fleet, MachineLoad, held_back_blocker_labeled, load_blocker_labeled,
    preferred_workload_blocker_labeled,
};
use crate::model::{
    FleetState, MachineState, PlannedOffer, ProjectState, QueuedJob, Schedule, SchedulerConfig,
    SharedSchedule,
};
use crate::share::cmp_weighted;
use crate::units;
use bella_core::job::{MachineBlocker, Priority, QueueReason, QueueReasonCode as Code};
use bella_core::machine::MachineProfile;
use bella_core::platform::{Compatibility, PlacementChoice, Platform};
use bella_core::resources::ResourceVector;
use bella_core::{JobId, MachineId, ProjectId, SessionId, UnixMillis};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

const BANDS: usize = 5;
const INTERACTIVE: usize = 3;
const URGENT: usize = 4;
const BAND_ORDER: [Priority; BANDS] = [
    Priority::Maintenance,
    Priority::Background,
    Priority::Normal,
    Priority::Interactive,
    Priority::Urgent,
];

/// Ranking key for open candidate machines; lower is preferred.
type MachineRankKey = (
    bool,
    bool,
    Option<Reverse<(u64, u64)>>,
    u32,
    bool,
    bool,
    bool,
    u64,
    Option<u64>,
    Reverse<u64>,
    usize,
);

pub(crate) const RECONCILING: &str = "the controller is reconciling with its workers after a \
    restart and offers nothing until that is done";

fn band_index(priority: Priority) -> usize {
    match priority {
        Priority::Maintenance => 0,
        Priority::Background => 1,
        Priority::Normal => 2,
        Priority::Interactive => 3,
        Priority::Urgent => 4,
    }
}

/// The band a job is served in.
///
/// `Urgent` needs the project's `allow_urgent`; without it the job is
/// served as `Interactive`. A job that has waited `aging_after_ms` moves up
/// exactly one band, never past the configured ceiling and never into
/// `Urgent`.
fn effective_band(
    config: &SchedulerConfig,
    job: &QueuedJob,
    project: Option<&ProjectState>,
    now: UnixMillis,
) -> usize {
    let mut band = band_index(job.spec.priority);
    if band == URGENT && !project.is_some_and(|p| p.policy.allow_urgent) {
        band = INTERACTIVE;
    }
    let ceiling = band_index(config.aging_ceiling).min(INTERACTIVE);
    let waited = now.0.saturating_sub(job.queued_at.0);
    if waited >= config.aging_after_ms && band < ceiling {
        band += 1;
    }
    band
}

/// Where `job` stands in the order the scheduler serves jobs: 1 plus the
/// number of queued jobs in a higher band (after aging and the urgent
/// rule), plus those in the same band that were queued earlier. Fair share
/// between projects can still change the order inside a band.
pub(crate) fn queue_position(state: &FleetState, job: &JobId) -> Option<u32> {
    let me = state.queue.iter().find(|queued| queued.id == *job)?;
    let any_urgent = state
        .queue
        .iter()
        .any(|q| q.spec.priority == Priority::Urgent);
    let urgent_projects: HashSet<&ProjectId> = if any_urgent {
        state
            .projects
            .iter()
            .filter(|p| p.policy.allow_urgent)
            .map(|p| &p.id)
            .collect()
    } else {
        HashSet::new()
    };
    let ceiling = band_index(state.config.aging_ceiling).min(INTERACTIVE);
    let band_of = |queued: &QueuedJob| {
        let mut band = band_index(queued.spec.priority);
        if band == URGENT && !urgent_projects.contains(&queued.project) {
            band = INTERACTIVE;
        }
        let waited = state.now.0.saturating_sub(queued.queued_at.0);
        if waited >= state.config.aging_after_ms && band < ceiling {
            band += 1;
        }
        band
    };
    let mine = (band_of(me), me.queued_at, &me.id);
    let ahead = state
        .queue
        .iter()
        .filter(|other| other.id != me.id)
        .filter(|other| {
            let band = band_of(other);
            band > mine.0 || (band == mine.0 && (other.queued_at, &other.id) < (mine.1, mine.2))
        })
        .count();
    u32::try_from(ahead + 1).ok()
}

/// Compute `queue_position` for every queued job in a single `O(Q log Q + P)` pass.
pub(crate) fn queue_positions(state: &FleetState) -> HashMap<JobId, u32> {
    let any_urgent = state
        .queue
        .iter()
        .any(|q| q.spec.priority == Priority::Urgent);
    let urgent_projects: HashSet<&ProjectId> = if any_urgent {
        state
            .projects
            .iter()
            .filter(|p| p.policy.allow_urgent)
            .map(|p| &p.id)
            .collect()
    } else {
        HashSet::new()
    };
    let ceiling = band_index(state.config.aging_ceiling).min(INTERACTIVE);
    let mut ordered: Vec<(usize, UnixMillis, &JobId)> = state
        .queue
        .iter()
        .map(|q| {
            let mut band = band_index(q.spec.priority);
            if band == URGENT && !urgent_projects.contains(&q.project) {
                band = INTERACTIVE;
            }
            let waited = state.now.0.saturating_sub(q.queued_at.0);
            if waited >= state.config.aging_after_ms && band < ceiling {
                band += 1;
            }
            (band, q.queued_at, &q.id)
        })
        .collect();
    ordered.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| (a.1, a.2).cmp(&(b.1, b.2))));
    let mut out = HashMap::with_capacity(ordered.len());
    for (idx, (_, _, id)) in ordered.into_iter().enumerate() {
        out.entry(id.clone())
            .or_insert_with(|| u32::try_from(idx + 1).unwrap_or(u32::MAX));
    }
    out
}

type SessionKey<'a> = Option<&'a SessionId>;

struct ProjectLoad<'a> {
    state: Option<&'a ProjectState>,
    reserved: ResourceVector,
    dominant_share: u64,
    weight: u64,
    held_attempts: u32,
    environments: u32,
    /// Monotonic version bumped whenever `dominant_share`, `held_attempts`, or
    /// the project's top session changes. Used for lazy heap invalidation.
    version: u64,
}

/// Entry in a project's session min-heap (inverted for `BinaryHeap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SessionHeapEntry {
    held: u64,
    head_job_idx: usize,
    session_idx: usize,
    version: u64,
}

impl Ord for SessionHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering so `BinaryHeap::pop` yields the minimum `(held, head_job_idx)`.
        (other.held, other.head_job_idx, other.session_idx).cmp(&(
            self.held,
            self.head_job_idx,
            self.session_idx,
        ))
    }
}

impl PartialOrd for SessionHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Entry in a band's project min-heap (inverted for `BinaryHeap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProjectHeapEntry {
    share: u64,
    attempts: u64,
    weight: u64,
    head_job_idx: usize,
    project_idx: usize,
    project_version: u64,
    band_proj_version: u64,
}

impl Ord for ProjectHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering so `BinaryHeap::pop` yields the best project first.
        cmp_weighted(other.share, other.weight, self.share, self.weight)
            .then_with(|| cmp_weighted(other.attempts, other.weight, self.attempts, self.weight))
            .then_with(|| other.head_job_idx.cmp(&self.head_job_idx))
            .then_with(|| other.project_idx.cmp(&self.project_idx))
    }
}

impl PartialOrd for ProjectHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
struct BandProjectState {
    /// Dense global `session_idx` -> queue of job indices (oldest first).
    sessions: HashMap<usize, VecDeque<usize>>,
    session_heap: BinaryHeap<SessionHeapEntry>,
    /// Bumped whenever this project's head session or head job in this band changes.
    band_version: u64,
}

#[derive(Default)]
struct BandState {
    /// Dense `project_idx` -> sessions queued in this band.
    projects: HashMap<usize, BandProjectState>,
    project_heap: BinaryHeap<ProjectHeapEntry>,
}

/// Waiting jobs grouped by band, project and session, backed by lazy-updated
/// binary heaps so popping `Q` jobs takes `O(Q log(P + S))`.
#[derive(Default)]
struct Lanes {
    bands: [BandState; BANDS],
}

/// Borrowed equivalence key for jobs that produce identical standing blockers,
/// load blockers, and dependency warnings against a fixed fleet state.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct JobShapeKey<'a> {
    origin_platform: Platform,
    compatibility: &'a Compatibility,
    placement: &'a PlacementChoice,
    peak: &'a ResourceVector,
    source_lan_only: bool,
    snapshot_windows_incompatible: Option<&'a str>,
    snapshot_case_sensitive_only: bool,
    snapshot_has_symlinks: bool,
    /// Only populated when project identity can alter blockers (unknown project,
    /// machine project allow-list, or project-level `source_lan_only`).
    project: Option<&'a ProjectId>,
}

fn job_shape_key<'a>(fleet: &'a Fleet<'a>, job: &'a QueuedJob) -> JobShapeKey<'a> {
    let project = match fleet.projects.get(&job.project) {
        None => Some(&job.project),
        Some(p) if fleet.any_project_restriction || p.policy.source_lan_only => Some(&job.project),
        Some(_) => None,
    };
    JobShapeKey {
        origin_platform: job.origin_platform,
        compatibility: &job.spec.compatibility,
        placement: &job.spec.placement,
        peak: &job.spec.envelope.peak,
        source_lan_only: job.spec.source_lan_only,
        snapshot_windows_incompatible: job.snapshot_windows_incompatible.as_deref(),
        snapshot_case_sensitive_only: job.snapshot_case_sensitive_only,
        snapshot_has_symlinks: job.snapshot_has_symlinks,
        project,
    }
}

/// One in this many of the machines a waiting job could use may be kept free
/// for jobs past the starvation threshold, and never fewer than one.
const HOLD_SHARE: usize = 3;

/// A machine kept free for one job that has waited past the threshold.
struct Hold {
    job: JobId,
    waited_ms: u64,
    band: usize,
    urgent: bool,
    /// Whether the holding job matches this machine's `prefer_workloads`.
    /// Preferred workloads override a non-preferred overflow job's hold.
    preferred: bool,
    /// The holding job's base queue reason before the "takes no other work"
    /// note was appended, so superseding the hold does not leave stale claims.
    base_reason: Arc<QueueReason>,
}

/// Per-shape precomputed eligibility and cached immutable standing blockers.
struct ShapeInfo {
    sole_machine: Option<usize>,
    /// Machines passing all shape-level standing checks (`can_accept_standing_shape`).
    standing_ok: Vec<usize>,
    /// Non-admitting machines on shared physical hosts whose standing blocker
    /// can change when a sibling takes an offer.
    dynamic_non_admitting: Vec<usize>,
    /// Lazily populated immutable standing blockers per machine index (`None`
    /// for machines in `standing_ok` or `dynamic_non_admitting`).
    standing_blockers: Option<Vec<Option<MachineBlocker>>>,
}

struct Pass<'a> {
    fleet: &'a Fleet<'a>,
    /// Queue time, then id. Index `i < j` iff `(jobs[i].queued_at, &jobs[i].id) < (jobs[j].queued_at, &jobs[j].id)`.
    jobs: Vec<&'a QueuedJob>,
    /// Dense shape index per job (`0..shapes.len()`).
    job_shapes: Vec<usize>,
    /// Dense project index per job (`0..projects.len()`).
    job_projects: Vec<usize>,
    /// Whether each job has been offered in this pass.
    offered: Vec<bool>,
    shapes: Vec<ShapeInfo>,
    loads: Vec<MachineLoad>,
    /// Whether any machine in the fleet configures `prefer_workloads`.
    any_preferring: bool,
    /// Per machine: job indices that match `machine.policy.prefer_workloads`,
    /// have no standing eligibility blocker on this machine, and satisfy
    /// `will_have_room` on this machine.
    preferred_waiters: Vec<Vec<usize>>,
    /// Per machine: whether non-preferred overflow jobs are currently withheld
    /// from this machine for eligible waiting preferred workloads.
    withheld_for_preferred: Vec<bool>,
    /// True during Phase 1 when initially protected preferring machines are
    /// withheld from non-preferred jobs and overflow candidates are deferred.
    deferring_phase: bool,
    /// Starving overflow jobs deferred from Phase 1 to Phase 2.
    deferred_starving: Vec<usize>,
    /// Non-starving overflow jobs deferred from Phase 1 to Phase 2.
    deferred_fresh: Vec<usize>,
    /// Per-machine version bumped whenever that machine's load, hold, or
    /// preference-protection status changes.
    machine_versions: Vec<u64>,
    /// Dense project table: `0..projects.len()`.
    project_ids: HashMap<&'a ProjectId, usize>,
    projects: Vec<ProjectLoad<'a>>,
    /// Dense global `(project_idx, session_key)` table.
    session_ids: HashMap<(usize, SessionKey<'a>), usize>,
    session_attempts: Vec<u64>,
    session_versions: Vec<u64>,
    band_reserved: [ResourceVector; BANDS],
    band_share: [u64; BANDS],
    band_attempts: [u64; BANDS],
    holds: HashMap<usize, Hold>,
    /// The job that has waited longest past the threshold among those that
    /// some machine would have room for in the end. It may always claim one.
    longest_waiting: Option<usize>,
    /// Cached unplaced `Arc<QueueReason>` by `(shape_id, urgent)`, tagged with
    /// the combined version of the machines relevant to that shape.
    reason_cache: HashMap<(usize, bool), (u64, Arc<QueueReason>)>,
    /// Reusable scratch buffer for open machine indices in `consider`.
    open_scratch: Vec<usize>,
    /// Per machine: jobs still waiting that could run nowhere else.
    waiting_only_here: Vec<u32>,
    out: SharedSchedule,
}

fn sorted_unique_jobs(state: &FleetState) -> Vec<&QueuedJob> {
    let mut jobs: Vec<&QueuedJob> = state.queue.iter().collect();
    jobs.sort_unstable_by(|a, b| (a.queued_at, &a.id).cmp(&(b.queued_at, &b.id)));
    let mut seen = HashSet::with_capacity(jobs.len());
    jobs.retain(|job| seen.insert(&job.id));
    jobs
}

pub(crate) fn schedule(state: &FleetState) -> Schedule {
    schedule_shared(state).into_schedule()
}

fn schedule_shared(state: &FleetState) -> SharedSchedule {
    let jobs = sorted_unique_jobs(state);

    if state.reconciling {
        let reason = Arc::new(QueueReason::new(Code::ControllerReconciling, RECONCILING));
        let reasons = jobs
            .iter()
            .map(|job| (job.id.clone(), Arc::clone(&reason)))
            .collect();
        return SharedSchedule {
            offers: Vec::new(),
            reasons,
        };
    }

    let fleet = Fleet::new(state);
    run_pass(&fleet, jobs)
}

/// Compute both the scheduling pass and per-job dependency warnings while
/// constructing the indexed [`Fleet`] only once.
pub(crate) fn schedule_and_warnings(
    state: &FleetState,
) -> (Schedule, BTreeMap<JobId, Vec<MachineBlocker>>) {
    let (sched, shared_warnings) = schedule_and_warnings_shared(state);
    let warnings = shared_warnings
        .into_iter()
        .map(|(id, list)| (id, list.to_vec()))
        .collect();
    (sched.into_schedule(), warnings)
}

pub(crate) fn schedule_and_warnings_shared(
    state: &FleetState,
) -> (SharedSchedule, BTreeMap<JobId, Arc<[MachineBlocker]>>) {
    let jobs = sorted_unique_jobs(state);
    let fleet = Fleet::new(state);
    let mut warnings = BTreeMap::new();
    let mut dep_cache: HashMap<JobShapeKey<'_>, Arc<[MachineBlocker]>> = HashMap::new();
    for job in &jobs {
        if !job.spec.compatibility.requires.is_empty() {
            let key = job_shape_key(&fleet, job);
            let list = dep_cache
                .entry(key)
                .or_insert_with(|| Arc::from(fleet.dependency_warnings(job)))
                .clone();
            warnings.insert(job.id.clone(), list);
        }
    }
    if state.reconciling {
        let reason = Arc::new(QueueReason::new(Code::ControllerReconciling, RECONCILING));
        let reasons = jobs
            .iter()
            .map(|job| (job.id.clone(), Arc::clone(&reason)))
            .collect();
        return (
            SharedSchedule {
                offers: Vec::new(),
                reasons,
            },
            warnings,
        );
    }
    (run_pass(&fleet, jobs), warnings)
}

pub(crate) fn dependency_warnings_all(state: &FleetState) -> BTreeMap<JobId, Vec<MachineBlocker>> {
    let fleet = Fleet::new(state);
    let mut warnings = BTreeMap::new();
    let mut dep_cache: HashMap<JobShapeKey<'_>, Vec<MachineBlocker>> = HashMap::new();
    for job in &state.queue {
        if !job.spec.compatibility.requires.is_empty() {
            let key = job_shape_key(&fleet, job);
            let list = dep_cache
                .entry(key)
                .or_insert_with(|| fleet.dependency_warnings(job))
                .clone();
            warnings.insert(job.id.clone(), list);
        }
    }
    warnings
}

fn run_pass<'a>(fleet: &'a Fleet<'a>, jobs: Vec<&'a QueuedJob>) -> SharedSchedule {
    let mut pass = Pass::new(fleet, jobs);
    let threshold = fleet.state.config.starvation_threshold_ms;
    let (starving, fresh): (Vec<usize>, Vec<usize>) =
        (0..pass.jobs.len()).partition(|&idx| pass.waited_ms(idx) >= threshold);
    pass.longest_waiting = starving.iter().copied().find(|&idx| {
        let job = pass.jobs[idx];
        let shape_id = pass.job_shapes[idx];
        pass.shapes[shape_id]
            .standing_ok
            .iter()
            .copied()
            .any(|mi| !fleet.has_standing_blocker_mi(job, mi) && pass.will_have_room(job, mi))
    });
    let has_initial_protection = pass.withheld_for_preferred.iter().any(|&w| w);
    pass.deferring_phase = has_initial_protection;
    pass.run(&starving, true);
    pass.run(&fresh, false);

    if has_initial_protection {
        pass.deferring_phase = false;
        pass.reason_cache.clear();
        pass.refresh_preferred_protection();
        let mut deferred_starving = std::mem::take(&mut pass.deferred_starving);
        let mut deferred_fresh = std::mem::take(&mut pass.deferred_fresh);
        deferred_starving.sort_unstable();
        deferred_fresh.sort_unstable();
        pass.run(&deferred_starving, true);
        pass.run(&deferred_fresh, false);
    }
    pass.out
}

impl<'a> Pass<'a> {
    fn new(fleet: &'a Fleet<'a>, jobs: Vec<&'a QueuedJob>) -> Self {
        let state = fleet.state;
        let machine_count = fleet.machines.len();

        let mut waiting_only_here = vec![0u32; machine_count];
        let mut job_shapes = Vec::with_capacity(jobs.len());
        let mut shape_map: HashMap<JobShapeKey<'a>, usize> = HashMap::new();
        let mut shapes: Vec<ShapeInfo> = Vec::new();
        for job in &jobs {
            let key = job_shape_key(fleet, job);
            let shape_id = *shape_map.entry(key).or_insert_with(|| {
                let id = shapes.len();
                let mut sole: Option<usize> = None;
                let mut multiple = false;
                let mut standing_ok = Vec::new();
                let mut dynamic_non_admitting = Vec::new();
                for mi in 0..machine_count {
                    if !multiple && !fleet.is_permanently_blocked(job, mi) {
                        if sole.is_some() {
                            sole = None;
                            multiple = true;
                        } else {
                            sole = Some(mi);
                        }
                    }
                    if fleet.can_accept_standing_shape(job, mi) {
                        standing_ok.push(mi);
                    } else if !fleet.machines[mi].admitting
                        && !fleet.machine_idx[mi].host_group.is_empty()
                    {
                        dynamic_non_admitting.push(mi);
                    }
                }
                shapes.push(ShapeInfo {
                    sole_machine: sole,
                    standing_ok,
                    dynamic_non_admitting,
                    standing_blockers: None,
                });
                id
            });
            if let Some(mi) = shapes[shape_id].sole_machine {
                waiting_only_here[mi] += 1;
            }
            job_shapes.push(shape_id);
        }

        let mut project_ids: HashMap<&'a ProjectId, usize> =
            HashMap::with_capacity(fleet.projects.len());
        let mut projects: Vec<ProjectLoad<'a>> = Vec::with_capacity(fleet.projects.len());
        for (&id, &project) in &fleet.projects {
            let idx = projects.len();
            project_ids.insert(id, idx);
            let dominant_share = fleet.totals.dominant_share(&project.reserved);
            projects.push(ProjectLoad {
                state: Some(project),
                reserved: project.reserved.clone(),
                dominant_share,
                weight: u64::from(project.policy.weight.max(1)),
                held_attempts: project.held_attempts,
                environments: project.environments,
                version: 0,
            });
        }
        // Ensure queued jobs referencing unknown projects still get a dense project index.
        for job in &jobs {
            if !project_ids.contains_key(&job.project) {
                let idx = projects.len();
                project_ids.insert(&job.project, idx);
                projects.push(ProjectLoad {
                    state: None,
                    reserved: ResourceVector::ZERO,
                    dominant_share: 0,
                    weight: 1,
                    held_attempts: 0,
                    environments: 0,
                    version: 0,
                });
            }
        }

        let mut band_reserved: [ResourceVector; BANDS] =
            std::array::from_fn(|_| ResourceVector::ZERO);
        let mut band_attempts = [0u64; BANDS];
        let mut session_ids: HashMap<(usize, SessionKey<'a>), usize> = HashMap::new();
        let mut session_attempts: Vec<u64> = Vec::new();
        let mut session_versions: Vec<u64> = Vec::new();

        for held in &state.held {
            let band = band_index(held.priority);
            band_reserved[band].add_assign_saturating(&held.reserved);
            band_attempts[band] += 1;
            if let Some(&pi) = project_ids.get(&held.project) {
                let key = (pi, held.session.as_ref());
                let si = *session_ids.entry(key).or_insert_with(|| {
                    let next = session_attempts.len();
                    session_attempts.push(0);
                    session_versions.push(0);
                    next
                });
                session_attempts[si] += 1;
            }
        }
        let band_share: [u64; BANDS] =
            std::array::from_fn(|b| fleet.totals.dominant_share(&band_reserved[b]));

        let loads: Vec<MachineLoad> = (0..machine_count).map(|mi| fleet.load_mi(mi)).collect();
        let job_projects: Vec<usize> = jobs.iter().map(|job| project_ids[&job.project]).collect();
        let offered = vec![false; jobs.len()];
        let any_preferring = fleet
            .machines
            .iter()
            .any(|m| !m.policy.prefer_workloads.is_empty());
        let mut preferred_waiters = vec![Vec::new(); machine_count];
        if any_preferring {
            for (mi, &machine) in fleet.machines.iter().enumerate() {
                if machine.policy.prefer_workloads.is_empty() {
                    continue;
                }
                for (idx, &job) in jobs.iter().enumerate() {
                    if machine.policy.prefers_workload(&job.spec)
                        && !fleet.has_standing_blocker_mi(job, mi)
                        && will_have_room_for(job, machine, &loads[mi])
                    {
                        preferred_waiters[mi].push(idx);
                    }
                }
            }
        }

        let mut pass = Self {
            fleet,
            jobs,
            job_shapes,
            job_projects,
            offered,
            shapes,
            loads,
            any_preferring,
            preferred_waiters,
            withheld_for_preferred: vec![false; machine_count],
            deferring_phase: false,
            deferred_starving: Vec::new(),
            deferred_fresh: Vec::new(),
            machine_versions: vec![0; machine_count],
            project_ids,
            projects,
            session_ids,
            session_attempts,
            session_versions,
            band_reserved,
            band_share,
            band_attempts,
            holds: HashMap::new(),
            longest_waiting: None,
            reason_cache: HashMap::new(),
            open_scratch: Vec::with_capacity(machine_count),
            waiting_only_here,
            out: SharedSchedule::default(),
        };
        pass.refresh_preferred_protection();
        pass
    }

    /// Whether machine `mi` still has at least one unplaced, gate-passing
    /// preferred job that is eligible and will fit on `mi`.
    fn is_protected_for_preferred(&self, mi: usize) -> bool {
        self.preferred_waiters[mi].iter().any(|&p_idx| {
            !self.offered[p_idx]
                && self
                    .gate(self.jobs[p_idx], self.job_projects[p_idx])
                    .is_none()
        })
    }

    /// Recompute `withheld_for_preferred` across preferring machines and bump
    /// `machine_versions` for any machine whose protection status changed so
    /// cached explanations stay exact.
    fn refresh_preferred_protection(&mut self) {
        if !self.any_preferring {
            return;
        }
        for mi in 0..self.fleet.machines.len() {
            if self.preferred_waiters[mi].is_empty() {
                continue;
            }
            let protected = self.is_protected_for_preferred(mi);
            if self.withheld_for_preferred[mi] != protected {
                self.withheld_for_preferred[mi] = protected;
                self.bump_machine_version(mi);
            }
        }
    }

    #[inline]
    fn is_withheld_for_preferred(&self, job: &QueuedJob, mi: usize) -> bool {
        self.withheld_for_preferred[mi]
            && !self.fleet.machines[mi].policy.prefers_workload(&job.spec)
    }

    #[inline]
    fn shape_version(&self, shape_id: usize) -> u64 {
        let shape = &self.shapes[shape_id];
        let mut ver = 0u64;
        for &mi in &shape.standing_ok {
            ver = ver.wrapping_add(self.machine_versions[mi]);
        }
        for &mi in &shape.dynamic_non_admitting {
            ver = ver.wrapping_add(self.machine_versions[mi]);
        }
        ver
    }

    #[inline]
    fn bump_machine_version(&mut self, mi: usize) {
        self.machine_versions[mi] = self.machine_versions[mi].wrapping_add(1);
    }

    fn waited_ms(&self, idx: usize) -> u64 {
        self.fleet
            .state
            .now
            .0
            .saturating_sub(self.jobs[idx].queued_at.0)
    }

    fn ensure_session(&mut self, pi: usize, session: SessionKey<'a>) -> usize {
        *self.session_ids.entry((pi, session)).or_insert_with(|| {
            let next = self.session_attempts.len();
            self.session_attempts.push(0);
            self.session_versions.push(0);
            next
        })
    }

    /// Pop the best valid session head from `proj_state`, discarding stale heap entries.
    fn peek_best_session(&self, proj_state: &mut BandProjectState) -> Option<(usize, usize)> {
        while let Some(&top) = proj_state.session_heap.peek() {
            let valid = self.session_versions[top.session_idx] == top.version
                && proj_state
                    .sessions
                    .get(&top.session_idx)
                    .and_then(VecDeque::front)
                    .copied()
                    == Some(top.head_job_idx);
            if valid {
                return Some((top.session_idx, top.head_job_idx));
            }
            proj_state.session_heap.pop();
        }
        None
    }

    fn push_project_entry(&self, band_state: &mut BandState, pi: usize) {
        let Some(proj_state) = band_state.projects.get_mut(&pi) else {
            return;
        };
        let Some((_, head_job_idx)) = self.peek_best_session(proj_state) else {
            return;
        };
        let proj = &self.projects[pi];
        band_state.project_heap.push(ProjectHeapEntry {
            share: proj.dominant_share,
            attempts: u64::from(proj.held_attempts),
            weight: proj.weight,
            head_job_idx,
            project_idx: pi,
            project_version: proj.version,
            band_proj_version: proj_state.band_version,
        });
    }

    /// Consider every job in `indices` once, in service order.
    fn run(&mut self, indices: &[usize], starving: bool) {
        if indices.is_empty() {
            return;
        }
        let state = self.fleet.state;
        let mut lanes = Lanes::default();
        for &idx in indices {
            let job = self.jobs[idx];
            let pi = self.project_ids[&job.project];
            let project = self.projects[pi].state;
            let band = effective_band(&state.config, job, project, state.now);
            let si = self.ensure_session(pi, job.session.as_ref());
            lanes.bands[band]
                .projects
                .entry(pi)
                .or_default()
                .sessions
                .entry(si)
                .or_default()
                .push_back(idx);
        }

        // Seed session heaps and project heaps once per band.
        for band_state in &mut lanes.bands {
            let project_keys: Vec<usize> = band_state.projects.keys().copied().collect();
            for pi in project_keys {
                if let Some(proj_state) = band_state.projects.get_mut(&pi) {
                    for (&si, queue) in &proj_state.sessions {
                        if let Some(&head_job_idx) = queue.front() {
                            proj_state.session_heap.push(SessionHeapEntry {
                                held: self.session_attempts[si],
                                head_job_idx,
                                session_idx: si,
                                version: self.session_versions[si],
                            });
                        }
                    }
                }
                self.push_project_entry(band_state, pi);
            }
        }

        while let Some((idx, band, pi, si)) = self.next(&mut lanes) {
            let offered = self.consider(idx, band, pi, si, starving);
            if offered {
                // `offer()` bumped `projects[pi].version` and `session_versions[si]`.
                // Push updated heap entries in every band where `pi` still has work.
                for band_state in &mut lanes.bands {
                    if let Some(proj_state) = band_state.projects.get_mut(&pi) {
                        if let Some(queue) = proj_state.sessions.get(&si)
                            && let Some(&head_job_idx) = queue.front()
                        {
                            proj_state.session_heap.push(SessionHeapEntry {
                                held: self.session_attempts[si],
                                head_job_idx,
                                session_idx: si,
                                version: self.session_versions[si],
                            });
                        }
                        proj_state.band_version += 1;
                        self.push_project_entry(band_state, pi);
                    }
                }
            }
        }
    }

    /// Remove and return the job to consider next, with its band, project idx, and session idx.
    fn next(&self, lanes: &mut Lanes) -> Option<(usize, usize, usize, usize)> {
        let band = self.pick_band(lanes)?;
        let band_state = &mut lanes.bands[band];
        let pi = loop {
            let top = band_state.project_heap.pop()?;
            let Some(proj_state) = band_state.projects.get(&top.project_idx) else {
                continue;
            };
            if self.projects[top.project_idx].version == top.project_version
                && proj_state.band_version == top.band_proj_version
            {
                break top.project_idx;
            }
        };

        let (si, idx) = {
            let proj_state = band_state.projects.get_mut(&pi)?;
            let (si, _) = self.peek_best_session(proj_state)?;
            proj_state.session_heap.pop();
            let lane = proj_state.sessions.get_mut(&si)?;
            let idx = lane.pop_front()?;
            if let Some(&next_head) = lane.front() {
                proj_state.session_heap.push(SessionHeapEntry {
                    held: self.session_attempts[si],
                    head_job_idx: next_head,
                    session_idx: si,
                    version: self.session_versions[si],
                });
            } else {
                proj_state.sessions.remove(&si);
            }
            proj_state.band_version += 1;
            (si, idx)
        };

        let remove_project = band_state
            .projects
            .get(&pi)
            .is_some_and(|p| p.sessions.is_empty());
        if remove_project {
            band_state.projects.remove(&pi);
        } else {
            self.push_project_entry(band_state, pi);
        }

        Some((idx, band, pi, si))
    }

    /// The band with work waiting that holds the least per unit of weight.
    /// Ties go to the higher band.
    fn pick_band(&self, lanes: &Lanes) -> Option<usize> {
        let weights = &self.fleet.state.config.band_weights;
        let mut best: Option<(usize, u64, u64, u64)> = None;
        for band in (0..BANDS).rev() {
            if lanes.bands[band].projects.is_empty() {
                continue;
            }
            let weight = weights.weight(BAND_ORDER[band]);
            let share = self.band_share[band];
            let attempts = self.band_attempts[band];
            let better = best.is_none_or(|(_, best_share, best_attempts, best_weight)| {
                cmp_weighted(share, weight, best_share, best_weight)
                    .then_with(|| cmp_weighted(attempts, weight, best_attempts, best_weight))
                    == Ordering::Less
            });
            if better {
                best = Some((band, share, attempts, weight));
            }
        }
        best.map(|(band, ..)| band)
    }

    /// Reasons that stop a job whatever machine is considered.
    fn gate(&self, job: &QueuedJob, pi: usize) -> Option<QueueReason> {
        let load = &self.projects[pi];
        job_gate(
            job,
            load.state
                .map(|s| (s, load.held_attempts, load.environments)),
        )
    }

    /// Ranking tuple for an open machine; lower is better.
    fn machine_rank_key(
        &self,
        shape_id: usize,
        job: &QueuedJob,
        mi: usize,
        urgent: bool,
        service_ms: Option<u64>,
    ) -> MachineRankKey {
        let fleet = self.fleet;
        let machine = fleet.machines[mi];
        let peak = &job.spec.envelope.peak;
        let misses_preference = match &job.spec.placement {
            PlacementChoice::Prefer { platform } => {
                !platform.matches(machine.platform, &machine.os_version)
            }
            _ => false,
        };
        let overflow_on_preferring = !machine.policy.prefer_workloads.is_empty()
            && !machine.policy.prefers_workload(&job.spec);
        let protected = machine.policy.profile == MachineProfile::ProtectedWorkstation;
        let own = u32::from(self.shapes[shape_id].sole_machine == Some(mi));
        let depended_on = self.waiting_only_here[mi].saturating_sub(own);
        let load = &self.loads[mi];
        let free_cpu = load.free_cpu.saturating_sub(peak.cpu_milli);
        let free_mem = load.free_mem.saturating_sub(peak.memory_bytes);
        let free_disk = load.free_disk.saturating_sub(peak.disk_bytes);
        let headroom = fleet.totals.headroom_scalars(free_cpu, free_mem, free_disk);
        let current_load_bps = load.current_load_bps;
        let spillover_bps = u64::from(fleet.state.config.cpu_spillover_bps);
        let over_spillover = spillover_bps > 0 && current_load_bps >= spillover_bps;
        let saturated_load_bps = if over_spillover { current_load_bps } else { 0 };
        (
            misses_preference,
            job.history.timed_out_on.contains_key(&machine.id),
            urgent.then_some(Reverse((free_cpu, free_mem))),
            depended_on,
            over_spillover,
            overflow_on_preferring,
            protected,
            saturated_load_bps,
            service_ms,
            Reverse(headroom),
            mi,
        )
    }

    /// What keeps a job off a machine. Urgent work passes a non-urgent hold,
    /// a job preferred on this machine overrides a non-preferred overflow job's
    /// hold, and a starving job in a strictly higher priority band that has
    /// waited strictly longer than the holder is never blocked by a newer,
    /// lower-priority hold (`ReservedForOlderJob`).
    fn hold_against(
        &self,
        mi: usize,
        job: &QueuedJob,
        band: usize,
        waited_ms: u64,
        starving: bool,
    ) -> Option<&Hold> {
        let urgent = band == URGENT;
        let preferred = self.fleet.machines[mi].policy.prefers_workload(&job.spec);
        self.holds.get(&mi).filter(|hold| {
            if urgent && !hold.urgent {
                return false;
            }
            if preferred && !hold.preferred {
                return false;
            }
            if starving
                && !hold.urgent
                && !(hold.preferred && !preferred)
                && band > hold.band
                && waited_ms > hold.waited_ms
            {
                return false;
            }
            true
        })
    }

    /// Install a hold on machine `mi` (or its shared host group), restoring
    /// any superseded holder's explanation if it no longer holds any machine.
    fn place_hold(
        &mut self,
        mi: usize,
        job: &QueuedJob,
        band: usize,
        waited_ms: u64,
        base_reason: Arc<QueueReason>,
    ) {
        let urgent = band == URGENT;
        let host_group = &self.fleet.machine_idx[mi].host_group;
        let mut replaced: Vec<(JobId, Arc<QueueReason>)> = Vec::new();
        if host_group.is_empty() {
            let preferred = self.fleet.machines[mi].policy.prefers_workload(&job.spec);
            if let Some(prev) = self.holds.insert(
                mi,
                Hold {
                    job: job.id.clone(),
                    waited_ms,
                    band,
                    urgent,
                    preferred,
                    base_reason,
                },
            ) && prev.job != job.id
            {
                replaced.push((prev.job, prev.base_reason));
            }
            self.bump_machine_version(mi);
        } else {
            for &index in host_group {
                let preferred = self.fleet.machines[index]
                    .policy
                    .prefers_workload(&job.spec);
                if let Some(prev) = self.holds.insert(
                    index,
                    Hold {
                        job: job.id.clone(),
                        waited_ms,
                        band,
                        urgent,
                        preferred,
                        base_reason: Arc::clone(&base_reason),
                    },
                ) && prev.job != job.id
                {
                    replaced.push((prev.job, prev.base_reason));
                }
                self.bump_machine_version(index);
            }
        }
        for (prev_job, prev_base) in replaced {
            if !self.holds.values().any(|h| h.job == prev_job) {
                self.out.reasons.insert(prev_job, prev_base);
            }
        }
    }

    /// Returns `true` if the job was offered (mutating project/session/band loads).
    fn consider(&mut self, idx: usize, band: usize, pi: usize, si: usize, starving: bool) -> bool {
        let job = self.jobs[idx];
        if let Some(reason) = self.gate(job, pi) {
            self.out.reasons.insert(job.id.clone(), Arc::new(reason));
            return false;
        }

        let fleet = self.fleet;
        let machine_count = fleet.machines.len();
        let urgent = band == URGENT;
        let waited_ms = self.waited_ms(idx);
        let shape_id = self.job_shapes[idx];

        let cacheable_shape = (!starving
            && job.recently_rejected_by.is_empty()
            && job.history.timed_out_on.is_empty())
        .then_some((shape_id, urgent));
        let shape_ver = if cacheable_shape.is_some() {
            self.shape_version(shape_id)
        } else {
            0
        };
        if let Some(cache_key) = cacheable_shape
            && let Some((cached_ver, cached)) = self.reason_cache.get(&cache_key)
            && *cached_ver == shape_ver
        {
            self.out.reasons.insert(job.id.clone(), Arc::clone(cached));
            return false;
        }

        // Fast zero-allocation pass: inspect only machines passing shape-level standing checks.
        let mut saw_open_withheld = false;
        let mut best: Option<(MachineRankKey, usize)> = None;
        if !urgent && !job.service_ms.is_empty() {
            self.open_scratch.clear();
            let mut any_open_measured = false;
            for &mi in &self.shapes[shape_id].standing_ok {
                if self
                    .hold_against(mi, job, band, waited_ms, starving)
                    .is_none()
                    && fleet.can_accept_now_dynamic(job, mi, &self.loads[mi])
                {
                    if self.is_withheld_for_preferred(job, mi) {
                        saw_open_withheld = true;
                        continue;
                    }
                    self.open_scratch.push(mi);
                    if job.service_ms.contains_key(&fleet.machines[mi].id) {
                        any_open_measured = true;
                    }
                }
            }
            let fallback_ms = if !any_open_measured {
                None
            } else {
                let mut all_times: Vec<u64> = job.service_ms.values().copied().collect();
                all_times.sort_unstable();
                let mid = all_times.len() / 2;
                let median = if all_times.len() % 2 == 1 {
                    all_times[mid]
                } else {
                    all_times[mid - 1].midpoint(all_times[mid])
                };
                Some(median)
            };
            for &mi in &self.open_scratch {
                let svc = fallback_ms.map(|med| {
                    job.service_ms
                        .get(&fleet.machines[mi].id)
                        .copied()
                        .unwrap_or(med)
                });
                let key = self.machine_rank_key(shape_id, job, mi, urgent, svc);
                if best.as_ref().is_none_or(|(b, _)| key < *b) {
                    best = Some((key, mi));
                }
            }
        } else {
            for &mi in &self.shapes[shape_id].standing_ok {
                if self
                    .hold_against(mi, job, band, waited_ms, starving)
                    .is_some()
                {
                    continue;
                }
                if fleet.can_accept_now_dynamic(job, mi, &self.loads[mi]) {
                    if self.is_withheld_for_preferred(job, mi) {
                        saw_open_withheld = true;
                        continue;
                    }
                    let key = self.machine_rank_key(shape_id, job, mi, urgent, None);
                    if best.as_ref().is_none_or(|(b, _)| key < *b) {
                        best = Some((key, mi));
                    }
                }
            }
        }

        if let Some((_, mi)) = best {
            self.offer(idx, band, pi, si, mi);
            return true;
        }

        if self.deferring_phase && saw_open_withheld {
            if starving {
                self.deferred_starving.push(idx);
            } else {
                self.deferred_fresh.push(idx);
            }
            return false;
        }

        // Lazily populate immutable shape-level standing blockers once per shape.
        if self.shapes[shape_id].standing_blockers.is_none() {
            let mut cached_standing = Vec::with_capacity(machine_count);
            for mi in 0..machine_count {
                if !fleet.machines[mi].admitting && !fleet.machine_idx[mi].host_group.is_empty() {
                    cached_standing.push(None);
                } else {
                    cached_standing.push(fleet.shape_standing_blocker_mi(
                        job,
                        mi,
                        Some(&self.loads[mi]),
                    ));
                }
            }
            self.shapes[shape_id].standing_blockers = Some(cached_standing);
        }

        // Slow path: job cannot be placed right now; build exact per-machine blockers.
        let mut blockers = Vec::with_capacity(machine_count);
        let mut holdable = Vec::new();
        let mut saw_holdable_withheld = false;
        let mut possible: BTreeSet<&MachineId> = BTreeSet::new();
        let mut kept_free: BTreeSet<&MachineId> = BTreeSet::new();
        let has_job_standing =
            !job.recently_rejected_by.is_empty() || !job.history.timed_out_on.is_empty();

        for (mi, machine) in fleet.machines.iter().enumerate() {
            let m_label = &fleet.machine_idx[mi].label;
            let shape_blocker =
                if !machine.admitting && !fleet.machine_idx[mi].host_group.is_empty() {
                    fleet.shape_standing_blocker_mi(job, mi, Some(&self.loads[mi]))
                } else {
                    self.shapes[shape_id]
                        .standing_blockers
                        .as_ref()
                        .and_then(|v| v[mi].clone())
                };
            if let Some(found) = shape_blocker {
                blockers.push(found);
            } else if has_job_standing && let Some(found) = fleet.job_only_standing_blocker(job, mi)
            {
                blockers.push(found);
            } else if let Some(found) = load_blocker_labeled(job, machine, m_label, &self.loads[mi])
            {
                if self.will_have_room(job, mi) {
                    possible.insert(machine.host());
                    if self
                        .hold_against(mi, job, band, waited_ms, starving)
                        .is_some()
                    {
                        kept_free.insert(machine.host());
                    } else if self.is_withheld_for_preferred(job, mi) {
                        saw_holdable_withheld = true;
                    } else {
                        holdable.push(mi);
                    }
                }
                blockers.push(found);
            } else if let Some(hold) = self.hold_against(mi, job, band, waited_ms, starving) {
                possible.insert(machine.host());
                kept_free.insert(machine.host());
                blockers.push(held_back_blocker_labeled(
                    m_label,
                    format!(
                        "kept free for job {}, which has waited {} and still does not fit; \
                         nothing else is placed here until it does",
                        hold.job,
                        units::duration_ms(hold.waited_ms)
                    ),
                ));
            } else if self.is_withheld_for_preferred(job, mi) {
                possible.insert(machine.host());
                blockers.push(preferred_workload_blocker_labeled(
                    m_label,
                    format!(
                        "held for higher-priority preferred workloads on {m_label} ({})",
                        machine.policy.preference_summary()
                    ),
                ));
            }
        }

        if self.deferring_phase && starving && holdable.is_empty() && saw_holdable_withheld {
            self.deferred_starving.push(idx);
            return false;
        }

        let mut reason = summarize(blockers);
        let may_hold = starving
            && (self.longest_waiting == Some(idx)
                || kept_free.len() < (possible.len() / HOLD_SHARE).max(1));
        if may_hold && let Some(mi) = self.machine_to_hold(job, &holdable) {
            let base_reason = Arc::new(reason.clone());
            reason.message.push_str(&format!(
                "; this job has waited {}, so {} takes no other work until it fits",
                units::duration_ms(waited_ms),
                fleet.machine_idx[mi].label
            ));
            self.place_hold(mi, job, band, waited_ms, base_reason);
            self.out.reasons.insert(job.id.clone(), Arc::new(reason));
        } else {
            let shared = Arc::new(reason);
            if let Some(cache_key) = cacheable_shape {
                self.reason_cache
                    .insert(cache_key, (shape_ver, Arc::clone(&shared)));
            }
            self.out.reasons.insert(job.id.clone(), shared);
        }
        false
    }

    fn offer(&mut self, idx: usize, band: usize, pi: usize, si: usize, mi: usize) {
        let job = self.jobs[idx];
        let machine = self.fleet.machines[mi];
        let peak = &job.spec.envelope.peak;

        let load = &mut self.loads[mi];
        let mut capacity = load.capacity.clone();
        if load.held_attempts == 0
            && let Some(idle_mem) = load.idle_entry_memory_ceiling
            && peak.memory_bytes > capacity.memory_bytes
        {
            // Atomically permits this single idle-entry offer in the ledger
            // while enforcing exact fit so `held == 0` still holds inside the tx.
            capacity.memory_bytes = peak.memory_bytes.min(idle_mem);
        }
        load.reserved.add_assign_saturating(peak);
        load.held_attempts = load.held_attempts.saturating_add(1);
        let has_physical = load.physical.is_some();
        if !has_physical {
            load.recompute_metrics();
            self.bump_machine_version(mi);
        } else {
            let group = &self.fleet.machine_idx[mi].host_group;
            for &member_idx in group {
                let member = self.fleet.machines[member_idx];
                let sibling = &mut self.loads[member_idx];
                if let Some(p) = &mut sibling.physical {
                    p.reserved.cpu_milli = p.reserved.cpu_milli.saturating_add(peak.cpu_milli);
                    for (name, count) in &peak.tokens {
                        if let Some(slot) = p.reserved.tokens.get_mut(name) {
                            *slot += *count;
                        } else {
                            p.reserved.tokens.insert(name.clone(), *count);
                        }
                    }
                    if !p.cross_os_guest && member.platform.os == machine.platform.os {
                        p.reserved.memory_bytes =
                            p.reserved.memory_bytes.saturating_add(peak.memory_bytes);
                        p.reserved.disk_bytes =
                            p.reserved.disk_bytes.saturating_add(peak.disk_bytes);
                    }
                    p.all_memory_reserved = p.all_memory_reserved.saturating_add(peak.memory_bytes);
                    p.attempts = p.attempts.saturating_add(1);
                }
                sibling.recompute_metrics();
                self.bump_machine_version(member_idx);
            }
        }
        let proj = &mut self.projects[pi];
        if proj.state.is_some() {
            proj.reserved.add_assign_saturating(peak);
            proj.dominant_share = self.fleet.totals.dominant_share(&proj.reserved);
            proj.held_attempts = proj.held_attempts.saturating_add(1);
            if job.spec.environment.is_some() {
                proj.environments = proj.environments.saturating_add(1);
            }
            proj.version += 1;
        }

        self.band_reserved[band].add_assign_saturating(peak);
        self.band_share[band] = self.fleet.totals.dominant_share(&self.band_reserved[band]);
        self.band_attempts[band] += 1;
        self.session_attempts[si] += 1;
        self.session_versions[si] += 1;

        if let Some(only) = self.shapes[self.job_shapes[idx]].sole_machine {
            self.waiting_only_here[only] = self.waiting_only_here[only].saturating_sub(1);
        }

        self.offered[idx] = true;
        if !self.deferring_phase {
            self.refresh_preferred_protection();
        }

        self.out.offers.push(PlannedOffer {
            job_id: job.id.clone(),
            machine_id: machine.id.clone(),
            reservation: peak.clone(),
            capacity,
            max_concurrent: machine.policy.max_concurrent_attempts,
        });
    }

    fn will_have_room(&self, job: &QueuedJob, mi: usize) -> bool {
        will_have_room_for(job, self.fleet.machines[mi], &self.loads[mi])
    }

    /// Among machines the job is only waiting for room on, the one it would
    /// fit soonest: the smallest part of the request still missing, then
    /// fewest attempts to wait for, then the lowest id.
    ///
    /// All of `holdable` will have room for it in the end
    /// ([`Self::will_have_room`]).
    fn machine_to_hold(&self, job: &QueuedJob, holdable: &[usize]) -> Option<usize> {
        let peak = &job.spec.envelope.peak;
        holdable.iter().copied().min_by_key(|&mi| {
            let load = &self.loads[mi];
            let own_missing = missing_fraction_sub(peak, &load.capacity, &load.reserved);
            let missing = match &load.physical {
                Some(p) => own_missing.max(missing_fraction_sub(peak, &p.capacity, &p.reserved)),
                None => own_missing,
            };
            (missing, load.held_attempts, mi)
        })
    }
}

fn will_have_room_for(job: &QueuedJob, machine: &MachineState, load: &MachineLoad) -> bool {
    let peak = &job.spec.envelope.peak;
    let cap_storage;
    let cap = if machine.staying.memory_bytes == 0
        && let Some(idle_mem) = load.idle_entry_memory_ceiling
        && idle_mem > load.capacity.memory_bytes
    {
        let mut c = load.capacity.clone();
        c.memory_bytes = idle_mem;
        cap_storage = c;
        &cap_storage
    } else {
        &load.capacity
    };
    peak.fits_within_sub(cap, &machine.staying)
        && load.physical.as_ref().is_none_or(|p| {
            let p_cap_storage;
            let p_cap = if p.all_memory_staying == 0
                && !p.cross_os_guest
                && p.host_allow_idle_entry
                && p.host_memory_ceiling > p.capacity.memory_bytes
            {
                let mut c = p.capacity.clone();
                c.memory_bytes = p.host_memory_ceiling;
                p_cap_storage = c;
                &p_cap_storage
            } else {
                &p.capacity
            };
            peak.fits_within_sub_shared(p_cap, &p.staying, !p.cross_os_guest)
                && peak.memory_bytes <= p.host_memory_ceiling.saturating_sub(p.all_memory_staying)
        })
}

/// The largest part of the request, in parts per million of that dimension,
/// that `capacity - reserved` does not yet cover. Allocation-free.
fn missing_fraction_sub(
    peak: &ResourceVector,
    capacity: &ResourceVector,
    reserved: &ResourceVector,
) -> u64 {
    let part = |wanted: u64, available: u64| -> u64 {
        if wanted == 0 {
            return 0;
        }
        let missing = wanted.saturating_sub(available);
        u64::try_from(u128::from(missing) * 1_000_000 / u128::from(wanted)).unwrap_or(u64::MAX)
    };
    let mut worst = part(
        peak.cpu_milli,
        capacity.cpu_milli.saturating_sub(reserved.cpu_milli),
    )
    .max(part(
        peak.memory_bytes,
        capacity.memory_bytes.saturating_sub(reserved.memory_bytes),
    ))
    .max(part(
        peak.disk_bytes,
        capacity.disk_bytes.saturating_sub(reserved.disk_bytes),
    ));
    for (name, wanted) in &peak.tokens {
        let free = capacity.token(name).saturating_sub(reserved.token(name));
        worst = worst.max(part(*wanted, free));
    }
    worst
}

#[cfg(test)]
fn missing_fraction(peak: &ResourceVector, free: &ResourceVector) -> u64 {
    missing_fraction_sub(peak, free, &ResourceVector::ZERO)
}

/// Job-level blockers. `project` is the job's project with its current
/// held attempts and environments, or `None` when the state has no such
/// project.
pub(crate) fn job_gate(
    job: &QueuedJob,
    project: Option<(&ProjectState, u32, u32)>,
) -> Option<QueueReason> {
    if job.has_unresolved_attempt {
        return Some(QueueReason::new(
            Code::PreviousAttemptUnresolved,
            "an earlier attempt of this job is not resolved yet; a job has at most one live \
             or unresolved attempt",
        ));
    }
    let Some((project, held_attempts, environments)) = project else {
        return Some(QueueReason::new(
            Code::ProjectNotAllowed,
            format!(
                "project {} is not known to the scheduler, so its policy cannot be checked",
                job.project
            ),
        ));
    };
    if let Some(max) = project.policy.max_concurrent_attempts
        && held_attempts >= max
    {
        return Some(QueueReason::new(
            Code::ProjectConcurrencyLimit,
            format!(
                "project `{}` runs {held_attempts} of at most {max} concurrent attempts",
                project.name
            ),
        ));
    }
    if job.spec.environment.is_some()
        && let Some(max) = project.policy.max_environments
        && environments >= max
    {
        return Some(QueueReason::new(
            Code::EnvironmentQuota,
            format!(
                "project `{}` keeps {environments} of at most {max} environments, and this \
                 job would start another",
                project.name
            ),
        ));
    }
    None
}

/// How close a temporary blocker is to clearing by itself; lower is closer.
fn rank(code: Code) -> u8 {
    match code {
        Code::ReservedForOlderJob => 0,
        Code::WaitingForCapacity => 1,
        Code::MachineConcurrencyLimit => 2,
        Code::MissingCapability => 3,
        Code::OfferRejected => 4,
        Code::ForegroundProtection => 5,
        Code::ExternalReservation => 6,
        Code::Overheated => 7,
        Code::MemoryPressure => 8,
        Code::DiskLow => 9,
        Code::OnBattery => 10,
        Code::MachinePaused => 11,
        Code::MachineUpgrading => 12,
        Code::MachineDraining => 13,
        Code::CleanupPending => 14,
        Code::Quarantined => 15,
        Code::StaleTelemetry => 16,
        Code::MachineUnreachable => 17,
        _ => 18,
    }
}

/// Turn one blocker per machine into the job's reason.
///
/// When no machine could ever run the job the reason is
/// `NoCompatibleMachine`. Otherwise it is the temporary blocker closest to
/// clearing, taken from the first machine (in id order) that has it. When
/// that machine is the only one the submission allows, the reason says so,
/// so a pinned job does not look like a fleet that cannot spread work.
pub(crate) fn summarize(blockers: Vec<MachineBlocker>) -> QueueReason {
    const LISTED: usize = 6;
    let mut temp_count = 0usize;
    let mut best_temp: Option<(u8, usize)> = None;
    for (i, b) in blockers.iter().enumerate() {
        if !b.permanent {
            temp_count += 1;
            let r = rank(b.code);
            if best_temp.is_none_or(|(br, _)| r < br) {
                best_temp = Some((r, i));
            }
        }
    }
    let (code, message) = match best_temp {
        Some((_, first_idx)) => {
            let first = &blockers[first_idx];
            let mut message = format!("{}: {}", first.machine, first.message);
            let others = temp_count - 1;
            if others == 1 {
                message.push_str("; 1 other compatible machine cannot take it right now either");
            } else if others > 1 {
                message.push_str(&format!(
                    "; {others} other compatible machines cannot take it right now either"
                ));
            } else if let Some(pin) = blockers
                .iter()
                .find(|b| b.code == Code::PlacementConstraint)
            {
                message.push_str(&format!("; no other machine may take it: {}", pin.message));
            }
            (first.code, message)
        }
        None if blockers.is_empty() => (
            Code::NoCompatibleMachine,
            "no machines are enrolled in this fleet".to_string(),
        ),
        None => {
            // Machines that fail for the same reason are named together, so
            // a requirement no machine meets reads once, not once per machine.
            let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
            for b in &blockers {
                match groups.iter_mut().find(|(message, _)| *message == b.message) {
                    Some((_, machines)) => machines.push(&b.machine),
                    None => groups.push((&b.message, vec![&b.machine])),
                }
            }
            let mut listed: Vec<String> = groups
                .iter()
                .take(LISTED)
                .map(|(message, machines)| format!("{}: {message}", machines.join(", ")))
                .collect();
            if groups.len() > LISTED {
                let more: usize = groups[LISTED..].iter().map(|(_, m)| m.len()).sum();
                listed.push(format!("and {more} more"));
            }
            let count = blockers.len();
            let noun = if count == 1 { "machine" } else { "machines" };
            (
                Code::NoCompatibleMachine,
                format!(
                    "none of the {count} enrolled {noun} can run this job as specified: {}",
                    listed.join("; ")
                ),
            )
        }
    };
    QueueReason {
        code,
        message,
        blockers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocker(machine: &str, code: Code, permanent: bool) -> MachineBlocker {
        MachineBlocker {
            machine: machine.to_string(),
            code,
            message: format!("{code:?}"),
            permanent,
        }
    }

    #[test]
    fn an_empty_fleet_has_no_compatible_machine() {
        let reason = summarize(Vec::new());
        assert_eq!(reason.code, Code::NoCompatibleMachine);
        assert!(reason.message.contains("no machines are enrolled"));
    }

    #[test]
    fn only_permanent_blockers_mean_no_compatible_machine() {
        let reason = summarize(vec![
            blocker("a", Code::WrongPlatform, true),
            blocker("b", Code::MachineTooSmall, true),
        ]);
        assert_eq!(reason.code, Code::NoCompatibleMachine);
        assert!(reason.message.contains("none of the 2 enrolled machines"));
        assert!(reason.message.contains("a: WrongPlatform"));
        assert!(reason.message.contains("b: MachineTooSmall"));
        assert_eq!(reason.blockers.len(), 2);
    }

    #[test]
    fn long_lists_are_shortened_in_the_message_but_not_in_the_blockers() {
        let blockers: Vec<MachineBlocker> = (0..8)
            .map(|i| MachineBlocker {
                message: format!("reason {i}"),
                ..blocker(&format!("m{i}"), Code::WrongPlatform, true)
            })
            .collect();
        let reason = summarize(blockers);
        assert!(reason.message.contains("m5: reason 5"));
        assert!(reason.message.contains("and 2 more"));
        assert!(!reason.message.contains("m6:"));
        assert_eq!(reason.blockers.len(), 8);
    }

    #[test]
    fn machines_blocked_for_the_same_reason_are_named_together() {
        let missing = |machine: &str| MachineBlocker {
            message: "no machine in this fleet reports a capability named `python4`".into(),
            ..blocker(machine, Code::MissingCapability, true)
        };
        let reason = summarize(vec![
            missing("a"),
            blocker("b", Code::WrongPlatform, true),
            missing("c"),
        ]);
        assert_eq!(reason.code, Code::NoCompatibleMachine);
        assert_eq!(
            reason.message,
            "none of the 3 enrolled machines can run this job as specified: a, c: no machine \
             in this fleet reports a capability named `python4`; b: WrongPlatform"
        );
        assert_eq!(reason.blockers.len(), 3);
    }

    #[test]
    fn a_job_pinned_to_one_busy_machine_says_it_is_pinned() {
        let mut pin = blocker("b", Code::PlacementConstraint, true);
        pin.message = "the submission requires machine `a`".to_string();
        let reason = summarize(vec![
            blocker("a", Code::WaitingForCapacity, false),
            pin,
            blocker("c", Code::WrongPlatform, true),
        ]);
        assert_eq!(reason.code, Code::WaitingForCapacity);
        assert_eq!(
            reason.message,
            "a: WaitingForCapacity; no other machine may take it: the submission requires \
             machine `a`"
        );
    }

    #[test]
    fn the_temporary_blocker_closest_to_clearing_wins() {
        let reason = summarize(vec![
            blocker("a", Code::WrongPlatform, true),
            blocker("b", Code::MachineUnreachable, false),
            blocker("c", Code::WaitingForCapacity, false),
            blocker("d", Code::MachinePaused, false),
        ]);
        assert_eq!(reason.code, Code::WaitingForCapacity);
        assert!(reason.message.starts_with("c: WaitingForCapacity"));
        assert!(reason.message.contains("2 other compatible machines"));
        assert_eq!(reason.blockers.len(), 4);
    }

    #[test]
    fn missing_fraction_reports_the_worst_dimension() {
        let peak = ResourceVector::new(4000, 100, 0).with_token("gpu", 2);
        assert_eq!(
            missing_fraction(
                &peak,
                &ResourceVector::new(4000, 100, 0).with_token("gpu", 2)
            ),
            0
        );
        assert_eq!(
            missing_fraction(
                &peak,
                &ResourceVector::new(4000, 75, 0).with_token("gpu", 2)
            ),
            250_000
        );
        assert_eq!(
            missing_fraction(&peak, &ResourceVector::new(4000, 75, 0)),
            1_000_000
        );
    }
}
