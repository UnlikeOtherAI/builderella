use super::*;

#[test]
fn detects_project_recipe_queue_backlog_and_names_older_jobs() {
    let older1 = make_job("old1", "Nessie", "mobile-ios-app", "queued", 600_000);
    let older2 = make_job("old2", "Nessie", "mobile-ios-app", "queued", 300_000);
    let newest = make_job("new1", "Nessie", "mobile-ios-app", "queued", 10_000);
    let other = make_job("other", "HorseLife", "windows-game", "queued", 60_000);

    let (hints, warns) = queue_backlog(
        &[newest.clone(), older2.clone(), older1.clone(), other],
        UnixMillis(NOW),
    );
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].code, OptimizationCode::ProjectQueueBacklog);
    assert_eq!(
        hints[0].related_jobs,
        vec![older1.id.clone(), older2.id.clone()]
    );
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0].code, WarningCode::ProjectQueueBacklog);
    assert_eq!(warns[0].jobs, vec![older1.id, older2.id]);
}

#[test]
fn flags_single_host_pin_without_loaded_spec() {
    let mut job = make_job("pin1", "nessie", "calendar-check", "queued", 30_000);
    job.spec = None;
    job.pinned_machine = Some("server1".into());
    annotate_job(&mut job, UnixMillis(NOW));
    let pin = job
        .optimization_hints
        .iter()
        .find(|h| h.code == OptimizationCode::SingleHostPin)
        .expect("single_host_pin hint should appear on list views");
    assert!(pin.message.contains("server1"), "{}", pin.message);
}

fn with_session(
    mut job: JobView,
    session_seed: &str,
    thread_ref: Option<&str>,
    snap_byte: u8,
) -> JobView {
    use bella_core::api::SessionInfo;
    use bella_core::ids::{Digest, SessionId, SnapshotId};
    job.session = Some(SessionInfo {
        id: SessionId::derive(session_seed.as_bytes()),
        label: None,
        agent: Some("mcp".into()),
        origin_machine: Some("Minis".into()),
        thread_ref: thread_ref.map(str::to_string),
    });
    job.snapshot_id = SnapshotId(Digest::of_bytes(&[snap_byte]));
    job
}

#[test]
fn queue_backlog_ignores_independent_threads_and_single_snapshot_batches() {
    // 5 independent PR threads each queuing `erp/check` must NOT look superseded.
    let threads: Vec<JobView> = (0..5)
        .map(|i| {
            with_session(
                make_job(
                    &format!("pr{i}"),
                    "erp",
                    "check",
                    "queued",
                    60_000 * (5 - i),
                ),
                &format!("ses-{i}"),
                Some(&format!("t3:thread-{i}")),
                0x10 + i as u8,
            )
        })
        .collect();
    let (hints, warns) = queue_backlog(&threads, UnixMillis(NOW));
    assert!(
        hints.is_empty(),
        "independent threads should not warn: {hints:?}"
    );
    assert!(
        warns.is_empty(),
        "independent threads should not warn: {warns:?}"
    );

    // One thread queuing 5 distinct recipes on ONE snapshot (component build)
    // must NOT look superseded either.
    let batch: Vec<JobView> = ["types", "api", "admin", "worker", "lint"]
        .iter()
        .enumerate()
        .map(|(i, recipe)| {
            with_session(
                make_job(
                    &format!("b{i}"),
                    "nessie",
                    recipe,
                    "queued",
                    30_000 - i as u64 * 1_000,
                ),
                "ses-batch",
                Some("t3:batch-thread"),
                0xaa,
            )
        })
        .collect();
    let (hints, warns) = queue_backlog(&batch, UnixMillis(NOW));
    assert!(
        hints.is_empty(),
        "single-snapshot component batch should not warn: {hints:?}"
    );
    assert!(
        warns.is_empty(),
        "single-snapshot component batch should not warn: {warns:?}"
    );

    // Parallel ad-hoc commands from one thread on the SAME snapshot do not trigger.
    let adhoc_same_snap = [
        with_session(
            make_job("ah1", "erp", "(ad-hoc)", "queued", 60_000),
            "ses-ah",
            Some("t3:ah"),
            0xbb,
        ),
        with_session(
            make_job("ah2", "erp", "(ad-hoc)", "queued", 50_000),
            "ses-ah",
            Some("t3:ah"),
            0xbb,
        ),
    ];
    let adhoc_same_snap = adhoc_same_snap.map(|job| warning_summary(job, Some("test")));
    let (hints, warns) = queue_backlog_items(&adhoc_same_snap, UnixMillis(NOW));
    assert!(
        hints.is_empty(),
        "same-snapshot ad-hoc commands should not warn: {hints:?}"
    );
    assert!(warns.is_empty());
}

