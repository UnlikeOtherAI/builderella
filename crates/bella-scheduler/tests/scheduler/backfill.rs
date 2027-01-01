//! Rule 4: backfill past a large job, bounded by the starvation threshold.

use crate::support::*;
use bella_core::UnixMillis;
use bella_core::job::{JobSpec, Priority, QueueReasonCode as Code};
use bella_core::platform::PlacementChoice;
use bella_core::resources::ResourceVector;
use bella_scheduler::{
    HeldAttempt, MachineState, OfferSetback, ProjectState, QueuedJob, Schedule, SchedulerConfig,
    schedule,
};
use std::collections::BTreeSet;

const TICK_MS: u64 = 1_000;

fn starving_after(threshold_ms: u64) -> SchedulerConfig {
    SchedulerConfig {
        aging_after_ms: u64::MAX,
        starvation_threshold_ms: threshold_ms,
        ..SchedulerConfig::default()
    }
}

#[test]
fn a_small_job_passes_an_older_large_one_that_does_not_fit() {
    let p = project("app");
    let mut box_ = machine("box", 16, 16);
    box_.reserved = vector(1, 8);
    box_.held_attempts = 1;
    let large = job("large", &p, 60_000, spec(1, 12));
    let small = job("small", &p, 1_000, spec(1, 4));
    let state = fleet(
        vec![box_.clone()],
        vec![p],
        vec![large.clone(), small.clone()],
    );

    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &small), box_.id);
    let reason = reason_for(&plan, &large);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert!(
        !reason.message.contains("takes no other work"),
        "below the threshold nothing is held back: {}",
        reason.message
    );
}

/// What the stream simulation observed.
struct Outcome {
    /// Tick at which the large job started, if it did.
    large_started: Option<u64>,
    /// Ticks at which at least one small job started.
    small_start_ticks: Vec<u64>,
    /// Ticks at which a waiting small job was told `ReservedForOlderJob`.
    held_back_ticks: Vec<u64>,
    /// The large job's reason on the first tick it was held for.
    large_reason_when_held: Option<String>,
}

/// One 16 GiB machine and a steady stream of 4 GiB jobs, one arriving and
/// one finishing every tick, so at most 4 GiB is ever free. A 12 GiB job
/// arrives at tick 4, once the machine is full.
fn stream(threshold_ms: u64, same_project: bool, ticks: u64) -> Outcome {
    let stream_project = project("stream");
    let large_project = if same_project {
        stream_project.clone()
    } else {
        project("large")
    };
    let mut base = fleet(
        vec![machine("box", 16, 16)],
        vec![stream_project.clone(), project("large")],
        Vec::new(),
    );
    base.config = starving_after(threshold_ms);
    let mut sim = Sim::new(base, TICK_MS);
    let large = job("large", &large_project, 0, spec(1, 12));

    let mut outcome = Outcome {
        large_started: None,
        small_start_ticks: Vec::new(),
        held_back_ticks: Vec::new(),
        large_reason_when_held: None,
    };
    for tick in 0..ticks {
        sim.submit(job(
            &format!("small-{tick}"),
            &stream_project,
            0,
            spec(1, 4),
        ));
        if tick == 4 {
            sim.submit(large.clone());
        }
        let plan = sim.step(|_| 4);

        if plan.offers.iter().any(|offer| offer.job_id != large.id) {
            outcome.small_start_ticks.push(tick);
        }
        let held_back = plan
            .reasons
            .iter()
            .any(|(id, reason)| *id != large.id && reason.code == Code::ReservedForOlderJob);
        if held_back {
            outcome.held_back_ticks.push(tick);
            if outcome.large_reason_when_held.is_none() {
                outcome.large_reason_when_held = plan
                    .reasons
                    .get(&large.id)
                    .map(|reason| reason.message.clone());
            }
        }
    }
    outcome.large_started = sim.start_tick(&large);
    outcome
}

