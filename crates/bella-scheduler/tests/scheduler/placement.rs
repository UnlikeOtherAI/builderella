//! Rules 5 and 6: which machine, and never the same capacity twice.

use crate::support::*;
use bella_core::UnixMillis;
use bella_core::job::{Priority, QueueReasonCode as Code};
use bella_core::machine::{MachinePolicy, MachineProfile};
use bella_core::platform::{CapabilityRequirement, Os, PlacementChoice, PlatformSelector};
use bella_scheduler::{MachineState, ProjectState, QueuedJob, schedule};

fn mac(name: &str, cpus: u64, memory_gib: u64) -> MachineState {
    let mut m = machine(name, cpus, memory_gib);
    m.platform = MAC;
    m.os_version = "15.1".to_string();
    m.capabilities = vec![capability("xcode", "16.2")];
    m
}

#[test]
fn a_preference_is_honoured_when_possible_and_dropped_when_not() {
    let p = project("app");
    let linux = machine("linux-box", 32, 128);
    let apple = mac("mac-box", 8, 32);
    let mut prefers_mac = spec(4, 8);
    prefers_mac.placement = PlacementChoice::Prefer {
        platform: PlatformSelector::os(Os::Macos),
    };
    let queued = job("build", &p, 0, prefers_mac);

    // The Linux machine has far more room; the preference still wins.
    let state = fleet(
        vec![linux.clone(), apple.clone()],
        vec![p.clone()],
        vec![queued.clone()],
    );
    assert_eq!(offered_machine(&schedule(&state), &queued), apple.id);

    // With the Mac full, the job falls back instead of waiting.
    let mut full = apple;
    full.reserved = vector(8, 32);
    let state = fleet(vec![linux.clone(), full], vec![p], vec![queued.clone()]);
    assert_eq!(offered_machine(&schedule(&state), &queued), linux.id);
}

#[test]
fn portable_work_stays_off_protected_workstations_when_it_can() {
    let p = project("app");
    let mut workstation = machine("workstation", 32, 128);
    workstation.policy = MachinePolicy::defaults_for(MachineProfile::ProtectedWorkstation);
    let builder = machine("builder", 8, 16);
    let queued = job("build", &p, 0, spec(4, 8));

    let state = fleet(
        vec![workstation.clone(), builder.clone()],
        vec![p.clone()],
        vec![queued.clone()],
    );
    assert_eq!(offered_machine(&schedule(&state), &queued), builder.id);

    // When the builder has no room the workstation is used.
    let mut busy = builder;
    busy.reserved = vector(6, 12);
    let state = fleet(
        vec![workstation.clone(), busy],
        vec![p],
        vec![queued.clone()],
    );
    assert_eq!(offered_machine(&schedule(&state), &queued), workstation.id);
}

/// A09: the urgent band spends its placement opportunity on available compute.
#[test]
fn a09_urgent_prefers_available_cpu_then_memory_and_respects_project_policy() {
    let mut p = project("app");
    let mut fast = machine("workstation", 32, 192);
    fast.policy = MachinePolicy::defaults_for(MachineProfile::ProtectedWorkstation);
    let builder = machine("dedicated", 8, 128);
    let mut release = spec(2, 4);
    release.priority = Priority::Urgent;
    let queued = job("release", &p, 0, release);
    let pick = |p: &ProjectState, fast: &MachineState| {
        let state = fleet(
            vec![fast.clone(), builder.clone()],
            vec![p.clone()],
            vec![queued.clone()],
        );
        offered_machine(&schedule(&state), &queued)
    };

    assert_eq!(pick(&p, &fast), builder.id);
    p.policy.allow_urgent = true;
    assert_eq!(pick(&p, &fast), fast.id);
    fast.reserved = vector(24, 0);
    assert_eq!(pick(&p, &fast), fast.id);
    fast.reserved = vector(24, 80);
    assert_eq!(pick(&p, &fast), builder.id);
    fast.reserved = vector(25, 0);
    assert_eq!(pick(&p, &fast), builder.id);
    fast.reserved = vector(0, 0);
    fast.admitting = false;
    assert_eq!(pick(&p, &fast), builder.id);
}

