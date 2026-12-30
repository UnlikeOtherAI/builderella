//! What earlier runs of the same work show, and how long that is remembered.

use crate::common::*;
use bella_core::job::Outcome;

#[test]
fn a_remembered_profile_is_replaced_when_another_run_ends() {
    let f = fixture();
    let machine = f.machine("box");
    f.snapshot("app", "app");
    let project = f.ledger.project_by_name("app").unwrap().id;
    let profile = || {
        f.ledger
            .execution_profile(&project, &spec(), platform())
            .unwrap()
    };
    let run = |outcome: Outcome| {
        let job = f.submit("app");
        let attempt = f.start(&job, &machine);
        f.finish(&attempt, outcome);
    };
    assert!(profile().timed_out_on.is_empty());

    run(Outcome::TimedOut { step: None });
    assert_eq!(profile().timed_out_on.get(&machine), Some(&1));
    assert_eq!(profile().timed_out_on.get(&machine), Some(&1));

    run(Outcome::Succeeded);
    assert!(profile().timed_out_on.is_empty());
    assert!(profile().passed_on.contains(&machine));

    // A timeout counts for three days, also if nothing runs meanwhile.
    run(Outcome::TimedOut { step: None });
    assert_eq!(profile().timed_out_on.get(&machine), Some(&1));
    f.advance_secs(4 * 24 * 60 * 60);
    assert!(profile().timed_out_on.is_empty());
}

#[test]
fn profile_and_advice_use_the_same_observed_command_and_execution_interval() {
    use bella_core::defaults::GIB;
    use bella_core::job::{AD_HOC_RECIPE, CacheMount, CommandSpec};
    use bella_core::measurement::MeasurementCoverage;
    use bella_core::protocol::{AttemptEvent, UsageSummary};
    use bella_core::resources::ResourceEnvelope;

    let f = fixture();
    let worker = f.machine("builder");
    let mut command = spec();
    command.recipe = AD_HOC_RECIPE.into();
    command.envelope = ResourceEnvelope::fixed(vector(8000, 8));
    let record = |coverage, exec_ms, outcome, started| {
        let job = f.submit_spec("app", command.clone());
        let attempt = f.start(&job, &worker);
        f.events(&attempt, 1, vec![AttemptEvent::Preparing]);
        f.advance_secs(60);
        let next = if started {
            f.events(&attempt, 2, vec![AttemptEvent::Started { scope: scope() }]);
            3
        } else {
            2
        };
        // 10s of work plus 10s of collection. A legacy worker reports both.
        f.advance_secs(20);
        f.events(
            &attempt,
            next,
            vec![AttemptEvent::Exited {
                outcome,
                usage: UsageSummary {
                    coverage,
                    execution_ms: exec_ms,
                    memory_peak_bytes: GIB,
                    cpu_time_ms: 20_000,
                    ..Default::default()
                },
            }],
        );
        f.advance_secs(20);
        f.events(&attempt, next + 1, vec![released()]);
    };
    record(None, None, Outcome::Succeeded, false);
    record(
        Some(MeasurementCoverage::Unavailable),
        Some(10_000),
        Outcome::Succeeded,
        true,
    );
    record(
        Some(MeasurementCoverage::ExternalDaemon),
        Some(10_000),
        Outcome::Succeeded,
        true,
    );
    record(
        Some(MeasurementCoverage::ProcessTree),
        Some(9_999),
        Outcome::Succeeded,
        true,
    );
    record(
        None,
        None,
        Outcome::Failed {
            step: None,
            exit_code: Some(1),
        },
        true,
    );
    let project = f.ledger.project_by_name("app").unwrap().id;
    let history = |spec| f.ledger.utilization_history(&project, spec).unwrap();
    assert_eq!(history(&command).completed_runs, 0);

    for _ in 0..4 {
        record(
            Some(MeasurementCoverage::ProcessTree),
            Some(10_000),
            Outcome::Succeeded,
            true,
        );
    }
    // The legacy spelling is the same work. Different commands and projects are not.
    let mut legacy = command.clone();
    legacy.recipe.clear();
    let h = history(&legacy);
    assert_eq!(h.completed_runs, 4);
    assert_eq!(h.uncached_runs, 4);
    assert_eq!(h.high_avg_cpu_milli, 2000);
    let profile = |spec| {
        f.ledger
            .execution_profile(&project, spec, platform())
            .unwrap()
    };
    let measured = profile(&legacy);
    assert_eq!(measured.suggested_cpu_milli, Some(3000));
    assert_eq!(measured.suggested_memory_bytes, Some(2 * GIB));
    assert_eq!(measured.service_ms.get(&worker), Some(&100_000));

    let mut other = legacy.clone();
    other.steps[0].command = CommandSpec::Argv {
        argv: vec!["different".into()],
    };
    assert_eq!(history(&other).completed_runs, 0);
    assert_eq!(profile(&other).suggested_cpu_milli, None);
    let mut opt_out = legacy.clone();
    opt_out.auto_size = false;
    assert_eq!(profile(&opt_out).suggested_cpu_milli, None);
    let mut cached = legacy.clone();
    cached.caches.push(CacheMount {
        name: "build".into(),
        path: "target".into(),
        scope: Default::default(),
        mode: Default::default(),
        env: None,
    });
    assert_eq!(
        profile(&cached).suggested_memory_bytes,
        None,
        "missing mount reports are not cold"
    );
    assert_eq!(profile(&cached).suggested_cpu_milli, None);

    // A legacy Started/Exited pair is still usable, never its 100s service time.
    record(None, None, Outcome::Succeeded, true);
    let h = history(&command);
    assert_eq!(h.completed_runs, 5);
    assert_eq!(h.last_avg_cpu_milli, Some(1000));
}

#[test]
fn a_worker_observed_daemon_overrides_the_declared_policy_even_without_a_spec() {
    use bella_core::measurement::MeasurementCoverage;
    use bella_core::protocol::{AttemptEvent, UsageSummary};
    let f = fixture();
    let machine = f.machine("builder");
    let job = f.submit("app");
    let attempt = f.start(&job, &machine);
    f.events(&attempt, 1, vec![AttemptEvent::Started { scope: scope() }]);
    f.advance_secs(30);
    f.events(
        &attempt,
        2,
        vec![
            AttemptEvent::Exited {
                outcome: Outcome::Succeeded,
                usage: UsageSummary {
                    coverage: Some(MeasurementCoverage::ExternalDaemon),
                    execution_ms: Some(30_000),
                    ..usage()
                },
            },
            released(),
        ],
    );
    let detail = f.ledger.job(&job).unwrap();
    let list = f.ledger.list_jobs(&Default::default()).unwrap();
    assert!(list[0].spec.is_none());
    for view in [&list[0], &detail] {
        assert!(view.delegates_to_daemon && !view.auto_size);
        assert!(
            bella_ledger::observation::Observation::for_job(view, f.now())
                .is_some_and(|o| !o.eligible())
        );
    }
    let h = f
        .ledger
        .utilization_history(&detail.project_id, &spec())
        .unwrap();
    assert_eq!((h.completed_runs, h.uncached_runs), (0, 0));
}
