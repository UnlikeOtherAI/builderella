use crate::common::{capacity, fixture, spec, vector};
use bella_core::ErrorCode;
use bella_core::api::{ListJobsQuery, ProjectPolicy, Role, SessionInfo};
use bella_core::ids::{Digest, JobId, SessionId, SnapshotId};
use bella_core::job::{JobPhase, Outcome, Priority, QueueReason, QueueReasonCode};
use bella_ledger::LedgerError;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Barrier, Mutex};

#[test]
fn a_submitted_job_is_queued_with_a_frozen_spec() {
    let f = fixture();
    let request = f.request("app", spec());
    let view = f.ledger.submit_job(&f.dev, None, &request).unwrap();
    assert_eq!(view.phase, JobPhase::Queued);
    assert_eq!(view.project_name, "app");
    assert_eq!(view.principal_id, f.dev);
    assert_eq!(view.recipe, "build");
    assert_eq!(view.envelope, request.spec.envelope);
    assert!(view.outcome.is_none());
    assert!(!view.cancel_requested);
    assert!(view.attempts.is_empty());
    assert!(view.spec.is_none(), "the spec is only returned by `job`");
    assert_eq!(view.created_at, f.now());

    let full = f.ledger.job(&view.id).unwrap();
    assert_eq!(full.spec.as_ref(), Some(&request.spec));
    assert_eq!(f.job_event_kinds(&view.id), ["job.queued"]);
    let newest = f.ledger.last_event_seq().unwrap();
    assert_eq!(full.last_event, newest);
}

#[test]
fn workspace_cache_status_requires_an_observed_mount() {
    use crate::common::{scope, usage};
    use bella_core::api::CacheStatus;
    use bella_core::job::CacheMount;
    use bella_core::protocol::AttemptEvent;

    let f = fixture();
    let mut build = spec();
    build.caches.push(CacheMount {
        name: "target".into(),
        path: "target".into(),
        scope: Default::default(),
        mode: Default::default(),
        env: None,
    });
    let request = f.request("app", build);
    let submit = || f.ledger.submit_job(&f.dev, None, &request).unwrap();

    let cancelled = submit();
    assert_eq!(cancelled.cache_status, None);
    assert_eq!(f.ledger.job(&cancelled.id).unwrap().cache_status, None);
    f.ledger.request_cancel(&cancelled.id).unwrap();
    let listed = f.ledger.list_jobs(&ListJobsQuery::default()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].outcome, Some(Outcome::Cancelled));
    assert_eq!(listed[0].cache_status, None);

    let worker = f.machine("builder");
    let job = submit();
    let attempt = f.start(&job.id, &worker);
    assert_eq!(f.ledger.job(&job.id).unwrap().cache_status, None);
    let mut observed = usage();
    observed.cold_caches.push("target".into());
    f.events(
        &attempt,
        1,
        vec![
            AttemptEvent::Preparing,
            AttemptEvent::Started { scope: scope() },
            AttemptEvent::Exited {
                outcome: Outcome::Succeeded,
                usage: observed,
            },
        ],
    );
    assert_eq!(
        f.ledger.job(&job.id).unwrap().cache_status,
        Some(CacheStatus::ColdCache)
    );
}

#[test]
fn active_dependency_reports_follow_queue_membership() {
    use bella_core::api::FindingKind;
    use bella_core::job::MachineBlocker;

    let f = fixture();
    let worker = f.machine("equipped");
    let warning = MachineBlocker {
        machine: "other".into(),
        code: QueueReasonCode::MissingCapability,
        message: "pnpm is missing".into(),
        permanent: true,
    };
    let job = f
        .ledger
        .submit_with_warnings(&f.dev, None, &f.request("app", spec()), &[warning])
        .unwrap();
    let active_warning = || {
        f.ledger.reports().unwrap().findings.iter().any(|finding| {
            finding.job_id == job.id && finding.kind == FindingKind::MissingDependency
        })
    };
    assert!(active_warning());
    let attempt = f.offer(&job.id, &worker);
    assert!(!active_warning());
    assert_eq!(
        f.ledger.job(&job.id).unwrap().dependency_warnings,
        job.dependency_warnings
    );

    f.ledger.revoke_offer(&attempt, "offer expired").unwrap();
    assert!(active_warning());
    f.ledger
        .update_dependency_warnings(&[(job.id.clone(), vec![])])
        .unwrap();
    assert!(!active_warning());
}

#[test]
fn the_same_key_and_request_return_the_same_job() {
    let f = fixture();
    let request = f.request("app", spec());
    let first = f
        .ledger
        .submit_job(&f.dev, Some("key-1"), &request)
        .unwrap();
    let events = f.ledger.last_event_seq().unwrap();
    f.advance_secs(30);
    let second = f
        .ledger
        .submit_job(&f.dev, Some("key-1"), &request)
        .unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(second.created_at, first.created_at);
    assert_eq!(f.ledger.job_counts().unwrap().queued, 1);
    assert_eq!(f.ledger.last_event_seq().unwrap(), events, "no new event");

    // A different key, or no key, is a different job.
    let other = f
        .ledger
        .submit_job(&f.dev, Some("key-2"), &request)
        .unwrap();
    assert_ne!(other.id, first.id);
    let unkeyed = f.ledger.submit_job(&f.dev, None, &request).unwrap();
    assert_ne!(unkeyed.id, first.id);
    assert_eq!(f.ledger.job_counts().unwrap().queued, 3);
}

