//! Soft workload priority (`MachinePolicy::prefer_workloads`).

use crate::support::*;
use bella_core::UnixMillis;
use bella_core::job::{LeaseSpec, Priority, QueueReasonCode as Code};
use bella_core::machine::DedicationRule;
use bella_core::platform::{
    CapabilityRequirement, CapabilityState, Os, PlacementChoice, PlatformSelector,
};
use bella_scheduler::{MachineState, OfferSetback, SchedulerConfig, evaluate, schedule};

fn preferring_mac(name: &str, cpus: u64, memory_gib: u64) -> MachineState {
    let mut m = machine(name, cpus, memory_gib);
    m.platform = MAC;
    m.os_version = "15.1".to_string();
    m.capabilities = vec![capability("xcode", "16.2"), capability("swift", "6.0")];
    m.policy.prefer_workloads = vec![
        DedicationRule::Platform {
            platform: PlatformSelector::os(Os::Macos),
        },
        DedicationRule::Target {
            target: "ios".into(),
        },
        DedicationRule::Capability {
            capability: "xcode".into(),
        },
    ];
    m
}

fn mac_spec(cpus: u64, memory_gib: u64) -> bella_core::job::JobSpec {
    let mut s = spec(cpus, memory_gib);
    s.compatibility.build_hosts = vec![PlatformSelector::os(Os::Macos)];
    s.compatibility.requires = vec![CapabilityRequirement::named("xcode")];
    s
}

#[test]
fn portable_overflow_runs_immediately_on_idle_preferring_mac_when_no_preferred_job_queued() {
    let p = project("app");
    let dictator = preferring_mac("dictator", 10, 32);
    let portable = job("portable", &p, 1_000, spec(4, 8));

    let state = fleet(vec![dictator.clone()], vec![p], vec![portable.clone()]);
    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &portable), dictator.id);

    // When a calm general Linux builder is also available, portable work uses
    // Linux first and overflows to the preferring Mac once Linux is busy.
    let mut linux = machine("linux", 10, 32);
    let state_calm = fleet(
        vec![dictator.clone(), linux.clone()],
        vec![project("app")],
        vec![portable.clone()],
    );
    assert_eq!(offered_machine(&schedule(&state_calm), &portable), linux.id);

    linux.reserved = vector(10, 32);
    linux.held_attempts = 1;
    let state_busy = fleet(
        vec![dictator.clone(), linux],
        vec![project("app")],
        vec![portable.clone()],
    );
    assert_eq!(
        offered_machine(&schedule(&state_busy), &portable),
        dictator.id
    );
}

#[test]
fn waiting_preferred_apple_job_beats_older_and_starving_portable_job_on_preferring_mac() {
    let p = project("app");
    let dictator = preferring_mac("dictator", 8, 32);
    // Portable job has waited past the starvation threshold (15 min > 10 min).
    let starving_portable = job("portable-starving", &p, 900_000, spec(6, 16));
    // Fresh Apple job queued 1 second ago.
    let fresh_apple = job("apple-fresh", &p, 1_000, mac_spec(6, 16));

    let mut state = fleet(
        vec![dictator.clone()],
        vec![p],
        vec![starving_portable.clone(), fresh_apple.clone()],
    );
    state.config = SchedulerConfig {
        aging_after_ms: u64::MAX,
        starvation_threshold_ms: 600_000,
        ..SchedulerConfig::default()
    };

    let plan = schedule(&state);
    assert_eq!(plan.offers.len(), 1);
    assert_eq!(offered_machine(&plan, &fresh_apple), dictator.id);
    let reason = reason_for(&plan, &starving_portable);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    assert!(
        reason.blockers.iter().all(|b| !b.permanent),
        "soft preference must never look permanent: {reason:?}"
    );
}

#[test]
fn portable_starvation_hold_does_not_block_preferred_apple_job_on_preferring_mac() {
    let p = project("app");
    // 8 CPUs total, 4 currently reserved (4 free).
    let mut dictator = preferring_mac("dictator", 8, 32);
    dictator.reserved = vector(4, 16);
    dictator.held_attempts = 1;

    // Large starving portable job (needs 6 CPUs, cannot fit now) vs small fresh
    // Apple job (needs 4 CPUs, fits right now!).
    let starving_portable = job("portable-large", &p, 900_000, spec(6, 16));
    let fresh_apple = job("apple-small", &p, 1_000, mac_spec(4, 8));

    let mut state = fleet(
        vec![dictator.clone()],
        vec![p],
        vec![starving_portable.clone(), fresh_apple.clone()],
    );
    state.config = SchedulerConfig {
        aging_after_ms: u64::MAX,
        starvation_threshold_ms: 600_000,
        ..SchedulerConfig::default()
    };

    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &fresh_apple), dictator.id);
    assert_eq!(
        reason_for(&plan, &starving_portable).code,
        Code::WaitingForCapacity
    );
}