/// Portable work is not put on the only macOS machine while an Xcode job
/// that can run nowhere else is waiting.
#[test]
fn a_scarce_machine_is_kept_for_the_work_only_it_can_do() {
    let p = project("app");
    let apple = mac("mac-box", 32, 128);
    let linux = machine("linux-box", 8, 16);
    let portable = job("portable", &p, 60_000, spec(4, 8));
    let mut needs_xcode = spec(30, 100);
    needs_xcode.compatibility.requires = vec![CapabilityRequirement::named("xcode")];
    let archive = job("archive", &p, 1_000, needs_xcode);

    // Alone, the portable job takes the roomier Mac.
    let alone = fleet(
        vec![apple.clone(), linux.clone()],
        vec![p.clone()],
        vec![portable.clone()],
    );
    assert_eq!(offered_machine(&schedule(&alone), &portable), apple.id);

    // With the Xcode job waiting behind it, it goes to Linux, and the Mac
    // still has the whole 30 CPUs the archive needs.
    let both = fleet(
        vec![apple.clone(), linux.clone()],
        vec![p],
        vec![portable.clone(), archive.clone()],
    );
    let plan = schedule(&both);
    assert_eq!(offered_machine(&plan, &portable), linux.id);
    assert_eq!(offered_machine(&plan, &archive), apple.id);
}

#[test]
fn the_machine_left_with_most_headroom_wins_and_ties_go_to_the_lowest_id() {
    let p = project("app");
    let queued = job("build", &p, 0, spec(2, 4));

    let mut loaded = machine("loaded", 16, 64);
    loaded.reserved = vector(8, 32);
    let idle = machine("idle", 16, 64);
    let state = fleet(
        vec![loaded, idle.clone()],
        vec![p.clone()],
        vec![queued.clone()],
    );
    assert_eq!(offered_machine(&schedule(&state), &queued), idle.id);

    let one = machine("twin-one", 16, 64);
    let two = machine("twin-two", 16, 64);
    let lowest = one.id.clone().min(two.id.clone());
    for machines in [vec![one.clone(), two.clone()], vec![two, one]] {
        let state = fleet(machines, vec![p.clone()], vec![queued.clone()]);
        assert_eq!(offered_machine(&schedule(&state), &queued), lowest);
    }
}

/// Two jobs that each need more than half of the only machine: the second
/// is checked against what the first one's offer already took.
#[test]
fn a01_two_offers_in_one_call_never_share_the_same_capacity() {
    let p = project("app");
    let first = job("first", &p, 2_000, spec(2, 10));
    let second = job("second", &p, 1_000, spec(2, 10));
    let box_ = machine("box", 16, 16);
    let state = fleet(
        vec![box_.clone()],
        vec![p.clone()],
        vec![first.clone(), second.clone()],
    );

    let plan = schedule(&state);
    assert_eq!(plan.offers.len(), 1);
    assert_eq!(offered_machine(&plan, &first), box_.id);
    let reason = reason_for(&plan, &second);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert_eq!(
        reason.message, "box: needs 10 GiB memory; 6 GiB free (10 GiB of 16 GiB reserved)",
        "the first offer counts as reserved"
    );

    // With a second machine each job gets its own.
    let other = machine("other", 16, 16);
    let state = fleet(
        vec![box_, other],
        vec![p],
        vec![first.clone(), second.clone()],
    );
    let plan = schedule(&state);
    assert_eq!(plan.offers.len(), 2);
    assert_ne!(
        offered_machine(&plan, &first),
        offered_machine(&plan, &second)
    );
}