/// A large job behind an endless stream of small ones starts within a
/// bounded number of ticks once it has waited past the threshold.
#[test]
fn a10_a_large_job_starts_despite_a_stream_of_small_ones() {
    for same_project in [false, true] {
        // The large job arrives at tick 4 and has waited 5 s at tick 9.
        let outcome = stream(5 * TICK_MS, same_project, 30);

        // Until then small jobs keep passing it, one per tick.
        for tick in 4..9 {
            assert!(
                outcome.small_start_ticks.contains(&tick),
                "same_project={same_project}: a small job backfills at tick {tick}"
            );
        }
        // From tick 9 the machine takes nothing else, and three running
        // jobs drain by tick 11, when the whole 12 GiB is free.
        assert_eq!(
            outcome.held_back_ticks,
            vec![9, 10],
            "same_project={same_project}"
        );
        assert_eq!(
            outcome.large_started,
            Some(11),
            "same_project={same_project}"
        );
        let message = outcome
            .large_reason_when_held
            .expect("the large job was waiting");
        assert!(
            message.contains("needs 12 GiB memory; 4 GiB free")
                && message.contains("box takes no other work until it fits"),
            "{message}"
        );
        // Afterwards the stream resumes.
        assert!(
            outcome.small_start_ticks.iter().any(|tick| *tick > 11),
            "same_project={same_project}: small jobs run again once the large one started"
        );
    }
}

/// The control for the test above: with the rule switched off, the same
/// stream keeps the large job waiting for the whole run.
#[test]
fn a10_without_the_threshold_the_stream_starves_the_large_job() {
    let outcome = stream(u64::MAX, false, 60);
    assert_eq!(outcome.large_started, None);
    assert!(outcome.held_back_ticks.is_empty());
    assert!(outcome.small_start_ticks.len() >= 55);
}

#[test]
fn the_machine_where_the_job_fits_soonest_is_the_one_kept_free() {
    let p = project("app");
    let mut alpha = machine("alpha", 16, 16);
    alpha.reserved = vector(3, 12);
    alpha.held_attempts = 3;
    let mut beta = machine("beta", 16, 16);
    beta.reserved = vector(1, 6);
    beta.held_attempts = 1;

    // Needs 12 GiB: 8 GiB short on alpha, 2 GiB short on beta.
    let large = job("large", &p, 900_000, spec(1, 12));
    let small = job("small", &p, 1_000, spec(1, 4));
    let medium = job("medium", &p, 500, spec(1, 6));
    let mut state = fleet(
        vec![alpha.clone(), beta.clone()],
        vec![p],
        vec![large.clone(), small.clone(), medium.clone()],
    );
    state.config = starving_after(600_000);
    let plan = schedule(&state);

    let waiting = reason_for(&plan, &large);
    assert_eq!(waiting.code, Code::WaitingForCapacity);
    assert!(
        waiting
            .message
            .contains("this job has waited 15 min, so beta takes no other work"),
        "{}",
        waiting.message
    );

    // The small job fits both machines and beta has more room, but beta is
    // kept free, so it goes to alpha.
    assert_eq!(offered_machine(&plan, &small), alpha.id);

    // The medium job fits only beta, and is told why it may not go there.
    let held_back = reason_for(&plan, &medium);
    assert_eq!(held_back.code, Code::ReservedForOlderJob);
    let on_beta = blocker_on(held_back, "beta");
    assert_eq!(on_beta.code, Code::ReservedForOlderJob);
    assert!(!on_beta.permanent);
    assert!(
        on_beta.message.contains(large.id.as_str()),
        "{}",
        on_beta.message
    );
    assert!(
        on_beta.message.contains("has waited 15 min"),
        "{}",
        on_beta.message
    );
    assert_eq!(
        blocker_on(held_back, "alpha").code,
        Code::WaitingForCapacity
    );

    // Without the threshold both fit somewhere and are offered.
    state.config = patient();
    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &small), beta.id);
    assert_eq!(offered_machine(&plan, &medium), beta.id);
}

/// `count` machines with 8 GiB of 16 GiB in use.
fn half_full(count: usize) -> Vec<MachineState> {
    (0..count)
        .map(|index| {
            let mut state = machine(&format!("box-{index}"), 16, 16);
            state.reserved = vector(1, 8);
            state.held_attempts = 1;
            state
        })
        .collect()
}