#[test]
fn the_same_key_with_a_different_request_is_an_error() {
    let f = fixture();
    let request = f.request("app", spec());
    let first = f
        .ledger
        .submit_job(&f.dev, Some("key-1"), &request)
        .unwrap();

    let mut changed = request.clone();
    changed.spec.timeout_secs += 1;
    let error = f
        .ledger
        .submit_job(&f.dev, Some("key-1"), &changed)
        .unwrap_err();
    assert!(matches!(&error, LedgerError::IdempotencyMismatch { key } if key == "key-1"));
    assert_eq!(error.code(), ErrorCode::IdempotencyMismatch);
    assert_eq!(f.ledger.job_counts().unwrap().queued, 1);

    // Keys belong to the principal that used them.
    let other = f
        .ledger
        .create_principal("other", Role::Developer, "hash-of-other-token")
        .unwrap()
        .id;
    let theirs = f
        .ledger
        .submit_job(&other, Some("key-1"), &changed)
        .unwrap();
    assert_ne!(theirs.id, first.id);

    // The original request still resolves to the original job, even after
    // that job has moved on.
    f.ledger.request_cancel(&first.id).unwrap();
    let replay = f
        .ledger
        .submit_job(&f.dev, Some("key-1"), &request)
        .unwrap();
    assert_eq!(replay.id, first.id);
    assert_eq!(replay.phase, JobPhase::Finished);
}

#[test]
fn submission_validates_what_it_depends_on() {
    let f = fixture();
    let mut request = f.request("app", spec());

    let mut unknown_snapshot = request.clone();
    unknown_snapshot.snapshot_id = SnapshotId(Digest::of_bytes(b"never registered"));
    let error = f
        .ledger
        .submit_job(&f.dev, None, &unknown_snapshot)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFound);

    let mut no_steps = request.clone();
    no_steps.spec.steps.clear();
    assert!(matches!(
        f.ledger.submit_job(&f.dev, None, &no_steps),
        Err(LedgerError::Invalid(_))
    ));

    let mut bad_envelope = request.clone();
    bad_envelope.spec.envelope.initial = vector(64_000, 1);
    assert!(matches!(
        f.ledger.submit_job(&f.dev, None, &bad_envelope),
        Err(LedgerError::Invalid(_))
    ));

    assert!(matches!(
        f.ledger.submit_job(&f.dev, Some(""), &request),
        Err(LedgerError::Invalid(_))
    ));

    // Urgent work needs a project that allows it.
    request.spec.priority = Priority::Urgent;
    let error = f.ledger.submit_job(&f.dev, None, &request).unwrap_err();
    assert_eq!(error.code(), ErrorCode::PolicyDenied);
    let allowing = ProjectPolicy {
        allow_urgent: true,
        ..ProjectPolicy::default()
    };
    f.ledger
        .update_project_policy(&f.admin, "app", &allowing)
        .unwrap();
    let urgent = f.ledger.submit_job(&f.dev, None, &request).unwrap();
    assert_eq!(urgent.priority, Priority::Urgent);

    // A revoked principal submits nothing.
    f.ledger.revoke_principal(&f.dev).unwrap();
    let error = f.ledger.submit_job(&f.dev, None, &request).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unauthorized);
    assert_eq!(f.ledger.job_counts().unwrap().queued, 1);
}

/// A01: 120 submissions from 16 threads, with distinct and repeated
/// idempotency keys, create exactly one job per key and no duplicate ids;
/// a storm of offers for those jobs never over-reserves a machine.
#[test]
fn a01_concurrent_submissions_and_offers_stay_consistent() {
    const THREADS: usize = 16;
    const SUBMISSIONS: usize = 120;
    const KEYS: usize = 40;

    let f = fixture();
    let request = f.request("app", spec());
    let machines = [f.machine("alpha"), f.machine("beta")];
    let by_key: Mutex<BTreeMap<usize, BTreeSet<JobId>>> = Mutex::new(BTreeMap::new());
    let barrier = Barrier::new(THREADS);

    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (f, request, by_key, barrier) = (&f, &request, &by_key, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for n in (thread..SUBMISSIONS).step_by(THREADS) {
                    let key = n % KEYS;
                    let job = f
                        .ledger
                        .submit_job(&f.dev, Some(&format!("key-{key}")), request)
                        .unwrap();
                    by_key
                        .lock()
                        .unwrap()
                        .entry(key)
                        .or_default()
                        .insert(job.id);
                }
            });
        }
    });

    let by_key = by_key.into_inner().unwrap();
    assert_eq!(by_key.len(), KEYS);
    let mut ids = BTreeSet::new();
    for (key, jobs) in &by_key {
        assert_eq!(jobs.len(), 1, "key {key} produced {} jobs", jobs.len());
        ids.extend(jobs.iter().cloned());
    }
    assert_eq!(ids.len(), KEYS, "no job id is shared between keys");
    assert_eq!(f.ledger.job_counts().unwrap().queued, KEYS as u32);
    assert_eq!(f.ledger.queued_jobs(1000).unwrap().len(), KEYS);

    // Every thread tries to place every job on both machines at once. Each
    // machine has room for four 2-CPU, 4 GiB reservations.
    let jobs: Vec<JobId> = ids.into_iter().collect();
    let reservation = vector(2000, 4);
    let granted = Mutex::new(Vec::new());
    let barrier = Barrier::new(THREADS);
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (f, jobs, machines, reservation, granted, barrier) =
                (&f, &jobs, &machines, &reservation, &granted, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for (index, job) in jobs.iter().enumerate() {
                    let machine = &machines[(index + thread) % machines.len()];
                    let offer = f.ledger.create_offer(
                        job,
                        machine,
                        reservation,
                        &capacity(),
                        None,
                        f.expiry(),
                    );
                    match offer {
                        Ok(offer) => granted.lock().unwrap().push((job.clone(), offer)),
                        Err(
                            LedgerError::Capacity { .. }
                            | LedgerError::InvalidState(_)
                            | LedgerError::UnresolvedAttempt { .. },
                        ) => {}
                        Err(other) => panic!("unexpected offer error: {other}"),
                    }
                }
            });
        }
    });

    let granted = granted.into_inner().unwrap();
    assert_eq!(granted.len(), 8, "two machines, four reservations each");
    let offered_jobs: BTreeSet<&JobId> = granted.iter().map(|(job, _)| job).collect();
    assert_eq!(offered_jobs.len(), 8, "no job was offered twice");
    for machine in &machines {
        let view = f.ledger.machine_view(machine).unwrap();
        assert_eq!(view.reserved, vector(8000, 16));
        assert!(view.reserved.fits_within(&capacity()));
        assert_eq!(view.attempts.len(), 4);
    }
    for (job, offer) in &granted {
        assert_eq!(offer.attempt.generation, 1);
        assert_eq!(f.ledger.job_attempts(job).unwrap().len(), 1);
    }
    let counts = f.ledger.job_counts().unwrap();
    assert_eq!((counts.offered, counts.queued), (8, KEYS as u32 - 8));
}