#[test]
fn unhealthy_capability_on_preferring_mac_does_not_block_portable_overflow() {
    let p = project("app");
    let mut dictator = preferring_mac("dictator", 10, 32);
    dictator.capabilities[0].state = CapabilityState::Unhealthy;

    let apple = job("apple", &p, 1_000, mac_spec(4, 8));
    let portable = job("portable", &p, 500, spec(4, 8));

    let state = fleet(
        vec![dictator.clone()],
        vec![p],
        vec![apple.clone(), portable.clone()],
    );
    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &portable), dictator.id);
    assert_eq!(reason_for(&plan, &apple).code, Code::MissingCapability);
}

#[test]
fn rejection_cooled_preferred_job_does_not_block_portable_overflow() {
    let p = project("app");
    let dictator = preferring_mac("dictator", 10, 32);

    let mut apple = job("apple", &p, 1_000, mac_spec(4, 8));
    apple.recently_rejected_by = vec![(
        dictator.id.clone(),
        UnixMillis(NOW + 30_000),
        OfferSetback::Declined,
    )];
    let portable = job("portable", &p, 500, spec(4, 8));

    let state = fleet(
        vec![dictator.clone()],
        vec![p],
        vec![apple.clone(), portable.clone()],
    );
    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &portable), dictator.id);
    assert_eq!(reason_for(&plan, &apple).code, Code::OfferRejected);
}

#[test]
fn preferred_job_blocked_by_project_concurrency_or_env_quota_does_not_block_overflow() {
    // 1. Pre-existing project concurrency limit hit before the pass starts.
    let mut alpha = project("alpha");
    alpha.policy.max_concurrent_attempts = Some(1);
    alpha.held_attempts = 1;
    let beta = project("beta");
    let dictator = preferring_mac("dictator", 10, 32);

    let apple = job("apple-alpha", &alpha, 10_000, mac_spec(4, 8));
    let portable = job("portable-beta", &beta, 1_000, spec(4, 8));

    let state = fleet(
        vec![dictator.clone()],
        vec![alpha.clone(), beta.clone()],
        vec![apple.clone(), portable.clone()],
    );
    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &portable), dictator.id);
    assert_eq!(
        reason_for(&plan, &apple).code,
        Code::ProjectConcurrencyLimit
    );

    // 2. Environment quota hit before the pass starts.
    let mut env_proj = project("env-proj");
    env_proj.policy.max_environments = Some(1);
    env_proj.environments = 1;
    let mut apple_env_spec = mac_spec(4, 8);
    apple_env_spec.environment = Some(LeaseSpec::default());
    let apple_env = job("apple-env", &env_proj, 10_000, apple_env_spec);
    let state_env = fleet(
        vec![dictator.clone()],
        vec![env_proj, beta.clone()],
        vec![apple_env.clone(), portable.clone()],
    );
    let plan_env = schedule(&state_env);
    assert_eq!(offered_machine(&plan_env, &portable), dictator.id);
    assert_eq!(
        reason_for(&plan_env, &apple_env).code,
        Code::EnvironmentQuota
    );

    // 3. Mid-pass project concurrency saturation releases deferred overflow in the SAME pass!
    let mut alpha_mid = project("alpha");
    alpha_mid.policy.max_concurrent_attempts = Some(1);
    alpha_mid.held_attempts = 0;
    let linux = machine("linux", 4, 8);
    // `alpha_portable` runs on `linux` in Phase 1, consuming alpha's sole slot.
    let alpha_portable = job("alpha-portable", &alpha_mid, 20_000, spec(4, 8));
    let alpha_apple = job("alpha-apple", &alpha_mid, 1_000, mac_spec(4, 8));
    let beta_portable = job("beta-portable", &beta, 15_000, spec(4, 8));

    let state_mid = fleet(
        vec![dictator.clone(), linux.clone()],
        vec![alpha_mid, beta],
        vec![
            alpha_portable.clone(),
            beta_portable.clone(),
            alpha_apple.clone(),
        ],
    );
    let plan_mid = schedule(&state_mid);
    assert_eq!(offered_machine(&plan_mid, &alpha_portable), linux.id);
    assert_eq!(offered_machine(&plan_mid, &beta_portable), dictator.id);
    assert_eq!(
        reason_for(&plan_mid, &alpha_apple).code,
        Code::ProjectConcurrencyLimit
    );
}