#[test]
fn queue_backlog_flags_same_thread_across_sessions_and_isolates_per_job_hints() {
    // Same thread_ref reconnects with a new session ID and submits a newer commit
    // of `erp/check`; another thread on `erp` and another project `erp-demo` stay unaffected.
    let old_check = with_session(
        make_job("old-chk", "erp", "check", "queued", 180_000),
        "ses-a1",
        Some("t3:thread-a"),
        0x01,
    );
    let new_check = with_session(
        make_job("new-chk", "erp", "check", "queued", 10_000),
        "ses-a2",
        Some("t3:thread-a"),
        0x02,
    );
    let peer_thread = with_session(
        make_job("peer-chk", "erp", "check", "queued", 120_000),
        "ses-b1",
        Some("t3:thread-b"),
        0x03,
    );
    let prefix_project = with_session(
        make_job("demo-chk", "erp-demo", "check", "queued", 90_000),
        "ses-a1",
        Some("t3:thread-a"),
        0x04,
    );

    let all = vec![
        old_check.clone(),
        new_check.clone(),
        peer_thread.clone(),
        prefix_project.clone(),
    ];
    let (hints, warns) = queue_backlog(&all, UnixMillis(NOW));
    assert_eq!(hints.len(), 1, "{hints:?}");
    assert_eq!(hints[0].related_jobs, vec![old_check.id.clone()]);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(warns[0].jobs, vec![old_check.id.clone()]);

    // Per-job lookup surfaces the backlog only to thread-a on `erp`, not to
    // thread-b or `erp-demo`.
    assert_eq!(
        queue_backlog_for_job(&summaries(&all), &new_check, UnixMillis(NOW)).len(),
        1
    );
    assert!(queue_backlog_for_job(&summaries(&all), &peer_thread, UnixMillis(NOW)).is_empty());
    assert!(queue_backlog_for_job(&summaries(&all), &prefix_project, UnixMillis(NOW)).is_empty());

    // Ad-hoc jobs across two snapshots from the same thread flag only the older snapshot.
    let ah_old = with_session(
        make_job("ah-old", "erp", "(ad-hoc)", "queued", 120_000),
        "ses-ah",
        Some("t3:thread-ah"),
        0x21,
    );
    let ah_new1 = with_session(
        make_job("ah-new1", "erp", "(ad-hoc)", "queued", 20_000),
        "ses-ah",
        Some("t3:thread-ah"),
        0x22,
    );
    let ah_new2 = with_session(
        make_job("ah-new2", "erp", "(ad-hoc)", "queued", 10_000),
        "ses-ah",
        Some("t3:thread-ah"),
        0x22,
    );
    let older_id = ah_old.id.clone();
    let queued = [
        warning_summary(ah_old, Some("test")),
        warning_summary(ah_new1, Some("test")),
        warning_summary(ah_new2, Some("build")),
    ];
    let (hints, _) = queue_backlog_items(&queued, UnixMillis(NOW));
    assert_eq!(hints.len(), 1, "{hints:?}");
    assert_eq!(hints[0].related_jobs, vec![older_id]);
}

#[test]
fn unrelated_ad_hoc_commands_on_different_snapshots_do_not_suggest_pruning() {
    let queued: Vec<_> = (0..work_identity::PROJECT_BACKLOG_THRESHOLD)
        .map(|i| {
            let work_key = format!("command-{i}");
            let job = with_session(
                make_job(
                    &work_key,
                    "nessie",
                    AD_HOC_RECIPE,
                    "queued",
                    30_000 - i as u64,
                ),
                "same-session",
                Some("t3:same-thread"),
                u8::try_from(i).unwrap(),
            );
            warning_summary(job, Some(&work_key))
        })
        .collect();
    let (hints, warns) = queue_backlog_items(&queued, UnixMillis(NOW));
    assert!(hints.is_empty(), "{hints:?}");
    assert!(warns.is_empty(), "{warns:?}");
}

#[test]
fn multi_recipe_project_backlog_names_only_older_snapshot_jobs() {
    let mut jobs = Vec::new();
    let mut older_snap_ids = Vec::new();
    for (i, recipe) in ["r1", "r2", "r3"].iter().enumerate() {
        let j = with_session(
            make_job(
                &format!("old-{i}"),
                "nessie",
                recipe,
                "queued",
                300_000 - i as u64 * 1_000,
            ),
            "ses-m",
            Some("t3:multi"),
            0x31,
        );
        older_snap_ids.push(j.id.clone());
        jobs.push(j);
    }
    for (i, recipe) in ["r4", "r5"].iter().enumerate() {
        jobs.push(with_session(
            make_job(
                &format!("new-{i}"),
                "nessie",
                recipe,
                "queued",
                20_000 - i as u64 * 1_000,
            ),
            "ses-m",
            Some("t3:multi"),
            0x32,
        ));
    }
    let (hints, warns) = queue_backlog(&jobs, UnixMillis(NOW));
    assert_eq!(hints.len(), 1, "{hints:?}");
    assert_eq!(hints[0].related_jobs, older_snap_ids);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(warns[0].jobs, older_snap_ids);
}

fn queue_backlog(jobs: &[JobView], now: UnixMillis) -> (Vec<OptimizationHint>, Vec<Warning>) {
    queue_backlog_items(&summaries(jobs), now)
}

#[test]
fn submission_order_resolves_clock_ties_and_only_related_work_gets_advice() {
    let rows = [(1, "a", 1), (2, "b", 2), (3, "c", 1)];
    let mut queued = rows
        .map(|(sequence, id, snapshot)| {
            let job = with_session(
                make_job(id, "app", "build", "queued", 1),
                id,
                Some("owner"),
                snapshot,
            );
            let mut summary = warning_summary(job, None);
            summary.submit_seq = sequence;
            summary
        })
        .to_vec();
    let target = with_session(
        make_job("separate", "app", "lint", "queued", 1),
        "d",
        Some("owner"),
        3,
    );
    queued.push(warning_summary(target.clone(), None));
    queued.reverse();
    let (hints, _) = queue_backlog_items(&queued, UnixMillis(NOW));
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].related_jobs, [JobId::derive(b"b")]);
    let latest = queued.iter_mut().find(|job| job.submit_seq == 3).unwrap();
    latest.phase = JobPhase::Executing;
    let (hints, warnings) = queue_backlog_items(&queued, UnixMillis(NOW));
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].related_jobs, [JobId::derive(b"b")]);
    assert_eq!(warnings[0].jobs, hints[0].related_jobs);
    assert!(hints[0].message.contains("2 queued"));
    assert!(queue_backlog_for_job(&queued, &target, UnixMillis(NOW)).is_empty());
}