#[test]
fn jobs_are_listed_by_project_session_and_activity() {
    let f = fixture();
    let session = SessionId::generate();
    let mut request = f.request("app", spec());
    request.session = Some(SessionInfo {
        id: session.clone(),
        label: Some("fix the build".into()),
        agent: Some("claude".into()),
        origin_machine: None,
        thread_ref: None,
    });
    let in_session = f.ledger.submit_job(&f.dev, None, &request).unwrap();
    assert_eq!(in_session.session, request.session);
    let app = f.submit("app");
    let lib = f.submit("lib");
    f.ledger.request_cancel(&app).unwrap();

    let ids = |query: ListJobsQuery| -> Vec<JobId> {
        f.ledger
            .list_jobs(&query)
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect()
    };
    // Newest first.
    assert_eq!(
        ids(ListJobsQuery::default()),
        [lib.clone(), app.clone(), in_session.id.clone()]
    );
    let by_project = ListJobsQuery {
        project: Some("app".into()),
        ..ListJobsQuery::default()
    };
    assert_eq!(ids(by_project), [app.clone(), in_session.id.clone()]);
    let by_session = ListJobsQuery {
        session: Some(session),
        ..ListJobsQuery::default()
    };
    assert_eq!(ids(by_session), std::slice::from_ref(&in_session.id));
    let active = ListJobsQuery {
        active: Some(true),
        ..ListJobsQuery::default()
    };
    assert_eq!(ids(active), [lib.clone(), in_session.id.clone()]);
    let limited = ListJobsQuery {
        limit: Some(1),
        ..ListJobsQuery::default()
    };
    assert_eq!(ids(limited), [lib]);
    let unknown = ListJobsQuery {
        project: Some("nothing".into()),
        ..ListJobsQuery::default()
    };
    assert!(ids(unknown).is_empty());
    assert!(matches!(
        f.ledger.job(&JobId::generate()),
        Err(LedgerError::NotFound(_))
    ));
}

#[test]
fn the_queue_is_in_submission_order_with_project_shares() {
    let f = fixture();
    let machine = f.machine("builder");
    let first = f.submit("app");
    f.advance_secs(10);
    let second = f.submit("lib");
    f.advance_secs(10);
    let third = f.submit("app");
    let running = f.submit("app");
    f.ledger
        .create_offer(
            &running,
            &machine,
            &vector(2000, 4),
            &capacity(),
            None,
            f.expiry(),
        )
        .unwrap();
    f.ledger
        .update_project_policy(
            &f.admin,
            "lib",
            &ProjectPolicy {
                weight: 300,
                ..ProjectPolicy::default()
            },
        )
        .unwrap();

    let queue = f.ledger.queue_view().unwrap();
    let (with_warnings, summaries) = f.ledger.queue_view_with_warning_summaries().unwrap();
    assert_eq!(with_warnings, queue);
    assert_eq!(summaries, f.ledger.advisor_summaries().unwrap());
    assert_eq!(
        summaries
            .into_iter()
            .filter(|job| job.queued())
            .collect::<Vec<_>>(),
        f.ledger.queued_warning_summaries().unwrap()
    );
    let order: Vec<_> = queue
        .entries
        .iter()
        .map(|e| (e.position, e.job.id.clone()))
        .collect();
    assert_eq!(order, [(1, first.clone()), (2, second.clone()), (3, third)]);
    assert_eq!(queue.entries[0].waiting_ms, 20_000);
    assert_eq!(queue.entries[1].waiting_ms, 10_000);

    let shares: BTreeMap<_, _> = queue.shares.iter().map(|s| (s.name.as_str(), s)).collect();
    assert_eq!(shares.len(), 2);
    assert_eq!((shares["app"].queued, shares["app"].running), (2, 1));
    assert_eq!(shares["app"].weight, 100);
    assert_eq!(shares["app"].reserved, vector(2000, 4));
    assert_eq!((shares["lib"].queued, shares["lib"].running), (1, 0));
    assert_eq!(shares["lib"].weight, 300);
    assert!(shares["lib"].reserved.is_zero());

    let queued = f.ledger.queued_jobs(2).unwrap();
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].job_id, first);
    assert_eq!(queued[0].project_name, "app");
    assert_eq!(queued[0].started_attempts, 0);
    assert!(queued[0].last_machine.is_none());
    assert!(queued[0].submit_seq < queued[1].submit_seq);
    assert_eq!(queued[1].job_id, second);
    assert_eq!(queued[0].spec, spec());

    let overview = f.ledger.fleet_overview("0.1.0", false).unwrap();
    assert_eq!(overview.fleet_id, *f.ledger.fleet_id());
    assert_eq!(overview.controller_epoch, 1);
    assert_eq!(overview.server_time, f.now());
    assert_eq!(overview.machines.len(), 1);
    assert_eq!(
        (overview.queued, overview.running, overview.environments),
        (3, 0, 0)
    );
}

#[test]
fn queue_reasons_apply_only_to_queued_jobs() {
    let f = fixture();
    let machine = f.machine("builder");
    let waiting = f.submit("app");
    let offered = f.submit("app");
    f.offer(&offered, &machine);
    let reason = QueueReason::new(QueueReasonCode::WaitingForCapacity, "all machines are busy");

    assert!(f.ledger.set_queue_reason(&waiting, &reason).unwrap());
    assert!(!f.ledger.set_queue_reason(&offered, &reason).unwrap());
    assert_eq!(
        f.ledger.job(&waiting).unwrap().queue_reason,
        Some(reason.clone())
    );
    assert!(f.ledger.job(&offered).unwrap().queue_reason.is_none());
    let updated = f
        .ledger
        .set_queue_reasons(&[(waiting.clone(), reason.clone()), (offered, reason)])
        .unwrap();
    assert_eq!(updated, 1);

    // The reason goes away when the job leaves the queue.
    f.offer(&waiting, &machine);
    assert!(f.ledger.job(&waiting).unwrap().queue_reason.is_none());
}