/// Offers planned in one call count against the machine's attempt limit,
/// the project's attempt limit and exclusive tokens.
#[test]
fn a02_offers_in_one_call_respect_attempt_limits_and_tokens() {
    let p = project("app");

    // One attempt at a time, however much room there is.
    let mut workstation = machine("workstation", 32, 128);
    workstation.policy = MachinePolicy::defaults_for(MachineProfile::ProtectedWorkstation);
    let first = job("first", &p, 2_000, spec(1, 1));
    let second = job("second", &p, 1_000, spec(1, 1));
    let state = fleet(
        vec![workstation],
        vec![p.clone()],
        vec![first.clone(), second.clone()],
    );
    let plan = schedule(&state);
    assert_eq!(plan.offers.len(), 1);
    assert_eq!(plan.offers[0].job_id, first.id);
    assert_eq!(plan.offers[0].max_concurrent, Some(1));
    let reason = reason_for(&plan, &second);
    assert_eq!(reason.code, Code::MachineConcurrencyLimit);
    assert_eq!(
        reason.message,
        "workstation: runs 1 of at most 1 concurrent attempts"
    );

    // A project limited to three attempts, one already running.
    let mut limited = project("limited");
    limited.policy.max_concurrent_attempts = Some(3);
    limited.held_attempts = 1;
    let queue: Vec<_> = (0..5)
        .map(|i| job(&format!("limited-{i}"), &limited, 10_000 - i, spec(1, 1)))
        .collect();
    let state = fleet(vec![machine("box", 32, 128)], vec![limited], queue.clone());
    let plan = schedule(&state);
    assert_eq!(plan.offers.len(), 2);
    for waiting in &queue[2..] {
        let reason = reason_for(&plan, waiting);
        assert_eq!(reason.code, Code::ProjectConcurrencyLimit);
        assert!(
            reason.message.contains("runs 3 of at most 3"),
            "{}",
            reason.message
        );
    }

    // One simulator: only one of two simulator jobs is offered.
    let mut one_simulator = machine("mac-box", 16, 64);
    one_simulator
        .managed_ceiling
        .tokens
        .insert("ios-simulator".to_string(), 1);
    one_simulator.effective_budget = Some(one_simulator.managed_ceiling.clone());
    let simulator_job = |name: &str, age: u64| {
        let mut s = spec(1, 1);
        s.envelope
            .peak
            .tokens
            .insert("ios-simulator".to_string(), 1);
        job(name, &p, age, s)
    };
    let (ui_a, ui_b) = (simulator_job("ui-a", 2_000), simulator_job("ui-b", 1_000));
    let state = fleet(
        vec![one_simulator],
        vec![p],
        vec![ui_a.clone(), ui_b.clone()],
    );
    let plan = schedule(&state);
    assert_eq!(plan.offers.len(), 1);
    assert_eq!(plan.offers[0].job_id, ui_a.id);
    let reason = reason_for(&plan, &ui_b);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert!(
        reason
            .message
            .contains("needs 1 `ios-simulator` token; 0 free"),
        "{}",
        reason.message
    );
}

/// A job whose peak is the app (8 GiB) plus its tests (4 GiB) is placed
/// only where the whole 12 GiB fits, never where just the app would.
#[test]
fn a19_the_combined_peak_must_fit_as_a_whole() {
    let p = project("app");
    let app_and_tests = job("app-and-tests", &p, 0, spec(4, 12));

    let mut ten_free = machine("ten-free", 16, 32);
    ten_free.reserved = vector(2, 22);
    let mut fourteen_free = machine("fourteen-free", 16, 16);
    fourteen_free.reserved = vector(2, 2);

    // Ten free gigabytes would hold the app alone, and that machine is
    // otherwise the roomier one, but the peak does not fit.
    let alone = fleet(
        vec![ten_free.clone()],
        vec![p.clone()],
        vec![app_and_tests.clone()],
    );
    let plan = schedule(&alone);
    assert!(plan.offers.is_empty());
    let reason = reason_for(&plan, &app_and_tests);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert_eq!(
        reason.message,
        "ten-free: needs 12 GiB memory; 10 GiB free (22 GiB of 32 GiB reserved)"
    );

    let both = fleet(
        vec![ten_free, fourteen_free.clone()],
        vec![p],
        vec![app_and_tests.clone()],
    );
    let plan = schedule(&both);
    assert_eq!(offered_machine(&plan, &app_and_tests), fourteen_free.id);
    assert_eq!(plan.offers[0].reservation, vector(4, 12));
}

