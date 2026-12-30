use super::*;

#[test]
fn only_successful_runs_get_downward_sizing_hints() {
    let mut job = make_job("a", "Nessie", "admin-build", "executing", 60_000);
    job.cache_status = Some(CacheStatus::Uncached);
    job.attempts.push(AttemptView {
        reserved: job.envelope.peak.clone(),
        usage: Some(UsageSummary {
            cpu_time_ms: 40_000,
            memory_current_bytes: 512 * MIB,
            memory_peak_bytes: GIB,
            ..Default::default()
        }),
        ..make_attempt(JobPhase::Executing, 45_000, None)
    });

    annotate_job(&mut job, UnixMillis(NOW));
    assert!(
        !job.optimization_hints.iter().any(|hint| matches!(
            hint.code,
            OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
        )),
        "partial usage cannot justify cutting the reservation"
    );

    let failure = Outcome::Failed {
        step: Some("compile".into()),
        exit_code: Some(1),
    };
    job.phase = JobPhase::Finished;
    job.outcome = Some(failure.clone());
    job.cleanup = CleanupState::Released;
    let attempt = &mut job.attempts[0];
    attempt.phase = JobPhase::Finished;
    attempt.outcome = Some(failure);
    attempt.cleanup = CleanupState::Released;
    attempt.exited_at = Some(UnixMillis(NOW - 5_000));
    attempt.released_at = Some(UnixMillis(NOW - 4_000));

    annotate_job(&mut job, UnixMillis(NOW));
    assert!(
        !job.optimization_hints.iter().any(|hint| matches!(
            hint.code,
            OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
        )),
        "a failed run may have skipped expensive work"
    );

    job.outcome = Some(Outcome::Succeeded);
    job.attempts[0].outcome = Some(Outcome::Succeeded);
    annotate_job(&mut job, UnixMillis(NOW));
    let codes: Vec<_> = job.optimization_hints.iter().map(|h| h.code).collect();
    let cache_hint = job
        .optimization_hints
        .iter()
        .find(|hint| hint.code == OptimizationCode::UncachedBuild)
        .unwrap();
    assert_eq!(cache_hint.severity, OptimizationSeverity::Info);
    assert_eq!(cache_hint.title, "No Builderella-managed cache");
    assert!(
        cache_hint
            .message
            .contains("Build tools may reuse their own caches")
    );
    assert!(
        codes.contains(&OptimizationCode::OverreservedMemory),
        "{codes:?}"
    );
    assert!(
        codes.contains(&OptimizationCode::OverreservedCpu),
        "{codes:?}"
    );
}

#[test]
fn a_job_that_took_more_than_it_asked_for_says_what_to_change() {
    let mut job = make_job("a", "app", "build", "executing", 60_000);
    job.envelope = ResourceEnvelope::fixed(ResourceVector::new(1000, 2 * GIB, 0));
    // What was reserved for it says nothing about what it asked for.
    job.attempts.push(AttemptView {
        reserved: ResourceVector::new(1000, 8 * GIB, 0),
        usage: Some(UsageSummary {
            memory_peak_bytes: 5 * GIB,
            ..Default::default()
        }),
        ..make_attempt(JobPhase::Executing, 45_000, None)
    });

    annotate_job(&mut job, UnixMillis(NOW));
    let hint = job
        .optimization_hints
        .iter()
        .find(|hint| hint.code == OptimizationCode::UnderreservedMemory)
        .unwrap();
    assert!(hint.message.contains("5.0 GiB with 2.0 GiB reserved"));
    assert!(hint.action.as_ref().unwrap().contains("~5.5 GiB"));

    job.envelope = ResourceEnvelope::fixed(ResourceVector::new(1000, 5 * GIB, 0));
    annotate_job(&mut job, UnixMillis(NOW));
    assert!(
        !job.optimization_hints
            .iter()
            .any(|hint| hint.code == OptimizationCode::UnderreservedMemory)
    );
}