/// Jobs that need 12 GiB, the first one waiting longest, all past 10 min.
fn overdue(p: &ProjectState, count: u64) -> Vec<QueuedJob> {
    (0..count)
        .map(|index| job(&format!("large-{index}"), p, 900_000 - index, spec(1, 12)))
        .collect()
}

/// The jobs a machine is kept free for.
fn holders<'a>(plan: &Schedule, jobs: &'a [QueuedJob]) -> Vec<&'a QueuedJob> {
    jobs.iter()
        .filter(|job| {
            reason_for(plan, job)
                .message
                .contains("takes no other work")
        })
        .collect()
}

#[test]
fn a_fleet_that_is_behind_keeps_only_a_third_of_its_machines_free() {
    let p = project("app");
    let large = overdue(&p, 6);
    let small: Vec<QueuedJob> = (0..6)
        .map(|index| job(&format!("small-{index}"), &p, 1_000 - index, spec(1, 6)))
        .collect();
    let mut queue = large.clone();
    queue.extend(small.iter().cloned());
    let mut state = fleet(half_full(6), vec![p], queue);
    state.config = starving_after(600_000);
    let plan = schedule(&state);

    // Two different machines are kept free, and the other four go on.
    let held: BTreeSet<String> = holders(&plan, &large)
        .iter()
        .map(|job| {
            let message = &reason_for(&plan, job).message;
            let (before, _) = message.split_once(" takes no other work").unwrap();
            before.rsplit(' ').next().unwrap().to_owned()
        })
        .collect();
    assert_eq!(held.len(), 2, "{held:?}");
    assert_eq!(plan.offers.len(), 4);
    let started = small
        .iter()
        .filter(|job| offer_for(&plan, job).is_some())
        .count();
    assert_eq!(started, 4);
}

#[test]
fn a10_the_job_that_has_waited_longest_always_gets_a_machine() {
    let p = project("app");
    let urgent_project = {
        let mut other = project("other");
        other.policy.allow_urgent = true;
        other
    };
    // Considered first because of its band, and it claims the one machine
    // the ration allows on a fleet of two.
    let newer = {
        let mut s = spec(1, 12);
        s.priority = Priority::Urgent;
        job("newer", &urgent_project, 700_000, s)
    };
    let oldest = job("oldest", &p, 900_000, spec(1, 12));
    let third = job("third", &p, 800_000, spec(1, 12));
    let jobs = vec![oldest.clone(), third, newer.clone()];
    let mut state = fleet(half_full(2), vec![p, urgent_project], jobs.clone());
    state.config = starving_after(600_000);
    let plan = schedule(&state);

    assert!(plan.offers.is_empty());
    let names: Vec<&str> = holders(&plan, &jobs)
        .iter()
        .map(|job| job.id.as_str())
        .collect();
    assert_eq!(names, vec![oldest.id.as_str(), newer.id.as_str()]);
}

#[test]
fn urgent_work_passes_an_overdue_job_that_is_not_urgent() {
    let p = project("app");
    let releases = {
        let mut other = project("releases");
        other.policy.allow_urgent = true;
        other
    };
    let with = |mut s: JobSpec, priority: Priority| {
        s.priority = priority;
        s
    };
    let overdue = job("overdue", &p, 900_000, spec(1, 12));
    let small = job("small", &p, 2_000, spec(1, 2));
    let urgent = job(
        "urgent",
        &releases,
        1_000,
        with(spec(1, 2), Priority::Urgent),
    );
    let plan_for = |overdue: &QueuedJob| {
        let queue = vec![overdue.clone(), small.clone(), urgent.clone()];
        let mut state = fleet(half_full(1), vec![p.clone(), releases.clone()], queue);
        state.config = starving_after(600_000);
        schedule(&state)
    };

    let plan = plan_for(&overdue);
    assert_eq!(plan.offers.len(), 1);
    assert!(offer_for(&plan, &urgent).is_some());
    assert_eq!(
        reason_for(&plan, &small).code,
        Code::ReservedForOlderJob,
        "{}",
        reason_for(&plan, &small).message
    );

    // Urgent work that is overdue itself keeps its machine from both.
    let release = job(
        "release",
        &releases,
        900_000,
        with(spec(1, 12), Priority::Urgent),
    );
    assert!(plan_for(&release).offers.is_empty());

    // Also if the other overdue job was considered first, because urgent
    // work holds something already.
    let queue = vec![overdue, release, small, urgent];
    let mut state = fleet(half_full(1), vec![p, releases.clone()], queue);
    state.config = starving_after(600_000);
    state.held = vec![HeldAttempt {
        project: releases.id.clone(),
        session: None,
        priority: Priority::Urgent,
        reserved: vector(1, 8),
    }];
    assert!(schedule(&state).offers.is_empty());
}