#[test]
fn counts_follow_the_phases() {
    let f = fixture();
    let machine = f.machine("builder");
    let jobs: Vec<_> = (0..5).map(|_| f.submit("app")).collect();
    f.offer(&jobs[0], &machine);
    let running = f.start(&jobs[1], &machine);
    f.events(
        &running,
        1,
        vec![bella_core::protocol::AttemptEvent::Preparing],
    );
    let done = f.start(&jobs[2], &machine);
    f.finish(&done, Outcome::Succeeded);
    f.ledger.request_cancel(&jobs[3]).unwrap();

    let counts = f.ledger.job_counts().unwrap();
    assert_eq!(counts.queued, 1);
    assert_eq!(counts.offered, 1);
    assert_eq!(counts.preparing, 1);
    assert_eq!(counts.finished, 2);
    assert_eq!(counts.active(), 2);
    assert_eq!(f.ledger.fleet_overview("0.1.0", true).unwrap().running, 1);
}

#[test]
fn component_cache_requires_matching_opt_in_and_released_success() {
    use bella_core::api::SubmissionKind;
    let f = fixture();
    let mut req = f.request("project-a", spec());
    req.cache_context = Some("locked-toolchain-v1".into());
    let put = |r: &bella_core::api::SubmitJobRequest| f.ledger.submit_job(&f.dev, None, r).unwrap();
    let original = put(&req);
    let other = put(&req);
    assert_ne!(original.id, other.id);
    let m = f.machine("builder");
    let a = f.start(&original.id, &m);
    f.finish(&a, Outcome::Succeeded);
    let reused = f
        .ledger
        .submit_job(&f.dev, Some("cache-hit"), &req)
        .unwrap();
    assert_eq!(reused.id, original.id);
    assert_eq!(reused.submission, Some(SubmissionKind::ReusedSuccess));
    assert_eq!(
        f.ledger
            .submit_job(&f.dev, Some("cache-hit"), &req)
            .unwrap()
            .submission,
        Some(SubmissionKind::ReplayedRequest)
    );
    let mut changed = req.clone();
    changed.cache_context = None;
    assert_ne!(put(&changed).id, original.id);
    changed.cache_context = Some("new-toolchain".into());
    assert_ne!(put(&changed).id, original.id);
    changed = req.clone();
    changed.project = "project-b".into();
    assert_ne!(put(&changed).id, original.id);
    changed = req.clone();
    changed.spec.env.insert("TARGET".into(), "other".into());
    assert_ne!(put(&changed).id, original.id);
    assert!(
        f.job_event_kinds(&original.id)
            .iter()
            .any(|kind| kind == "job.result_reused")
    );
    // Finish on the same clock tick. Ledger event order still invalidates the earlier green.
    let b = f.start(&other.id, &m);
    f.finish(
        &b,
        Outcome::Failed {
            step: None,
            exit_code: Some(1),
        },
    );
    assert_eq!(put(&req).submission, Some(SubmissionKind::Created));
}

/// A11: a replacement can cancel only a known earlier job of the same principal, session and target.
#[test]
fn a11_session_replacement_checks_ownership_order_and_consumers() {
    use bella_core::SessionId;
    use bella_core::api::{SessionCancellation, SessionInfo};
    let f = fixture();
    let mut r = f.request("app", spec());
    let session = SessionId::generate();
    r.session = Some(SessionInfo {
        id: session.clone(),
        label: None,
        agent: None,
        origin_machine: None,
        thread_ref: None,
    });
    let send =
        |r: &bella_core::api::SubmitJobRequest| f.ledger.submit_job(&f.dev, None, r).unwrap().id;
    let old = send(&r);
    let newer = send(&r);
    let mut guard = SessionCancellation {
        build_key: None,
        session_id: session,
        replacement: Some(newer.clone()),
        confirmed_no_consumers: false,
    };
    let cancel = |job: &JobId, guard: &SessionCancellation| {
        f.ledger.cancel_for_principal(job, &f.dev, Some(guard))
    };
    assert!(cancel(&old, &guard).is_err());
    guard.confirmed_no_consumers = true;
    guard.replacement = Some(old.clone());
    assert!(cancel(&newer, &guard).is_err());
    r.session.as_mut().unwrap().id = SessionId::generate();
    guard.replacement = Some(send(&r));
    assert!(cancel(&old, &guard).is_err());
    assert!(!f.ledger.job(&old).unwrap().cancel_requested);
    guard.replacement = Some(newer.clone());
    cancel(&old, &guard).unwrap();
    assert_eq!(
        f.ledger.job(&old).unwrap().outcome,
        Some(Outcome::Cancelled)
    );
    assert!(!f.ledger.job(&newer).unwrap().cancel_requested);
}