#[test]
fn auto_grown_reservation_does_not_trigger_false_overreserved_hint() {
    let mut job = make_job("grown", "nessie", "mobile-ios-app", "finished", 60_000);
    job.envelope = ResourceEnvelope::fixed(ResourceVector::new(2000, 8 * GIB, 0));
    job.outcome = Some(Outcome::Succeeded);
    job.cleanup = CleanupState::Released;
    // Growth lifted the grant to 20.5 GiB and eight CPUs. Usage is
    // 66% of the declared memory and half of the declared CPU.
    job.attempts.push(AttemptView {
        reserved: ResourceVector::new(8000, 20 * GIB + 512 * MIB, 0),
        usage: Some(UsageSummary {
            cpu_time_ms: 40_000,
            memory_peak_bytes: 5 * GIB + 310 * MIB,
            ..Default::default()
        }),
        ..make_attempt(JobPhase::Finished, 45_000, Some(5_000))
    });

    annotate_job(&mut job, UnixMillis(NOW));
    assert!(
        !job.optimization_hints.iter().any(|hint| matches!(
            hint.code,
            OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
        )),
        "auto-grown attempt reservation should not trigger shrink advice when usage fits declared envelope: {:?}",
        job.optimization_hints
    );

    // A genuine reduction is still measured against the declaration.
    job.attempts[0].usage.as_mut().unwrap().memory_peak_bytes = GIB;
    annotate_job(&mut job, UnixMillis(NOW));
    let mem = job
        .optimization_hints
        .iter()
        .find(|hint| hint.code == OptimizationCode::OverreservedMemory)
        .expect("expected OverreservedMemory when peak is well below declared memory");
    assert!(
        mem.message.contains("1.0 GiB of 8.0 GiB reserved (12%)"),
        "{}",
        mem.message
    );
}

#[test]
fn submit_history_hints_advise_from_past_utilization_and_respect_safety_guards() {
    let mut job = make_job("sub1", "Nessie", "admin-build", "queued", 1_000);
    let history = UtilizationHistory {
        completed_runs: 3,
        memory_samples: 3,
        last_memory_peak_bytes: Some(GIB),
        median_memory_peak_bytes: GIB + 512 * MIB,
        high_memory_peak_bytes: 2 * GIB,
        exhausted_memory_limit_bytes: 0,
        cpu_samples: 3,
        last_avg_cpu_milli: Some(600),
        median_avg_cpu_milli: 800,
        high_avg_cpu_milli: 1000,
        any_timed_out: false,
        ..Default::default()
    };
    annotate_submit_history(&mut job, &history);
    let mem = job
        .optimization_hints
        .iter()
        .find(|h| h.code == OptimizationCode::OverreservedMemory)
        .expect("expected memory advice");
    assert!(
        mem.message.contains("Last 3 runs of recipe `admin-build`"),
        "{}",
        mem.message
    );
    assert!(mem.message.contains("25%"), "{}", mem.message);
    assert!(
        mem.message
            .contains("median was 1.5 GiB and the latest was 1.0 GiB")
    );
    assert!(
        mem.action
            .as_deref()
            .is_some_and(|action| action.contains("~2.75 GiB"))
    );
    assert!(
        mem.action
            .as_deref()
            .unwrap_or("")
            .contains("For the next run"),
        "{:?}",
        mem.action
    );
    let cpu = job
        .optimization_hints
        .iter()
        .find(|h| h.code == OptimizationCode::OverreservedCpu)
        .expect("expected cpu advice");
    assert!(
        cpu.message.contains("Last 3 runs of recipe `admin-build`"),
        "{}",
        cpu.message
    );
    assert!(cpu.message.contains("12%"), "{}", cpu.message);

    // Exhaustion suppresses memory shrink advice; timeout suppresses CPU shrink advice.
    let mut guarded = make_job("sub2", "Nessie", "admin-build", "queued", 1_000);
    let guarded_history = UtilizationHistory {
        exhausted_memory_limit_bytes: 4 * GIB,
        any_timed_out: true,
        ..history
    };
    annotate_submit_history(&mut guarded, &guarded_history);
    assert!(guarded.optimization_hints.is_empty());

    // Right-sized reservation produces no over-reservation hints.
    let mut sized = make_job("sub3", "Nessie", "admin-build", "queued", 1_000);
    sized.envelope = ResourceEnvelope::fixed(ResourceVector::new(2000, 3 * GIB, 0));
    annotate_submit_history(&mut sized, &history);
    assert!(sized.optimization_hints.is_empty());

    // Bimodal warm/cold spread suppresses submit-time shrink advice.
    let mut bimodal = make_job("sub4", "HorseLife", "windows-game", "queued", 1_000);
    bimodal.envelope = ResourceEnvelope::fixed(ResourceVector::new(16_000, 32 * GIB, 0));
    let bimodal_history = UtilizationHistory {
        completed_runs: 10,
        memory_samples: 10,
        last_memory_peak_bytes: Some(1600 * MIB),
        median_memory_peak_bytes: 1600 * MIB,
        high_memory_peak_bytes: 8 * GIB,
        exhausted_memory_limit_bytes: 0,
        cpu_samples: 10,
        last_avg_cpu_milli: Some(500),
        median_avg_cpu_milli: 500,
        high_avg_cpu_milli: 4000,
        any_timed_out: false,
        ..Default::default()
    };
    annotate_submit_history(&mut bimodal, &bimodal_history);
    assert!(bimodal.optimization_hints.is_empty());
}