#[test]
fn an_offer_carries_what_was_reserved_and_what_it_was_checked_against() {
    let p = project("app");
    let queued = job("build", &p, 0, spec(4, 8));
    let mut m = machine("box", 16, 64);
    m.policy.max_concurrent_attempts = Some(3);
    // The worker currently grants less than its ceiling.
    let mut budget = m.managed_ceiling.clone();
    budget.memory_bytes = 24 * GIB;
    budget.cpu_milli = 12_000;
    m.effective_budget = Some(budget.clone());

    let plan = schedule(&fleet(vec![m.clone()], vec![p], vec![queued.clone()]));
    let offer = offer_for(&plan, &queued).expect("the job fits");
    assert_eq!(offer.machine_id, m.id);
    assert_eq!(offer.reservation, queued.spec.envelope.peak);
    assert_eq!(offer.capacity, budget);
    assert_eq!(offer.max_concurrent, Some(3));
    assert!(plan.reasons.is_empty());
}

#[test]
fn busy_powerful_machine_spills_over_to_calmer_smaller_machine() {
    let p = project("app");
    let mut big = machine("big", 32, 128);
    let small = machine("small", 8, 16);
    let mut work = job("build", &p, 0, spec(4, 8));
    work.service_ms.insert(big.id.clone(), 10_000);
    work.service_ms.insert(small.id.clone(), 25_000);

    // Below 75% live CPU: the faster big machine wins.
    big.live_cpu_used_milli = 16_000; // 50%
    let calm = fleet(
        vec![big.clone(), small.clone()],
        vec![p.clone()],
        vec![work.clone()],
    );
    assert_eq!(offered_machine(&schedule(&calm), &work), big.id);

    // At 80% live CPU (>= 75% spillover threshold): spill to the calmer smaller machine
    // despite big having faster service_ms and more absolute headroom.
    big.live_cpu_used_milli = 25_600; // 80%
    let hot = fleet(
        vec![big.clone(), small.clone()],
        vec![p.clone()],
        vec![work.clone()],
    );
    assert_eq!(offered_machine(&schedule(&hot), &work), small.id);

    // Same spillover triggers from high reserved CPU (24/32 = 75%).
    big.live_cpu_used_milli = 0;
    big.reserved = vector(24, 16);
    let reserved_hot = fleet(vec![big, small.clone()], vec![p], vec![work.clone()]);
    assert_eq!(offered_machine(&schedule(&reserved_hot), &work), small.id);
}

#[test]
fn physical_host_live_cpu_spills_guest_work_to_calmer_machine() {
    let p = project("app");
    let mut host = machine("maxis", 32, 128);
    host.live_cpu_used_milli = 29_000; // 90.6% live CPU on physical host
    let mut guest = machine("maxis-linux", 32, 64);
    guest.policy.physical_host = Some(host.id.clone());
    guest.live_cpu_used_milli = 1_500; // 4.7% inside WSL
    let calm = machine("liberator", 8, 16);
    let work = job("build", &p, 0, spec(4, 8));

    let state = fleet(vec![host, guest, calm.clone()], vec![p], vec![work.clone()]);
    assert_eq!(offered_machine(&schedule(&state), &work), calm.id);
}

#[test]
fn adaptive_cpu_cap_limits_concurrent_stacking_but_allows_idle_recovery() {
    let p = project("app");
    let mut box_ = machine("box", 16, 64);
    box_.adaptive_cpu_scale_bps = 7500; // 75% -> 12 CPUs effective cap when busy

    // Idle machine can still take a single job up to its normal capacity so it
    // can run cleanly and recover.
    let single = job("single", &p, 0, spec(14, 8));
    let idle_plan = schedule(&fleet(
        vec![box_.clone()],
        vec![p.clone()],
        vec![single.clone()],
    ));
    assert_eq!(offered_machine(&idle_plan, &single), box_.id);

    // Once holding an attempt, a second job that crosses the 12-CPU adaptive
    // cap is held back with an explicit adaptive-cap explanation.
    box_.held_attempts = 1;
    box_.reserved = vector(10, 8);
    let second = job("second", &p, 0, spec(4, 8));
    let busy_plan = schedule(&fleet(vec![box_], vec![p], vec![second.clone()]));
    assert!(busy_plan.offers.is_empty());
    let reason = reason_for(&busy_plan, &second);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert!(
        reason.message.contains("adaptive load cap (75%)"),
        "{}",
        reason.message
    );
}