#[test]
fn a_job_without_a_machine_to_wait_for_leaves_the_exemption_to_the_next() {
    let p = project("app");
    let releases = {
        let mut other = project("releases");
        other.policy.allow_urgent = true;
        other
    };
    let mut machines = half_full(3);
    machines[0].staying = vector(1, 8);
    let stuck = {
        let mut s = spec(1, 12);
        s.placement = PlacementChoice::Machine {
            machine: machines[0].name.clone(),
        };
        job("stuck", &p, 950_000, s)
    };
    let oldest = job("oldest", &p, 900_000, spec(1, 12));
    // Considered first because of its band. It claims the one machine that
    // the ration allows on the two that will have room.
    let newer = {
        let mut s = spec(1, 12);
        s.priority = Priority::Urgent;
        job("newer", &releases, 700_000, s)
    };
    let jobs = vec![stuck, oldest.clone(), newer.clone()];
    let mut state = fleet(machines, vec![p, releases], jobs.clone());
    state.config = starving_after(600_000);
    let plan = schedule(&state);

    let names: Vec<&str> = holders(&plan, &jobs)
        .iter()
        .map(|job| job.id.as_str())
        .collect();
    assert_eq!(names, vec![oldest.id.as_str(), newer.id.as_str()]);
}

#[test]
fn jobs_for_different_machines_do_not_share_one_ration() {
    let p = project("app");
    let machines = half_full(2);
    let pinned = |name: &str, index: usize, age: u64| {
        let mut s = spec(1, 12);
        s.placement = PlacementChoice::Machine {
            machine: machines[index].name.clone(),
        };
        job(name, &p, age, s)
    };
    let jobs = vec![pinned("first", 0, 900_000), pinned("second", 1, 800_000)];
    let mut state = fleet(machines.clone(), vec![p.clone()], jobs.clone());
    state.config = starving_after(600_000);
    let plan = schedule(&state);
    assert_eq!(holders(&plan, &jobs).len(), 2);
}

#[test]
fn a_job_past_the_threshold_that_fits_goes_before_fresh_work() {
    let mut p = project("app");
    p.policy.allow_urgent = true;
    let background = {
        let mut s = spec(1, 1);
        s.priority = Priority::Background;
        job("patient", &p, 900_000, s)
    };
    let urgent = {
        let mut s = spec(1, 1);
        s.priority = Priority::Urgent;
        job("urgent", &p, 1_000, s)
    };
    let mut state = fleet(
        vec![machine("box", 1, 1)],
        vec![p],
        vec![background.clone(), urgent.clone()],
    );

    state.config = starving_after(600_000);
    let plan = schedule(&state);
    assert!(offer_for(&plan, &background).is_some());
    assert_eq!(reason_for(&plan, &urgent).code, Code::WaitingForCapacity);

    state.config = patient();
    let plan = schedule(&state);
    assert!(offer_for(&plan, &urgent).is_some());
}