fn annotate_submit_history(job: &mut JobView, history: &UtilizationHistory) {
    job.optimization_hints =
        crate::optimize::sizing::history(&job.recipe, &job.envelope.peak, false, history);
}

#[test]
fn reductions_need_a_complete_observation_and_never_a_warm_only_mount() {
    use bella_core::measurement::MeasurementCoverage;
    let mut job = make_job("measured", "app", "check", "finished", 120_000);
    job.cleanup = CleanupState::Released;
    job.outcome = Some(Outcome::Succeeded);
    let mut attempt = make_attempt(JobPhase::Finished, 80_000, Some(1_000));
    attempt.reserved = job.envelope.peak.clone();
    attempt.usage = Some(UsageSummary {
        coverage: Some(MeasurementCoverage::ProcessTree),
        execution_ms: Some(10_000),
        cpu_time_ms: 10_000,
        memory_peak_bytes: GIB,
        ..Default::default()
    });
    job.attempts.push(attempt);
    let hints = |job: &mut JobView| {
        annotate_job(job, UnixMillis(NOW));
        job.optimization_hints
            .iter()
            .map(|hint| hint.code)
            .collect::<Vec<_>>()
    };
    use OptimizationCode::*;
    assert_eq!(
        hints(&mut job),
        [UncachedBuild, OverreservedMemory, OverreservedCpu]
    );
    let mut variant = job.clone();
    variant.attempts[0].usage.as_mut().unwrap().execution_ms = Some(9_999);
    assert!(hints(&mut variant).is_empty());
    for coverage in [
        MeasurementCoverage::Unavailable,
        MeasurementCoverage::ExternalDaemon,
    ] {
        let mut variant = job.clone();
        variant.attempts[0].usage.as_mut().unwrap().coverage = Some(coverage);
        assert!(hints(&mut variant).is_empty());
    }
    for submission in [
        bella_core::api::SubmissionKind::ReusedSuccess,
        bella_core::api::SubmissionKind::JoinedRunning,
    ] {
        let mut variant = job.clone();
        variant.submission = Some(submission);
        assert!(hints(&mut variant).is_empty());
    }
    let mut variant = job.clone();
    variant.attempts[0].uncertain = true;
    assert!(hints(&mut variant).is_empty());
    let mut variant = job.clone();
    variant.attempts[0].released_at = None;
    assert!(hints(&mut variant).is_empty());
    let mut variant = job.clone();
    variant.is_environment = true;
    assert!(hints(&mut variant).is_empty());
    let mut variant = job.clone();
    variant.cancel_requested = true;
    assert!(hints(&mut variant).is_empty());
    job.cache_status = None;
    assert!(hints(&mut job).is_empty());
    job.cache_status = Some(CacheStatus::WarmCache);
    job.attempts[0]
        .usage
        .as_mut()
        .unwrap()
        .warm_caches
        .push("target".into());
    assert!(hints(&mut job).is_empty());
    job.attempts[0]
        .usage
        .as_mut()
        .unwrap()
        .cold_caches
        .push("registry".into());
    assert_eq!(
        hints(&mut job),
        [ColdCachePrime, OverreservedMemory, OverreservedCpu]
    );
}