#[test]
fn memory_spillover_routes_to_calmer_machine_even_when_cpu_is_low() {
    let p = project("app");
    let mut mem_hot = machine("server1", 32, 32);
    mem_hot.policy.profile = MachineProfile::DedicatedBuilder;
    // Low CPU (4/32 = 12.5%) but high reserved memory (24/32 = 75% -> spillover).
    mem_hot.reserved = vector(4, 24);
    let mut calm = machine("maxis-linux", 32, 64);
    calm.policy.profile = MachineProfile::ProtectedWorkstation;

    let work = job("build", &p, 0, spec(4, 6));
    let plan = schedule(&fleet(
        vec![mem_hot, calm.clone()],
        vec![p],
        vec![work.clone()],
    ));
    assert_eq!(offered_machine(&plan, &work), calm.id);
}

#[test]
fn partial_service_ms_keeps_fast_machine_ahead_of_slow_when_peer_is_cold() {
    let p = project("app");
    let fast = machine("fast", 8, 16);
    let slow = machine("slow", 16, 64);
    let cold = machine("cold", 16, 64);

    let mut work = job("build", &p, 0, spec(2, 4));
    work.service_ms.insert(fast.id.clone(), 10_000);
    work.service_ms.insert(slow.id.clone(), 60_000);

    // Cold machine gets the median forecast (35s), so fast (10s) still wins.
    let plan = schedule(&fleet(
        vec![fast.clone(), slow.clone(), cold.clone()],
        vec![p.clone()],
        vec![work.clone()],
    ));
    assert_eq!(offered_machine(&plan, &work), fast.id);

    // When fast is unavailable, cold (median 35s) beats demonstrably slow (60s).
    let mut fast_busy = fast;
    fast_busy.admitting = false;
    let plan2 = schedule(&fleet(
        vec![fast_busy, slow, cold.clone()],
        vec![p],
        vec![work.clone()],
    ));
    assert_eq!(offered_machine(&plan2, &work), cold.id);
}

#[test]
fn cross_os_wsl_guest_is_not_double_counted_or_locked_out_by_host_pressure() {
    use bella_core::machine::AvailabilityFlag;
    use bella_core::platform::{Arch, Os, Platform};

    let p = project("app");
    let mut host = machine("maxis", 32, 128);
    host.platform = Platform {
        os: Os::Windows,
        arch: Arch::X86_64,
    };
    // Windows host has only 24 GiB remaining after WSL2 took 64 GiB, and is
    // currently flagged PressureLimited.
    host.effective_budget = Some(vector(32, 24));
    host.admitting = false;
    host.flags.push(AvailabilityFlag::PressureLimited);

    let mut guest = machine("maxis-linux", 32, 64);
    guest.platform = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };
    guest.policy.physical_host = Some(host.id.clone());
    guest.reserved = vector(8, 24);
    guest.held_attempts = 2;

    // A 4 CPU / 16 GiB Linux job fits inside maxis-linux (40 GiB / 24 CPU free)
    // and combined physical memory (40 <= 128 GiB) even though Windows has only
    // 24 GiB remaining and is PressureLimited.
    let mut linux_spec = spec(4, 16);
    linux_spec.compatibility.build_hosts = vec![bella_core::platform::PlatformSelector::default()];
    let work = job("linux-build", &p, 0, linux_spec);

    let plan = schedule(&fleet(
        vec![host.clone(), guest.clone()],
        vec![p.clone()],
        vec![work.clone()],
    ));
    assert_eq!(offered_machine(&plan, &work), guest.id);

    // Thermal overheating on the physical host STILL blocks the WSL2 guest.
    host.flags.push(AvailabilityFlag::Overheated);
    let hot_plan = schedule(&fleet(vec![host, guest], vec![p], vec![work]));
    assert!(hot_plan.offers.is_empty());
}