#[test]
fn a11_session_replacement_allows_matching_adhoc_and_rejects_unrelated_command() {
    use bella_core::SessionId;
    use bella_core::api::{SessionCancellation, SessionInfo};
    use bella_core::job::CommandSpec;
    use bella_core::resources::ResourceEnvelope;
    let f = fixture();
    let session = SessionId::generate();
    let make_req = |cmd: &str, mem_gib: u64| {
        let mut s = spec();
        s.recipe = "(ad-hoc)".into();
        s.steps[0].command = CommandSpec::Argv {
            argv: vec![cmd.into()],
        };
        s.envelope = ResourceEnvelope::fixed(vector(2000, mem_gib));
        let mut r = f.request("app", s);
        r.session = Some(SessionInfo {
            id: session.clone(),
            label: None,
            agent: None,
            origin_machine: None,
            thread_ref: None,
        });
        r
    };
    let send =
        |r: &bella_core::api::SubmitJobRequest| f.ledger.submit_job(&f.dev, None, r).unwrap().id;
    let old = send(&make_req("pnpm check", 6));
    let unrelated = send(&make_req("pnpm e2e", 6));
    let mut diff_job_env = make_req("pnpm check", 4);
    diff_job_env
        .spec
        .env
        .insert("TARGET".into(), "mobile".into());
    let different_job_env = send(&diff_job_env);
    let mut diff_step_env = make_req("pnpm check", 4);
    diff_step_env.spec.steps[0]
        .env
        .insert("MODE".into(), "release".into());
    let different_step_env = send(&diff_step_env);
    let mut diff_compat = make_req("pnpm check", 4);
    diff_compat
        .spec
        .compatibility
        .requires
        .push(bella_core::platform::CapabilityRequirement {
            name: "docker".into(),
            version: None,
            attributes: Default::default(),
        });
    let different_compat = send(&diff_compat);
    let newer_resized = send(&make_req("pnpm check", 4));

    let cancel = |job: &JobId, replacement: &JobId, confirmed: bool| {
        let guard = SessionCancellation {
            build_key: None,
            session_id: session.clone(),
            replacement: Some(replacement.clone()),
            confirmed_no_consumers: confirmed,
        };
        f.ledger.cancel_for_principal(job, &f.dev, Some(&guard))
    };

    // Unconfirmed consumers, unrelated commands, or execution-affecting env /
    // compatibility changes are refused as replacements.
    assert!(cancel(&old, &newer_resized, false).is_err());
    assert!(cancel(&old, &unrelated, true).is_err());
    assert!(cancel(&old, &different_job_env, true).is_err());
    assert!(cancel(&old, &different_step_env, true).is_err());
    assert!(cancel(&old, &different_compat, true).is_err());
    assert!(!f.ledger.job(&old).unwrap().cancel_requested);

    // Same ad-hoc command from the same session cancels the superseded job,
    // even when resource reservations were adjusted on the replacement.
    cancel(&old, &newer_resized, true).unwrap();
    assert_eq!(
        f.ledger.job(&old).unwrap().outcome,
        Some(Outcome::Cancelled)
    );
    assert!(!f.ledger.job(&newer_resized).unwrap().cancel_requested);
}

#[test]
fn fresh_failure_invalidates_a_green_for_the_same_execution() {
    let f = fixture();
    let mut r = f.request("app", spec());
    r.cache_context = Some("locked".into());
    let send =
        |r: &bella_core::api::SubmitJobRequest| f.ledger.submit_job(&f.dev, None, r).unwrap().id;
    let green = send(&r);
    let m = f.machine("worker");
    f.finish(&f.start(&green, &m), Outcome::Succeeded);
    let mut fresh = r.clone();
    fresh.cache_context = None;
    let failed = send(&fresh);
    f.finish(
        &f.start(&failed, &m),
        Outcome::Failed {
            step: None,
            exit_code: Some(1),
        },
    );
    assert_ne!(send(&r), green);
}

#[test]
fn a11_plain_cancel_after_reconnect_requires_authenticated_ownership() {
    use bella_core::api::{Role, SessionCancellation};
    let f = fixture();
    let old = f.submit("app");
    let other = f
        .ledger
        .create_principal("other", Role::Developer, "other-hash")
        .unwrap();
    let guard = SessionCancellation {
        build_key: None,
        session_id: bella_core::SessionId::generate(),
        replacement: None,
        confirmed_no_consumers: false,
    };
    assert!(
        f.ledger
            .cancel_for_principal(&old, &other.id, None)
            .is_err()
    );
    assert!(
        f.ledger
            .cancel_for_principal(&old, &other.id, Some(&guard))
            .is_err()
    );
    assert!(!f.ledger.job(&old).unwrap().cancel_requested);
    f.ledger
        .cancel_for_principal(&old, &f.dev, Some(&guard))
        .unwrap();
    assert_eq!(
        f.ledger.job(&old).unwrap().outcome,
        Some(Outcome::Cancelled)
    );
}

/// A21: retry a partly accepted component selection after the MCP process restarts.
#[test]
fn a21_component_retry_keeps_the_original_job_and_its_owner_session() {
    use bella_core::api::{BuildClaim, SessionInfo, SubmissionKind};
    let f = fixture();
    let mut request = f.request("site", spec());
    request.build = Some(BuildClaim {
        imports: vec![],
        share: false,
        key: "component-set-1".into(),
        digest: bella_core::Digest::of_bytes(b"source and selection"),
    });
    let mut session = SessionInfo {
        id: bella_core::SessionId::generate(),
        label: None,
        agent: None,
        origin_machine: None,
        thread_ref: None,
    };
    request.session = Some(session.clone());
    let submit =
        |r: &bella_core::api::SubmitJobRequest, key| f.ledger.submit_job(&f.dev, Some(key), r);
    let original = submit(&request, "part-1").unwrap();
    session.id = bella_core::SessionId::generate();
    request.session = Some(session);
    let resumed = submit(&request, "part-1").unwrap();
    assert_eq!(resumed.id, original.id);
    assert_eq!(resumed.session, original.session);
    assert_eq!(resumed.submission, Some(SubmissionKind::ReplayedRequest));
    request.build.as_mut().unwrap().digest = bella_core::Digest::of_bytes(b"other source");
    assert!(submit(&request, "part-2").is_err());
    assert_eq!(f.ledger.list_jobs(&Default::default()).unwrap().len(), 1);
}

#[test]
fn changed_worker_inventory_requires_a_new_execution() {
    let f = fixture();
    let mut r = f.request("app", spec());
    r.cache_context = Some("pinned".into());
    let put = || f.ledger.submit_job(&f.dev, None, &r).unwrap().id;
    let first = put();
    let worker = f.machine("builder");
    f.finish(&f.start(&first, &worker), Outcome::Succeeded);
    assert_eq!(put(), first);
    let mut inventory = f.ledger.machine_view(&worker).unwrap().inventory;
    inventory.worker_version.push_str("-upgrade");
    f.ledger.update_inventory(&worker, &inventory).unwrap();
    assert_ne!(put(), first);
}