#[test]
fn deferred_overflow_runs_in_same_pass_when_preferred_job_fits_elsewhere_or_leaves_room() {
    let p = project("app");
    // Case A: Two preferring Macs; Apple job takes one Mac, deferred portable
    // job immediately takes the other Mac in the SAME scheduling pass.
    let mac_a = preferring_mac("mac-a", 8, 32);
    let mac_b = preferring_mac("mac-b", 8, 32);
    let portable = job("portable", &p, 10_000, spec(8, 32));
    let apple = job("apple", &p, 1_000, mac_spec(8, 32));

    let state_two = fleet(
        vec![mac_a.clone(), mac_b.clone()],
        vec![p.clone()],
        vec![portable.clone(), apple.clone()],
    );
    let plan_two = schedule(&state_two);
    assert_eq!(plan_two.offers.len(), 2);
    assert_ne!(
        offered_machine(&plan_two, &apple),
        offered_machine(&plan_two, &portable)
    );

    // Case B: One roomy preferring Mac; BOTH Apple and deferred portable fit
    // on it in the SAME pass!
    let big_mac = preferring_mac("big-mac", 16, 64);
    let portable_small = job("portable-small", &p, 10_000, spec(4, 8));
    let apple_small = job("apple-small", &p, 1_000, mac_spec(4, 8));
    let state_both = fleet(
        vec![big_mac.clone()],
        vec![p],
        vec![portable_small.clone(), apple_small.clone()],
    );
    let plan_both = schedule(&state_both);
    assert_eq!(plan_both.offers.len(), 2);
    assert_eq!(offered_machine(&plan_both, &apple_small), big_mac.id);
    assert_eq!(offered_machine(&plan_both, &portable_small), big_mac.id);
}

#[test]
fn held_back_portable_job_reports_waiting_for_capacity_and_is_compatible() {
    let p = project("app");
    // Mac has 16 CPUs, 12 reserved -> 4 free.
    // Waiting Apple job needs 8 CPUs (waiting for capacity on `dictator`).
    // Portable job needs 4 CPUs (would fit right now, but held for preferred Apple work).
    let mut dictator = preferring_mac("dictator", 16, 64);
    dictator.reserved = vector(12, 32);
    dictator.held_attempts = 1;

    let apple_big = job("apple-big", &p, 1_000, mac_spec(8, 16));
    let portable_small = job("portable-small", &p, 10_000, spec(4, 8));

    let state = fleet(
        vec![dictator.clone()],
        vec![p],
        vec![portable_small.clone(), apple_big.clone()],
    );

    // `evaluate` (single-job compatibility check) treats `dictator` as compatible (`Ok(())`).
    let verdicts = evaluate(&state, &portable_small);
    assert_eq!(verdicts, vec![(dictator.id.clone(), Ok(()))]);

    let plan = schedule(&state);
    assert!(plan.offers.is_empty());
    let reason = reason_for(&plan, &portable_small);
    assert_eq!(reason.code, Code::WaitingForCapacity);
    let blocker = blocker_on(reason, "dictator");
    assert_eq!(blocker.code, Code::WaitingForCapacity);
    assert!(!blocker.permanent);
    assert!(
        blocker
            .message
            .contains("held for higher-priority preferred workloads"),
        "{}",
        blocker.message
    );
}