#[test]
fn memory_cap_after_evictions_limits_stacking_but_not_the_first_job() {
    let p = project("app");
    let mut box_ = machine("box", 16, 64);
    box_.adaptive_memory_scale_bps = 5_000; // 32 GiB side by side

    let single = job("single", &p, 0, spec(4, 48));
    let idle = schedule(&fleet(
        vec![box_.clone()],
        vec![p.clone()],
        vec![single.clone()],
    ));
    assert_eq!(offered_machine(&idle, &single), box_.id);

    box_.held_attempts = 1;
    box_.reserved = vector(4, 24);
    let fits = job("fits", &p, 0, spec(4, 8));
    let busy = fleet(vec![box_.clone()], vec![p.clone()], vec![fits.clone()]);
    assert_eq!(offered_machine(&schedule(&busy), &fits), box_.id);

    let over = job("over", &p, 0, spec(4, 9));
    let busy = schedule(&fleet(vec![box_], vec![p], vec![over.clone()]));
    assert!(busy.offers.is_empty());
    let reason = reason_for(&busy, &over);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert!(
        reason.message.contains("learned memory cap (50%"),
        "{}",
        reason.message
    );
}

#[test]
fn memory_cap_of_a_physical_host_holds_for_its_guests() {
    let p = project("app");
    let mut host = machine("maxis", 32, 64);
    host.platform.os = bella_core::platform::Os::Windows;
    host.adaptive_memory_scale_bps = 5_000;
    host.held_attempts = 1;
    host.reserved = vector(4, 24);
    let mut guest = machine("maxis-linux", 32, 48);
    guest.policy.physical_host = Some(host.id.clone());

    let work = job("build", &p, 0, spec(4, 16));
    let plan = schedule(&fleet(vec![host, guest], vec![p], vec![work.clone()]));
    assert!(plan.offers.is_empty(), "{plan:?}");
}

#[test]
fn a_machine_that_timed_out_once_is_only_the_second_choice() {
    let p = project("app");
    let slow = machine("big-but-slow", 32, 64);
    let proven = machine("small", 8, 16);
    let mut work = job("typecheck", &p, 0, spec(4, 8));
    work.history.timed_out_on.insert(slow.id.clone(), 1);

    let both = fleet(
        vec![slow.clone(), proven.clone()],
        vec![p.clone()],
        vec![work.clone()],
    );
    assert_eq!(offered_machine(&schedule(&both), &work), proven.id);

    // With nothing else free, it still gets the job.
    let mut busy = proven;
    busy.held_attempts = 1;
    busy.reserved = vector(8, 16);
    let only = fleet(vec![slow.clone(), busy], vec![p], vec![work.clone()]);
    assert_eq!(offered_machine(&schedule(&only), &work), slow.id);
}

#[test]
fn repeated_timeouts_wait_for_a_machine_that_completed_the_work() {
    let p = project("app");
    let slow = machine("minis", 32, 64);
    let mut proven = machine("server1", 8, 16);
    proven.held_attempts = 1;
    proven.reserved = vector(8, 16);
    let mut work = job("typecheck", &p, 0, spec(4, 8));
    work.history.timed_out_on.insert(slow.id.clone(), 4);
    let offer = |machines: Vec<MachineState>, work: &QueuedJob| {
        schedule(&fleet(machines, vec![p.clone()], vec![work.clone()]))
    };

    // Nothing has completed it: no better place is known.
    assert_eq!(
        offered_machine(&offer(vec![slow.clone(), proven.clone()], &work), &work),
        slow.id
    );

    work.history.passed_on.insert(proven.id.clone());
    let waiting = offer(vec![slow.clone(), proven.clone()], &work);
    assert!(waiting.offers.is_empty());
    let reason = reason_for(&waiting, &work);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert!(
        reason
            .blockers
            .iter()
            .any(|b| b.machine == "minis" && b.message.contains("last 4 runs")),
        "{reason:?}"
    );

    // The wait ends when that machine goes away, when it is too long, and
    // for a job that asked for this very machine.
    let mut away = proven.clone();
    away.connected = false;
    assert_eq!(
        offered_machine(&offer(vec![slow.clone(), away], &work), &work),
        slow.id
    );
    let mut old = work.clone();
    old.queued_at = UnixMillis(NOW - 31 * 60 * 1000);
    assert_eq!(
        offered_machine(&offer(vec![slow.clone(), proven.clone()], &old), &old),
        slow.id
    );
    let mut pinned = work.clone();
    std::sync::Arc::make_mut(&mut pinned.spec).placement = PlacementChoice::Machine {
        machine: "minis".into(),
    };
    assert_eq!(
        offered_machine(&offer(vec![slow.clone(), proven], &pinned), &pinned),
        slow.id
    );
}