#[test]
fn a_machine_whose_budget_cannot_hold_the_job_is_not_kept_free() {
    let p = project("app");
    // The ceiling would hold 12 GiB, but the worker grants 8 GiB right now,
    // so draining this machine would not let the large job start.
    let mut squeezed = machine("workstation", 16, 16);
    squeezed.effective_budget = Some(ResourceVector::new(16_000, 8 * GIB, 500 * GIB));
    let large = job("large", &p, 900_000, spec(1, 12));
    let small = job("small", &p, 1_000, spec(1, 4));
    let mut state = fleet(
        vec![squeezed.clone()],
        vec![p],
        vec![large.clone(), small.clone()],
    );
    state.config = starving_after(600_000);

    let plan = schedule(&state);
    let waiting = reason_for(&plan, &large);
    assert_eq!(waiting.code, Code::WaitingForCapacity);
    assert!(
        !waiting.message.contains("takes no other work"),
        "{}",
        waiting.message
    );
    assert_eq!(offered_machine(&plan, &small), squeezed.id);

    // Once the budget is back the machine is kept free for it.
    squeezed.effective_budget = Some(squeezed.managed_ceiling.clone());
    squeezed.reserved = vector(1, 8);
    squeezed.held_attempts = 1;
    state.machines = vec![squeezed];
    let plan = schedule(&state);
    assert!(plan.offers.is_empty());
    assert_eq!(reason_for(&plan, &small).code, Code::ReservedForOlderJob);
}

#[test]
fn a_machine_is_only_kept_free_for_a_job_that_is_waiting_for_room_on_it() {
    let p = project("app");
    let box_ = machine("box", 16, 16);
    // The old job is not short of room: this machine declined it.
    let mut declined: QueuedJob = job("declined", &p, 900_000, spec(1, 12));
    declined.recently_rejected_by = vec![(
        box_.id.clone(),
        UnixMillis(NOW + 60_000),
        OfferSetback::Declined,
    )];
    let small = job("small", &p, 1_000, spec(1, 4));
    let mut state = fleet(
        vec![box_.clone()],
        vec![p],
        vec![declined.clone(), small.clone()],
    );
    state.config = starving_after(600_000);

    let plan = schedule(&state);
    assert_eq!(reason_for(&plan, &declined).code, Code::OfferRejected);
    assert_eq!(offered_machine(&plan, &small), box_.id);
}

/// Quarantined attempts and test servers do not end soon, so a machine is
/// never kept free for a job that only fits without them: the smaller job
/// behind it runs instead.
#[test]
fn no_machine_is_kept_free_for_a_job_that_needs_the_room_of_attempts_that_stay() {
    let p = project("app");
    let mut box_ = machine("box", 4, 8);
    box_.reserved = vector(2, 7);
    box_.staying = vector(2, 7);
    box_.held_attempts = 1;
    let starving = job("starving", &p, 3_600_000, spec(1, 4));
    let fix = job("fix", &p, 1_000, spec(1, 1));
    let mut state = fleet(
        vec![box_.clone()],
        vec![p],
        vec![starving.clone(), fix.clone()],
    );
    state.config = starving_after(600_000);
    let plan = schedule(&state);

    assert_eq!(offered_machine(&plan, &fix), box_.id);
    let waiting = reason_for(&plan, &starving);
    assert!(
        !waiting.message.contains("takes no other work"),
        "{}",
        waiting.message
    );
}

#[test]
fn a02_shared_host_budget_applies_to_offers_in_the_same_pass() {
    let p = project("app");
    let host = machine("host", 8, 16);
    let mut guest = machine("guest", 8, 16);
    guest.policy.physical_host = Some(host.id.clone());
    let mut state = fleet(
        vec![host, guest],
        vec![p.clone()],
        vec![job("one", &p, 0, spec(6, 1)), job("two", &p, 0, spec(6, 1))],
    );
    let plan = schedule(&state);
    assert_eq!(plan.offers.len(), 1);
    assert!(
        plan.reasons
            .values()
            .any(|r| r.message.contains("shared physical"))
    );
    state.machines[0].connected = false;
    assert!(schedule(&state).offers.is_empty());
}

#[test]
fn a09_predictions_only_rank_eligible_workers_with_comparable_history() {
    let p = project("app");
    let fast = machine("fast", 4, 8);
    let big = machine("big", 16, 64);
    let mut work = job("one", &p, 0, spec(1, 1));
    work.service_ms.insert(fast.id.clone(), 50);
    work.service_ms.insert(big.id.clone(), 200);
    let mut state = fleet(vec![fast.clone(), big.clone()], vec![p], vec![work.clone()]);
    assert_eq!(offered_machine(&schedule(&state), &work), fast.id);
    state.machines[0].admitting = false;
    assert_eq!(offered_machine(&schedule(&state), &work), big.id);
}