#[test]
fn a11_shared_build_detaches_one_consumer_at_a_time() {
    use bella_core::api::{BuildClaim, SessionCancellation, SubmissionKind};
    let f = fixture();
    let mut r = f.request("app", spec());
    r.cache_context = Some("pinned".into());
    let send = |key: &str| {
        let mut req = r.clone();
        req.build = Some(BuildClaim {
            key: key.into(),
            digest: Digest::of_bytes(key.as_bytes()),
            imports: vec![],
            share: true,
        });
        f.ledger.submit_job(&f.dev, Some(key), &req).unwrap()
    };
    let first = send("build-111");
    let second = send("build-222");
    assert_eq!(first.id, second.id);
    assert_eq!(second.submission, Some(SubmissionKind::JoinedRunning));
    assert_ne!(f.ledger.submit_job(&f.dev, None, &r).unwrap().id, first.id);
    assert!(
        f.ledger
            .cancel_for_principal(&first.id, &f.dev, None)
            .is_err()
    );
    let detach = |key: &str| {
        f.ledger.cancel_for_principal(
            &first.id,
            &f.dev,
            Some(&SessionCancellation {
                build_key: Some(key.into()),
                session_id: SessionId::generate(),
                replacement: None,
                confirmed_no_consumers: false,
            }),
        )
    };
    assert!(detach("build-333").is_err());
    detach("build-111").unwrap();
    detach("build-111").unwrap();
    assert_eq!(f.ledger.job(&first.id).unwrap().phase, JobPhase::Queued);
    detach("build-222").unwrap();
    assert_eq!(
        f.ledger.job(&first.id).unwrap().outcome,
        Some(Outcome::Cancelled)
    );
}

#[test]
fn a21_inputs_gate_the_transaction_and_survive_a_client_disconnect() {
    use bella_core::api::{ArtifactInput, BuildClaim};
    let f = fixture();
    let worker = f.machine("builder");
    let source = f.submit("app");
    let mut req = f.request("app", spec());
    req.spec.source_lan_only = true;
    req.build = Some(BuildClaim {
        key: "agent-join".into(),
        digest: Digest::of_bytes(b"task"),
        share: false,
        imports: vec![ArtifactInput {
            job_id: source.clone(),
            path: "one.o".into(),
        }],
    });
    let other = f
        .ledger
        .create_principal("other-user", Role::Developer, "new-hash")
        .unwrap();
    assert!(f.ledger.submit_job(&other.id, None, &req).is_err());
    let consumer = f.ledger.submit_job(&f.dev, Some("link"), &req).unwrap();
    assert!(f.ledger.pending_inputs().unwrap().is_empty());
    assert!(
        f.try_offer(&consumer.id, &worker, &vector(1000, 1))
            .is_err()
    );
    assert_eq!(f.ledger.queued_jobs(100).unwrap().len(), 1);
    f.ledger.request_cancel(&source).unwrap();
    let pending = f.ledger.pending_inputs().unwrap().pop().unwrap();
    assert!(
        f.ledger
            .resolve_inputs(&pending, Ok(consumer.snapshot_id))
            .is_err()
    );
    f.ledger
        .resolve_inputs(&pending, Err("producer cancelled".into()))
        .unwrap();
    let job = f.ledger.job(&consumer.id).unwrap();
    assert!(matches!(job.outcome, Some(Outcome::Rejected { .. })));
    assert!(job.attempts.is_empty());
}

#[test]
fn queue_backlog_reports_scope_to_thread_and_snapshot() {
    use bella_core::api::FindingKind;
    use bella_core::job::CommandSpec;

    let f = fixture();
    let make_session = |sid: &str, thread: Option<&str>| SessionInfo {
        id: SessionId::derive(sid.as_bytes()),
        label: None,
        agent: Some("mcp".into()),
        origin_machine: Some("Minis".into()),
        thread_ref: thread.map(str::to_string),
    };

    // Three independent threads queuing the same `check` recipe must NOT trigger backlog findings.
    for i in 0..3 {
        let mut s = spec();
        s.recipe = "check".into();
        let mut req = f.request("erp", s);
        req.snapshot_id = f.snapshot("erp", &format!("pr-{i}"));
        req.session = Some(make_session(
            &format!("ses-{i}"),
            Some(&format!("t3:thread-{i}")),
        ));
        f.ledger.submit_job(&f.dev, None, &req).unwrap();
        f.advance_secs(5);
    }
    let backlog_findings = || {
        f.ledger
            .reports()
            .unwrap()
            .findings
            .into_iter()
            .filter(|finding| finding.kind == FindingKind::ProjectQueueBacklog)
            .collect::<Vec<_>>()
    };
    assert!(
        backlog_findings().is_empty(),
        "independent threads should not trigger backlog findings"
    );

    // Parallel ad-hoc jobs from one thread on the SAME snapshot do not trigger.
    let same_snap = f.snapshot("erp", "adhoc-snap-1");
    for _ in 0..2 {
        let mut s = spec();
        s.recipe = "(ad-hoc)".into();
        let mut req = f.request("erp", s);
        req.snapshot_id = same_snap.clone();
        req.session = Some(make_session("ses-ah", Some("t3:thread-ah")));
        f.ledger.submit_job(&f.dev, None, &req).unwrap();
        f.advance_secs(5);
    }
    assert!(
        backlog_findings().is_empty(),
        "same-snapshot ad-hoc commands should not trigger backlog findings"
    );

    // Thread-0 reconnects with a new session ID and queues a second `check` on a newer snapshot.
    let mut s = spec();
    s.recipe = "check".into();
    let mut req = f.request("erp", s);
    req.snapshot_id = f.snapshot("erp", "pr-0-v2");
    req.session = Some(make_session("ses-0-reconnected", Some("t3:thread-0")));
    f.ledger.submit_job(&f.dev, None, &req).unwrap();
    f.advance_secs(5);

    let findings = backlog_findings();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].recipe, "check");

    let mut unrelated = spec();
    unrelated.recipe = "(ad-hoc)".into();
    unrelated.steps[0].command = CommandSpec::Argv {
        argv: vec!["another-command".into()],
    };
    let mut req = f.request("erp", unrelated);
    req.snapshot_id = f.snapshot("erp", "adhoc-unrelated-snap");
    req.session = Some(make_session("ses-ah", Some("t3:thread-ah")));
    let unrelated_job = f.ledger.submit_job(&f.dev, None, &req).unwrap();
    f.advance_secs(5);
    assert_eq!(backlog_findings().len(), 1);

    // Repeat the original command on a newer snapshot.
    let mut repeated = spec();
    repeated.recipe = "(ad-hoc)".into();
    let mut req = f.request("erp", repeated);
    req.snapshot_id = f.snapshot("erp", "adhoc-snap-2");
    req.session = Some(make_session("ses-ah", Some("t3:thread-ah")));
    f.ledger.submit_job(&f.dev, None, &req).unwrap();

    let findings = backlog_findings();
    assert_eq!(findings.len(), 2, "{findings:?}");
    let adhoc = findings
        .iter()
        .find(|finding| finding.recipe == "(ad-hoc)")
        .unwrap();
    assert!(!adhoc.message.contains(unrelated_job.id.as_str()));
}