#[test]
fn soft_platform_preference_yields_to_preferred_workloads_and_reason_cache_stays_exact() {
    let p = project("app");
    let mut dictator = preferring_mac("dictator", 8, 32);
    dictator.reserved = vector(4, 16);
    dictator.held_attempts = 1;
    let linux = machine("linux", 8, 32);

    // Portable job with `PlacementChoice::Prefer { platform: Macos }` does NOT
    // match `prefer_workloads = [platform:macos]`. When an Apple job waits for
    // `dictator`, it overflows to Linux immediately.
    let mut pref_mac_spec = spec(4, 8);
    pref_mac_spec.placement = PlacementChoice::Prefer {
        platform: PlatformSelector::os(Os::Macos),
    };
    let pref_job = job("pref-mac", &p, 10_000, pref_mac_spec);
    let apple_waiting = job("apple-waiting", &p, 1_000, mac_spec(8, 16));

    let state = fleet(
        vec![dictator.clone(), linux.clone()],
        vec![p.clone()],
        vec![pref_job.clone(), apple_waiting.clone()],
    );
    let plan = schedule(&state);
    assert_eq!(offered_machine(&plan, &pref_job), linux.id);
    assert_eq!(
        reason_for(&plan, &apple_waiting).code,
        Code::WaitingForCapacity
    );

    // Without the Apple job waiting, `PlacementChoice::Prefer` still picks `dictator`.
    let state_alone = fleet(
        vec![dictator.clone(), linux],
        vec![p.clone()],
        vec![pref_job.clone()],
    );
    assert_eq!(
        offered_machine(&schedule(&state_alone), &pref_job),
        dictator.id
    );

    // Multiple identical portable jobs when `dictator` is held for preferred
    // work all get accurate `WaitingForCapacity` explanations and never leak
    // stale cached reasons across preference changes.
    let mut full_mac = preferring_mac("dictator", 12, 32);
    full_mac.reserved = vector(8, 16);
    full_mac.held_attempts = 1;
    let mut p_alpha = project("alpha");
    p_alpha.policy.max_concurrent_attempts = Some(1);
    let p_beta = project("beta");

    let beta_a = job("beta-a", &p_beta, 5_000, spec(4, 8));
    let beta_b = job("beta-b", &p_beta, 4_000, spec(4, 8));
    let apple_waiting = job("apple-alpha", &p_alpha, 1_000, mac_spec(8, 16));
    let state_cache = fleet(
        vec![full_mac.clone()],
        vec![p_alpha.clone(), p_beta.clone()],
        vec![beta_a.clone(), beta_b.clone(), apple_waiting.clone()],
    );
    let plan_cache = schedule(&state_cache);
    assert!(plan_cache.offers.is_empty());
    for j in [&beta_a, &beta_b] {
        let r = reason_for(&plan_cache, j);
        assert_eq!(r.code, Code::WaitingForCapacity);
        assert!(
            blocker_on(r, "dictator")
                .message
                .contains("held for higher-priority preferred workloads")
        );
    }

    // When `alpha`'s sole concurrency slot is taken mid-pass on another host,
    // `dictator` drops its protection at Phase 2: `beta_a` is offered and
    // identical-shape `beta_b` gets the fresh capacity shortfall (not a stale
    // "held for preferred workloads" reason).
    let linux_slot = machine("linux-slot", 4, 8);
    let mut alpha_linux_spec = spec(4, 8);
    alpha_linux_spec.compatibility.build_hosts = vec![PlatformSelector::os(Os::Linux)];
    let alpha_linux = job("alpha-linux", &p_alpha, 6_000, alpha_linux_spec);
    let state_flip = fleet(
        vec![full_mac, linux_slot.clone()],
        vec![p_alpha, p_beta],
        vec![
            alpha_linux.clone(),
            beta_a.clone(),
            beta_b.clone(),
            apple_waiting,
        ],
    );
    let plan_flip = schedule(&state_flip);
    assert_eq!(offered_machine(&plan_flip, &alpha_linux), linux_slot.id);
    assert_eq!(offered_machine(&plan_flip, &beta_a), dictator.id);
    let beta_b_reason = reason_for(&plan_flip, &beta_b);
    assert_eq!(beta_b_reason.code, Code::WaitingForCapacity);
    let dictator_blocker = blocker_on(beta_b_reason, "dictator");
    assert!(
        !dictator_blocker
            .message
            .contains("held for higher-priority preferred workloads"),
        "stale preferred-workload reason leaked after protection dropped: {}",
        dictator_blocker.message
    );

    // Even an Urgent portable job yields a preferring Mac to an eligible
    // waiting preferred job when no other machine is open.
    let mut urgent_proj = project("urgent-proj");
    urgent_proj.policy.allow_urgent = true;
    let mut urgent_portable_spec = spec(6, 16);
    urgent_portable_spec.priority = Priority::Urgent;
    let urgent_portable = job(
        "urgent-portable",
        &urgent_proj,
        10_000,
        urgent_portable_spec,
    );
    let normal_apple = job("normal-apple", &p, 1_000, mac_spec(6, 16));
    let idle_mac = preferring_mac("dictator", 8, 32);
    let state_urgent = fleet(
        vec![idle_mac.clone()],
        vec![urgent_proj, p],
        vec![urgent_portable.clone(), normal_apple.clone()],
    );
    let plan_urgent = schedule(&state_urgent);
    assert_eq!(offered_machine(&plan_urgent, &normal_apple), idle_mac.id);
    assert_eq!(
        reason_for(&plan_urgent, &urgent_portable).code,
        Code::WaitingForCapacity
    );
}