#[test]
fn newer_lower_band_hold_does_not_block_older_higher_band_starving_job() {
    let p = project("horselife");
    let other = project("nessie");
    let mut maxis = machine("maxis", 32, 75);
    maxis.reserved = vector(3, 54);
    maxis.held_attempts = 1;

    // Interactive band already holds fleet share elsewhere, so WFQ considers
    // the Normal band first even though the Interactive job has waited twice
    // as long and fits right now.
    let older_interactive = {
        let mut s = spec(4, 20);
        s.priority = Priority::Interactive;
        job("homes-tests", &p, 47 * 60_000, s)
    };
    let newer_normal_large = {
        let mut s = spec(4, 48);
        s.priority = Priority::Normal;
        job("hud-review", &p, 24 * 60_000, s)
    };
    let fresh_interactive = {
        let mut s = spec(3, 20);
        s.priority = Priority::Interactive;
        job("grain-tests", &p, 3 * 60_000, s)
    };

    let mut state = fleet(
        vec![maxis.clone()],
        vec![p.clone(), other.clone()],
        vec![
            older_interactive.clone(),
            newer_normal_large.clone(),
            fresh_interactive.clone(),
        ],
    );
    state.held = vec![HeldAttempt {
        project: other.id.clone(),
        session: None,
        priority: Priority::Interactive,
        reserved: vector(12, 48),
    }];
    state.config = starving_after(10 * 60_000);

    let plan = schedule(&state);
    assert_eq!(
        offered_machine(&plan, &older_interactive),
        maxis.id,
        "older starving interactive job that fits must not be blocked by a newer normal hold"
    );
    assert_eq!(
        reason_for(&plan, &newer_normal_large).code,
        Code::WaitingForCapacity
    );
    // Fresh interactive work arriving after the hold is still blocked once
    // room would otherwise fit.
    let mut only_fresh = fleet(
        vec![maxis.clone()],
        vec![p.clone(), other.clone()],
        vec![newer_normal_large.clone(), fresh_interactive.clone()],
    );
    only_fresh.held = state.held.clone();
    only_fresh.config = state.config.clone();
    let fresh_plan = schedule(&only_fresh);
    assert!(fresh_plan.offers.is_empty());
    assert_eq!(
        reason_for(&fresh_plan, &fresh_interactive).code,
        Code::ReservedForOlderJob
    );

    // If the starving interactive job is NEWER than the normal hold, the older
    // normal hold still protects the machine.
    let newer_interactive = {
        let mut s = spec(4, 20);
        s.priority = Priority::Interactive;
        job("newer-interactive", &p, 12 * 60_000, s)
    };
    let mut newer_state = fleet(
        vec![maxis.clone()],
        vec![p.clone(), other.clone()],
        vec![newer_normal_large.clone(), newer_interactive.clone()],
    );
    newer_state.held = state.held.clone();
    newer_state.config = state.config.clone();
    let newer_plan = schedule(&newer_state);
    assert!(newer_plan.offers.is_empty());
    assert_eq!(
        reason_for(&newer_plan, &newer_interactive).code,
        Code::ReservedForOlderJob
    );

    // When neither starving job fits yet, the older higher-band job supersedes
    // the newer lower-band job's hold so only one job claims the machine.
    let mut tight_maxis = maxis;
    tight_maxis.reserved = vector(3, 56);
    let mut tight_state = fleet(
        vec![tight_maxis],
        vec![p, other],
        vec![
            older_interactive.clone(),
            newer_normal_large.clone(),
            fresh_interactive.clone(),
        ],
    );
    tight_state.held = state.held;
    tight_state.config = state.config;
    let tight_plan = schedule(&tight_state);
    assert!(tight_plan.offers.is_empty());
    assert!(
        reason_for(&tight_plan, &older_interactive)
            .message
            .contains("takes no other work"),
        "{}",
        reason_for(&tight_plan, &older_interactive).message
    );
    assert!(
        !reason_for(&tight_plan, &newer_normal_large)
            .message
            .contains("takes no other work"),
        "superseded lower-band hold should not keep a stale claim: {}",
        reason_for(&tight_plan, &newer_normal_large).message
    );
}