#[test]
fn queued_snapshots_excludes_unresolved_distributed_inputs_before_limit() {
    use bella_core::api::{ArtifactInput, BuildClaim};

    let f = fixture();
    let worker = f.machine("builder");
    let producer = f.submit("app");

    // Consumer queued immediately after producer (lower seq than `independent`),
    // waiting on an unresolved distributed build input from `producer`.
    let mut consumer_spec = spec();
    consumer_spec.source_lan_only = true;
    let mut req = f.request("app", consumer_spec);
    req.build = Some(BuildClaim {
        key: "consumer-build".into(),
        digest: Digest::of_bytes(b"consumer"),
        share: false,
        imports: vec![ArtifactInput {
            job_id: producer.clone(),
            path: "out/lib.a".into(),
        }],
    });
    let consumer = f.ledger.submit_job(&f.dev, Some("consumer"), &req).unwrap();

    // Independent job queued AFTER the blocked consumer.
    let independent = f.submit("app");

    // With limit = 2 (smaller than 3 total queued rows), `consumer` must be
    // excluded BEFORE `LIMIT` so both `producer` and `independent` appear.
    let snap = f.ledger.scheduler_snapshot(Some(2)).unwrap();
    let ids: Vec<_> = snap.queued.iter().map(|j| j.job_id.clone()).collect();
    assert_eq!(ids, vec![producer.clone(), independent.clone()]);
    assert!(!ids.contains(&consumer.id));

    // Even after `producer` is offered (leaving `consumer` at the lowest seq
    // among queued rows), `LIMIT 1` must return `independent`, never an empty
    // list caused by `consumer` consuming the single LIMIT slot.
    f.try_offer(&producer, &worker, &vector(1000, 1)).unwrap();
    let snap_after = f.ledger.scheduler_snapshot(Some(1)).unwrap();
    let ids_after: Vec<_> = snap_after.queued.iter().map(|j| j.job_id.clone()).collect();
    assert_eq!(ids_after, vec![independent]);
}

#[test]
fn daemon_delegated_jobs_set_flag_on_views_and_skip_uncached_report() {
    use crate::common::scope;
    use bella_core::api::{FindingKind, ListJobsQuery};
    use bella_core::platform::CapabilityRequirement;
    use bella_core::protocol::AttemptEvent;
    use std::collections::BTreeMap;

    let f = fixture();
    let machine = f.machine("builder-linux");

    // 1. Docker-backed job running >= 15 min without workspace caches.
    let mut docker_spec = spec();
    docker_spec.recipe = "prod-image-web".into();
    docker_spec
        .compatibility
        .requires
        .push(CapabilityRequirement {
            name: "docker".into(),
            version: None,
            attributes: BTreeMap::new(),
        });
    let docker_req = f.request("nessie", docker_spec);
    let docker_view = f.ledger.submit_job(&f.dev, None, &docker_req).unwrap();
    assert!(docker_view.delegates_to_daemon);

    // Queue view and list view both preserve delegates_to_daemon without loading full specs.
    let queued = f.ledger.queue_view().unwrap();
    assert!(
        queued
            .entries
            .iter()
            .find(|e| e.job.id == docker_view.id)
            .unwrap()
            .job
            .delegates_to_daemon
    );
    let listed = f.ledger.list_jobs(&ListJobsQuery::default()).unwrap();
    assert!(
        listed
            .iter()
            .find(|j| j.id == docker_view.id)
            .unwrap()
            .delegates_to_daemon
    );

    // 2. Plain uncached job running >= 15 min.
    let mut plain_spec = spec();
    plain_spec.recipe = "slow-uncached".into();
    let plain_req = f.request("nessie", plain_spec);
    let plain_view = f.ledger.submit_job(&f.dev, None, &plain_req).unwrap();
    assert!(!plain_view.delegates_to_daemon);

    // Start both jobs on the machine and advance 20 minutes.
    for job_id in [&docker_view.id, &plain_view.id] {
        let attempt = f.start(job_id, &machine);
        f.events(&attempt, 1, vec![AttemptEvent::Started { scope: scope() }]);
    }
    f.advance_secs(20 * 60);

    let uncached_findings: Vec<_> = f
        .ledger
        .reports()
        .unwrap()
        .findings
        .into_iter()
        .filter(|finding| finding.kind == FindingKind::UncachedBuild)
        .collect();
    assert_eq!(uncached_findings.len(), 1, "{uncached_findings:?}");
    assert_eq!(uncached_findings[0].job_id, plain_view.id);
}

#[test]
fn reports_flag_older_executing_job_superseded_by_newer_snapshot_from_same_thread() {
    use bella_core::api::FindingKind;

    let f = fixture();
    let worker = f.machine("minis");
    let make_session = |sid: &str, thread: &str| SessionInfo {
        id: SessionId::derive(sid.as_bytes()),
        label: None,
        agent: Some("mcp".into()),
        origin_machine: Some("Maxis".into()),
        thread_ref: Some(thread.to_string()),
    };

    let backlog_findings = || {
        f.ledger
            .reports()
            .unwrap()
            .findings
            .into_iter()
            .filter(|finding| finding.kind == FindingKind::ProjectQueueBacklog)
            .collect::<Vec<_>>()
    };

    // Start an executing job for thread-A on snap-1.
    let snap1 = f.snapshot("nessie", "android-snap-1");
    let mut s1 = spec();
    s1.recipe = "mobile-android-emulator-app".into();
    let mut req1 = f.request("nessie", s1);
    req1.snapshot_id = snap1.clone();
    req1.session = Some(make_session("ses-a", "t3:thread-a"));
    let older = f.ledger.submit_job(&f.dev, None, &req1).unwrap();
    let att1 = f
        .try_offer(&older.id, &worker, &vector(1000, 1))
        .unwrap()
        .attempt;
    f.accept(&att1);
    f.ledger.commit_start(&att1, f.ledger.epoch()).unwrap();
    f.events(
        &att1,
        1,
        vec![bella_core::protocol::AttemptEvent::Started {
            scope: crate::common::scope(),
        }],
    );
    f.advance_secs(10);

    // Same thread submits a second run on the SAME snapshot (e.g. a variant) -> must NOT flag.
    let mut s_same = spec();
    s_same.recipe = "mobile-android-emulator-app".into();
    let mut req_same = f.request("nessie", s_same);
    req_same.snapshot_id = snap1;
    req_same.session = Some(make_session("ses-a", "t3:thread-a"));
    let same_snap_job = f.ledger.submit_job(&f.dev, None, &req_same).unwrap();
    assert!(
        backlog_findings().is_empty(),
        "same-snapshot concurrent runs must not trigger supersession"
    );

    // Different thread submits on a newer snapshot -> must NOT flag thread-A.
    let mut s_other = spec();
    s_other.recipe = "mobile-android-emulator-app".into();
    let mut req_other = f.request("nessie", s_other);
    req_other.snapshot_id = f.snapshot("nessie", "android-snap-other");
    req_other.session = Some(make_session("ses-b", "t3:thread-b"));
    f.ledger.submit_job(&f.dev, None, &req_other).unwrap();
    assert!(
        backlog_findings().is_empty(),
        "independent threads must not trigger supersession"
    );

    // Clean up same-snap queued job so only `older` (executing) and `newer` remain for thread-A.
    f.ledger.request_cancel(&same_snap_job.id).unwrap();
    f.advance_secs(10);

    // Same thread submits a newer snapshot (queued, then executing) -> MUST flag `older`.
    let mut s2 = spec();
    s2.recipe = "mobile-android-emulator-app".into();
    let mut req2 = f.request("nessie", s2);
    req2.snapshot_id = f.snapshot("nessie", "android-snap-2");
    req2.session = Some(make_session("ses-a", "t3:thread-a"));
    let newer = f.ledger.submit_job(&f.dev, None, &req2).unwrap();

    let findings = backlog_findings();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].job_id, older.id);
    assert_eq!(findings[0].attempt_id.as_ref(), Some(&att1.attempt_id));
    assert_eq!(findings[0].machine, "minis");
    assert!(
        findings[0].message.contains(newer.id.as_str()),
        "finding should name the newer job: {}",
        findings[0].message
    );

    // Even when the newer job also starts executing concurrently, `older` stays flagged.
    let att2 = f
        .try_offer(&newer.id, &worker, &vector(1000, 1))
        .unwrap()
        .attempt;
    f.accept(&att2);
    f.ledger.commit_start(&att2, f.ledger.epoch()).unwrap();
    f.events(
        &att2,
        1,
        vec![bella_core::protocol::AttemptEvent::Started {
            scope: crate::common::scope(),
        }],
    );
    let findings = backlog_findings();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].job_id, older.id);

    // Requesting cancellation on `older` clears the finding.
    f.ledger.request_cancel(&older.id).unwrap();
    assert!(backlog_findings().is_empty());
}

#[test]
fn queue_and_reports_use_the_same_snapshot_after_the_newest_run_starts_first() {
    use bella_core::api::FindingKind;
    use bella_core::protocol::AttemptEvent;
    use bella_ledger::work::group_runs;

    let f = fixture();
    let worker = f.machine("builder");
    let submit = |snapshot| {
        let mut request = f.request("project", spec());
        request.snapshot_id = f.snapshot("project", snapshot);
        f.ledger.submit_job(&f.dev, None, &request).unwrap().id
    };
    let first = submit("a");
    let second = submit("b");
    let latest = submit("a");
    let active = f.start(&latest, &worker);
    f.events(
        &active,
        1,
        vec![AttemptEvent::Started {
            scope: crate::common::scope(),
        }],
    );
    let (queue, summaries) = f.ledger.queue_view_with_warning_summaries().unwrap();
    assert_eq!(
        queue.entries.iter().map(|e| &e.job.id).collect::<Vec<_>>(),
        [&first, &second]
    );
    assert_eq!(summaries, f.ledger.advisor_summaries().unwrap());
    assert_eq!(f.ledger.queued_warning_summaries().unwrap().len(), 2);
    let groups = group_runs(&summaries);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].newest.id, latest);
    let older = groups[0].queued_backlog();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].id, second);
    let findings = f.ledger.reports().unwrap().findings;
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].kind, FindingKind::ProjectQueueBacklog);
    assert_eq!(findings[0].job_id, second);
    assert!(findings[0].message.contains(latest.as_str()));
}
