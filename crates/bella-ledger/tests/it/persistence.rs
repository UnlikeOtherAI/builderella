use crate::common::{START, boot, capacity, exited, fixture, vector, with_principals};
use bella_core::api::{EntityKind, Role};
use bella_core::job::{JobPhase, Outcome};
use bella_core::protocol::{AttemptEvent, AttemptReport, LocalAttemptState, ReconcileAction};
use bella_core::{ManualClock, UnixMillis};
use bella_ledger::rusqlite::{self, OptionalExtension};
use bella_ledger::{Authenticated, Ledger, LedgerError};
use std::path::Path;
use std::sync::Arc;

fn open(path: &Path, clock: &ManualClock) -> Ledger {
    Ledger::open(path, Arc::new(clock.clone())).unwrap()
}

/// A restarted controller sees everything the previous one committed,
/// under a higher epoch, and reconciles before it offers work.
#[test]
fn reopening_preserves_everything_and_bumps_the_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);

    let f = with_principals(open(&path, &clock), clock.clone());
    assert_eq!(f.ledger.epoch(), 1);
    let fleet = f.ledger.fleet_id().clone();
    let machine = f.machine("builder");
    let queued = f.submit("app");
    let offered = f.submit("app");
    let running = f.submit("app");
    let finished = f.submit("lib");
    let pending = f.offer(&offered, &machine);
    f.accept(&pending);
    let attempt = f.start(&running, &machine);
    f.events(&attempt, 1, vec![AttemptEvent::Preparing]);
    let done = f.start(&finished, &machine);
    f.finish(&done, Outcome::Succeeded);
    let keyed = f
        .ledger
        .submit_job(
            &f.dev,
            Some("key"),
            &f.request("app", crate::common::spec()),
        )
        .unwrap();

    let jobs_before: Vec<_> = [&queued, &offered, &running, &finished, &keyed.id]
        .into_iter()
        .map(|job| f.ledger.job(job).unwrap())
        .collect();
    let machine_before = f.ledger.machine_view(&machine).unwrap();
    let events_before = f.ledger.events_after(0, 10_000).unwrap();
    let (admin, dev) = (f.admin.clone(), f.dev.clone());
    let request = f.request("app", crate::common::spec());
    drop(f);

    clock.advance(std::time::Duration::from_secs(120));
    let ledger = open(&path, &clock);
    assert_eq!(ledger.epoch(), 2, "the epoch is bumped on every open");
    assert_eq!(*ledger.fleet_id(), fleet, "the fleet id is created once");

    // Everything committed before is still there.
    for before in &jobs_before {
        assert_eq!(&ledger.job(&before.id).unwrap(), before);
    }
    // Reservations survive the restart; connections do not.
    let machine_after = ledger.machine_view(&machine).unwrap();
    assert!(machine_before.connected && !machine_after.connected);
    assert_eq!(
        machine_after,
        bella_core::api::MachineView {
            connected: false,
            ..machine_before
        }
    );
    assert_eq!(machine_after.reserved, vector(2000, 2));
    let events_after = ledger.events_after(0, 10_000).unwrap();
    assert_eq!(&events_after[..events_before.len()], &events_before[..]);
    let started: Vec<_> = events_after[events_before.len()..].iter().collect();
    assert_eq!(started.len(), 2);
    assert_eq!(started[1].kind, "machine.disconnected");
    assert_eq!(started[1].entity_id, machine.as_str());
    assert_eq!(started[0].kind, "fleet.controller_started");
    assert_eq!(started[0].entity, EntityKind::Fleet);
    assert_eq!(started[0].data["epoch"], 2);
    assert_eq!(started[0].at, UnixMillis(START.0 + 120_000));

    // Identity and idempotency survive too.
    assert!(matches!(
        ledger.authenticate("hash-of-admin-token").unwrap(),
        Authenticated::Principal(p) if p.id == admin && p.role == Role::Admin
    ));
    assert!(matches!(
        ledger.authenticate("hash-of-builder-token").unwrap(),
        Authenticated::Machine { id, .. } if id == machine
    ));
    assert_eq!(
        ledger.submit_job(&dev, Some("key"), &request).unwrap().id,
        keyed.id
    );

    // Commands minted by the previous controller are stale.
    assert!(matches!(
        ledger.commit_start(&pending, 1),
        Err(LedgerError::StaleEpoch { got: 1, current: 2 })
    ));
    assert!(matches!(
        ledger.renew_authority(&attempt, 1),
        Err(LedgerError::StaleEpoch { .. })
    ));
    // The machine reconciled with the previous controller, not this one.
    assert!(!ledger.machine_status(&machine).unwrap().reconciled);
    let expires = ledger.now().plus_secs(15);
    assert!(matches!(
        ledger.create_offer(
            &queued,
            &machine,
            &vector(1000, 1),
            &capacity(),
            None,
            expires
        ),
        Err(LedgerError::NotReconciled(_))
    ));

    // The worker reconnects and reports what it still runs.
    ledger.machine_connected(&machine, 2).unwrap();
    let reports = [
        AttemptReport {
            attempt: attempt.clone(),
            job_id: running.clone(),
            state: LocalAttemptState::Running,
            last_event_seq: 1,
            reserved: vector(1000, 1),
            usage_sampled_at: None,
            usage: None,
        },
        AttemptReport {
            attempt: pending.clone(),
            job_id: offered.clone(),
            state: LocalAttemptState::OfferHeld,
            last_event_seq: 0,
            reserved: vector(1000, 1),
            usage_sampled_at: None,
            usage: None,
        },
    ];
    let actions: Vec<_> = ledger
        .reconcile(&machine, &boot(1), &reports)
        .unwrap()
        .into_iter()
        .map(|verdict| verdict.action)
        .collect();
    assert_eq!(
        actions,
        [ReconcileAction::Continue, ReconcileAction::Forget]
    );
    assert_eq!(ledger.job(&offered).unwrap().phase, JobPhase::Queued);
    ledger
        .create_offer(
            &queued,
            &machine,
            &vector(1000, 1),
            &capacity(),
            None,
            expires,
        )
        .unwrap();

    // The surviving attempt carries on under the new epoch.
    let event = bella_core::protocol::AttemptEventMsg {
        attempt: attempt.clone(),
        seq: 2,
        at: ledger.now(),
        event: exited(Outcome::Succeeded),
    };
    ledger.record_attempt_event(&event).unwrap();
    assert_eq!(
        ledger.job(&running).unwrap().outcome,
        Some(Outcome::Succeeded)
    );
    ledger.renew_authority(&attempt, 2).unwrap();

    // A third open bumps again.
    drop(ledger);
    assert_eq!(open(&path, &clock).epoch(), 3);
}

#[test]
fn a_file_backed_ledger_uses_wal_with_full_sync_and_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let ledger = open(&path, &ManualClock::at(START));
    let pragma = |name: &str| -> String {
        ledger
            .with_transaction(|tx| {
                let value = tx.query_row(&format!("PRAGMA {name}"), [], |row| {
                    row.get::<_, rusqlite::types::Value>(0)
                })?;
                Ok::<_, LedgerError>(value)
            })
            .map(|value: rusqlite::types::Value| match value {
                rusqlite::types::Value::Integer(n) => n.to_string(),
                rusqlite::types::Value::Text(text) => text,
                other => format!("{other:?}"),
            })
            .unwrap()
    };
    assert_eq!(pragma("journal_mode"), "wal");
    assert_eq!(pragma("synchronous"), "2", "2 is FULL");
    assert_eq!(pragma("foreign_keys"), "1");
    assert!(std::fs::exists(dir.path().join("ledger.sqlite-wal")).unwrap());

    // Foreign keys are enforced.
    let violation = ledger.with_transaction(|tx| {
        let inserted = tx.execute(
            "INSERT INTO idempotency_keys (principal_id, key, request_digest, job_id, created_at)
             VALUES ('prn_missing', 'k', 'd', 'job_missing', 0)",
            [],
        )?;
        Ok::<_, LedgerError>(inserted)
    });
    assert!(matches!(violation, Err(LedgerError::Sqlite(_))));
}

#[test]
fn a_newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let ledger = open(&path, &clock);
    ledger
        .with_transaction(|tx| {
            let updated = tx.execute(
                "UPDATE schema_versions SET version = version + 1 WHERE component = 'ledger'",
                [],
            )?;
            Ok::<_, LedgerError>(updated)
        })
        .unwrap();
    drop(ledger);

    let error = Ledger::open(&path, Arc::new(clock.clone())).unwrap_err();
    match error {
        LedgerError::SchemaTooNew {
            component,
            found,
            supported,
        } => {
            assert_eq!(component, "ledger");
            assert_eq!(found, supported + 1);
        }
        other => panic!("unexpected error {other}"),
    }
    // The refused open changed nothing: the epoch was not bumped.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let epoch: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'controller_epoch'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(epoch, "1");
}

#[test]
fn components_keep_their_own_migrations_in_the_same_database() {
    let f = fixture();
    let v1 = "CREATE TABLE cloud_intents (id TEXT PRIMARY KEY, state TEXT NOT NULL);";
    let v2 = "ALTER TABLE cloud_intents ADD COLUMN budget INTEGER NOT NULL DEFAULT 0;
              CREATE INDEX cloud_intents_by_state ON cloud_intents (state);";
    assert_eq!(
        f.ledger.apply_component_migrations("cloud", &[v1]).unwrap(),
        1
    );
    // Applying the same list again does nothing; a longer list applies the rest.
    assert_eq!(
        f.ledger.apply_component_migrations("cloud", &[v1]).unwrap(),
        1
    );
    assert_eq!(
        f.ledger
            .apply_component_migrations("cloud", &[v1, v2])
            .unwrap(),
        2
    );
    assert_eq!(
        f.ledger
            .apply_component_migrations("cloud", &[v1, v2])
            .unwrap(),
        2
    );
    // Versions are tracked per component.
    assert_eq!(
        f.ledger
            .apply_component_migrations("other", &["CREATE TABLE other_things (id TEXT);"])
            .unwrap(),
        1
    );

    // A database ahead of the code is refused.
    assert!(matches!(
        f.ledger.apply_component_migrations("cloud", &[v1]),
        Err(LedgerError::SchemaTooNew {
            found: 2,
            supported: 1,
            ..
        })
    ));
    // A failing migration applies nothing, including earlier entries of the
    // same call.
    let broken = f.ledger.apply_component_migrations(
        "third",
        &["CREATE TABLE third_things (id TEXT);", "THIS IS NOT SQL;"],
    );
    assert!(matches!(broken, Err(LedgerError::Sqlite(_))));
    assert_eq!(
        f.ledger
            .apply_component_migrations("third", &["CREATE TABLE third_things (id TEXT);"])
            .unwrap(),
        1
    );
    // The ledger's own component is not available to others.
    assert!(matches!(
        f.ledger.apply_component_migrations("ledger", &[v1]),
        Err(LedgerError::Invalid(_))
    ));

    // The component reads and writes its tables in ledger transactions, and
    // its events join the same log.
    let before = f.ledger.last_event_seq().unwrap();
    let now = f.now();
    let seq = f
        .ledger
        .with_transaction(|tx| {
            tx.execute(
                "INSERT INTO cloud_intents (id, state, budget) VALUES ('cld_1', 'requested', 5)",
                [],
            )?;
            let seq = Ledger::append_event(
                tx,
                now,
                EntityKind::Cloud,
                "cld_1",
                None,
                "cloud.intent_requested",
                &serde_json::json!({ "budget": 5 }),
            )?;
            Ok::<_, LedgerError>(seq)
        })
        .unwrap();
    assert_eq!(seq, before + 1);
    let event = f.ledger.events_after(before, 10).unwrap().remove(0);
    assert_eq!(event.kind, "cloud.intent_requested");
    assert_eq!(event.entity, EntityKind::Cloud);
    assert_eq!(event.at, now);

    // An error rolls the whole transaction back, event included.
    let failed: Result<(), LedgerError> = f.ledger.with_transaction(|tx| {
        tx.execute("UPDATE cloud_intents SET state = 'launched'", [])?;
        Ledger::append_event(
            tx,
            now,
            EntityKind::Cloud,
            "cld_1",
            None,
            "cloud.intent_launched",
            &serde_json::Value::Null,
        )?;
        tx.execute(
            "INSERT INTO cloud_intents (id, state) VALUES ('cld_1', 'duplicate')",
            [],
        )?;
        Ok(())
    });
    assert!(failed.is_err());
    assert_eq!(f.ledger.last_event_seq().unwrap(), seq);
    let state: Option<String> = f
        .ledger
        .with_transaction(|tx| {
            let state = tx
                .query_row(
                    "SELECT state FROM cloud_intents WHERE id = 'cld_1'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            Ok::<_, LedgerError>(state)
        })
        .unwrap();
    assert_eq!(state.as_deref(), Some("requested"));
}

#[test]
fn an_in_memory_ledger_starts_at_epoch_one_with_its_own_fleet() {
    let a = fixture();
    let b = fixture();
    assert_eq!(a.ledger.epoch(), 1);
    assert_ne!(a.ledger.fleet_id(), b.ledger.fleet_id());
    let kinds: Vec<_> = a
        .ledger
        .events_after(0, 2)
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(kinds, ["fleet.created", "fleet.controller_started"]);
    let newest = a.ledger.last_event_seq().unwrap();
    assert!(a.ledger.events_after(newest, 10).unwrap().is_empty());
}

/// Two controller processes must never both write. The one that opened
/// the database last owns it; the other is fenced out.
#[test]
fn a_superseded_ledger_can_no_longer_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let old = with_principals(open(&path, &clock), clock.clone());
    let machine = old.machine("builder");
    let job = old.submit("app");
    let attempt = old.offer(&job, &machine);
    let request = old.request("app", crate::common::spec());

    let new = open(&path, &clock);
    assert_eq!((old.ledger.epoch(), new.epoch()), (1, 2));

    // Every kind of write through the old handle is refused.
    let stale = |error: LedgerError| {
        assert!(
            matches!(error, LedgerError::StaleEpoch { got: 1, current: 2 }),
            "{error}"
        );
    };
    stale(old.ledger.submit_job(&old.dev, None, &request).unwrap_err());
    stale(old.ledger.revoke_offer(&attempt, "late").unwrap_err());
    stale(old.ledger.request_cancel(&job).unwrap_err());
    stale(old.ledger.reconcile(&machine, &boot(1), &[]).unwrap_err());
    stale(
        old.ledger
            .apply_component_migrations("cloud", &["CREATE TABLE cloud_x (id TEXT);"])
            .unwrap_err(),
    );
    stale(
        old.ledger
            .with_transaction(|tx| {
                tx.execute("DELETE FROM events", [])?;
                Ok::<_, LedgerError>(())
            })
            .unwrap_err(),
    );

    // It can still read, and what it reads is what the new owner sees.
    assert_eq!(old.ledger.job(&job).unwrap(), new.job(&job).unwrap());
    assert_eq!(new.job(&job).unwrap().phase, JobPhase::Offered);
    // The new owner writes as usual.
    new.request_cancel(&job).unwrap();
    assert_eq!(old.ledger.job(&job).unwrap().phase, JobPhase::Finished);
}

/// Reads use their own connections: a query answers while a write
/// transaction holds the writing connection, and sees what was committed.
#[test]
fn reads_do_not_wait_for_a_write_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let f = with_principals(open(&path, &clock), clock.clone());
    let job = f.submit("app");

    let (holding_tx, holding) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let ledger = &f.ledger;
    std::thread::scope(|scope| {
        scope.spawn(move || {
            ledger
                .with_transaction(|_| {
                    holding_tx.send(()).unwrap();
                    released.recv().unwrap();
                    Ok::<_, LedgerError>(())
                })
                .unwrap();
        });
        holding.recv().unwrap();
        let started = std::time::Instant::now();
        let view = f.ledger.job(&job).unwrap();
        assert_eq!(view.phase, JobPhase::Queued);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the read waited for the writer"
        );
        release.send(()).unwrap();
    });
}

#[test]
fn migration_0014_drops_redundant_log_chunks_index_and_queries_stay_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let ledger = open(&path, &clock);
    drop(ledger);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let redundant_exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'log_chunks_by_job'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(redundant_exists, 0, "redundant index should be dropped");

    let explain = |sql: &str| -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        rows.join(" | ")
    };

    for (label, sql, expected_index) in [
        (
            "job range read",
            "SELECT id, len FROM log_chunks WHERE job_id = 'j1' AND id >= 0 ORDER BY id LIMIT 256",
            "log_chunks_by_job_len",
        ),
        (
            "tail read covering",
            "SELECT id, len FROM log_chunks WHERE job_id = 'j1' ORDER BY id DESC",
            "log_chunks_by_job_len",
        ),
        (
            "step range read",
            "SELECT id, len FROM log_chunks WHERE job_id = 'j1' AND step = 'build' AND id >= 0 ORDER BY id LIMIT 256",
            "log_chunks_by_job_step",
        ),
        (
            "maintenance prune by job_id",
            "DELETE FROM log_chunks WHERE job_id IN (SELECT value FROM json_each('[\"j1\"]')) AND attempt_id IN (SELECT value FROM json_each('[\"a1\"]'))",
            "log_chunks_by_job_len",
        ),
    ] {
        let plan = explain(sql);
        assert!(
            plan.contains(expected_index) && !plan.contains("SCAN log_chunks"),
            "{label}: expected `{expected_index}` without table scan, got: {plan}"
        );
    }
}

#[test]
fn migration_0020_indexes_maintenance_threads_and_invalidation_without_table_scans() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let ledger = open(&path, &clock);
    drop(ledger);

    let conn = rusqlite::Connection::open(&path).unwrap();
    for dropped in ["jobs_unread_results", "jobs_unread_threaded"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [dropped],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "superseded index `{dropped}` should be dropped");
    }

    let explain = |sql: &str| -> (String, Vec<String>) {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let steps: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        (steps.join(" | "), steps)
    };

    // 1. threads::load uses active + unread-failed partial indexes and session index for supersession.
    let (plan, steps) = explain(
        "SELECT id, result_seen_at IS NULL AS unread, seq FROM jobs
         WHERE phase != 'finished' AND has_thread = 1
         UNION ALL
         SELECT id, 1, seq FROM jobs
         WHERE phase = 'finished' AND has_thread = 1 AND result_seen_at IS NULL
           AND outcome_type IS NOT NULL
           AND outcome_type != 'succeeded'
           AND outcome_type != 'cancelled'
           AND updated_at >= 100 AND updated_at <= 200
           AND NOT EXISTS (SELECT 1 FROM notices n WHERE n.dedupe_key = 'failed:' || jobs.id
                           AND n.state IN ('sent', 'dropped'))
           AND NOT EXISTS (
               SELECT 1 FROM jobs n
               WHERE n.session_id = jobs.session_id AND n.seq > jobs.seq
                 AND n.project_id = jobs.project_id AND n.work_key = jobs.work_key
                 AND (jobs.outcome_type = 'rejected'
                      OR n.placement_compat_digest IS jobs.placement_compat_digest)
           )
         ORDER BY seq",
    );
    assert!(
        plan.contains("USING INDEX jobs_active_threaded")
            && plan.contains("USING INDEX jobs_unread_failed_threaded")
            && plan.contains("USING INDEX jobs_by_session")
            && !plan.contains("jobs_by_phase")
            && !steps.iter().any(|step| step == "SCAN jobs"),
        "expected threads::load to use partial indexes without scanning jobs, got: {plan}"
    );

    // 2. maintenance event pruning uses events_by_at covering index instead of scanning events.
    let (plan, _) = explain(
        "SELECT seq FROM events
         WHERE at < 100 AND seq < COALESCE((SELECT MAX(seq) FROM events), 0)
         LIMIT 10000",
    );
    assert!(
        plan.contains("USING COVERING INDEX events_by_at") && !plan.contains("SCAN events"),
        "expected maintenance events query to use events_by_at, got: {plan}"
    );

    // 3. maintenance old_attempts pruning seeks attempts_unpruned_logs instead of scanning attempts or jobs.
    let (plan, _) = explain(
        "SELECT a.id, a.job_id FROM attempts a
         CROSS JOIN jobs j ON j.id = a.job_id
         WHERE a.held = 0
           AND a.logs_pruned = 0
           AND a.released_at < 100
           AND j.phase = 'finished'
           AND j.updated_at < 100
         LIMIT 50",
    );
    assert!(
        plan.contains("attempts_unpruned_logs")
            && !plan.contains("SCAN a")
            && !plan.contains("jobs_by_phase"),
        "expected maintenance attempts query to use attempts_unpruned_logs, got: {plan}"
    );

    // 4. submit cache invalidation uses jobs_component_invalidation partial index.
    let (plan, _) = explain(
        "SELECT 1 FROM jobs later
         WHERE later.project_id = 'p' AND later.principal_id = 'u'
           AND later.snapshot_id = 's' AND later.recipe = 'r'
           AND later.phase = 'finished' AND later.finished_seq > 10
           AND later.outcome_type IS NOT NULL AND later.outcome_type != 'succeeded'",
    );
    assert!(
        plan.contains("USING INDEX jobs_component_invalidation"),
        "expected cache invalidation query to use jobs_component_invalidation, got: {plan}"
    );
}

#[test]
fn set_wal_autocheckpoint_configures_writer_without_breaking_passive_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let ledger = open(&path, &clock);

    let read_autocheckpoint = || -> i64 {
        ledger
            .with_transaction(|tx| {
                let pages: i64 = tx.pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))?;
                Ok::<_, LedgerError>(pages)
            })
            .unwrap()
    };
    assert_eq!(read_autocheckpoint(), 4096);

    ledger.set_wal_autocheckpoint(0).unwrap();
    assert_eq!(read_autocheckpoint(), 0);

    // Passive checkpoint on the dedicated checkpointer connection still works.
    let (wal_pages, ckpt_pages) = ledger.checkpoint_passive().unwrap();
    assert!(wal_pages >= ckpt_pages);
}

#[test]
fn checkpoint_truncate_bounded_truncates_wal_and_handles_active_readers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let wal_path = dir.path().join("ledger.sqlite-wal");
    let clock = ManualClock::at(START);
    let f = with_principals(open(&path, &clock), clock.clone());
    f.ledger.set_wal_autocheckpoint(0).unwrap();

    // Generate WAL traffic with auto-checkpointing disabled.
    for i in 0..20 {
        let _ = f.submit(&format!("proj-{i}"));
    }
    assert!(
        std::fs::metadata(&wal_path).map_or(0, |m| m.len()) > 0,
        "WAL should be non-empty before bounded truncate"
    );

    // Hold a read snapshot open on a separate connection so TRUNCATE must time out cleanly.
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM jobs;")
        .unwrap();
    let (busy, wal_pages, _ckpt) = f
        .ledger
        .checkpoint_truncate_bounded(std::time::Duration::from_millis(50))
        .unwrap();
    assert!(
        busy,
        "active reader should make bounded truncate report busy"
    );
    assert!(wal_pages > 0);
    reader.execute_batch("ROLLBACK;").unwrap();
    drop(reader);

    // Once the reader ends, bounded truncate resets and truncates the WAL to 0 bytes.
    let (busy, wal_pages, ckpt) = f
        .ledger
        .checkpoint_truncate_bounded(std::time::Duration::from_millis(200))
        .unwrap();
    assert!(!busy);
    assert_eq!(wal_pages, 0);
    assert_eq!(ckpt, 0);
    assert_eq!(std::fs::metadata(&wal_path).map_or(0, |m| m.len()), 0);

    // Writer's normal 10 s busy_timeout is restored after the bounded truncate.
    let timeout_ms: i64 = f
        .ledger
        .with_transaction(|tx| {
            let ms: i64 = tx.pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
            Ok::<_, LedgerError>(ms)
        })
        .unwrap();
    assert_eq!(timeout_ms, 10_000);
}

#[test]
fn logs_pruned_tracks_empty_releases_and_expired_log_pruning() {
    use bella_core::protocol::{LogChunk, LogStream};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let f = with_principals(open(&path, &clock), clock.clone());
    let machine = f.machine("builder");

    let logs_pruned = |attempt_id: &str| -> i64 {
        f.ledger
            .with_read(|conn| -> bella_ledger::Result<i64> {
                Ok(conn.query_row(
                    "SELECT logs_pruned FROM attempts WHERE id = ?1",
                    [attempt_id],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    };

    // An attempt released without producing any logs is marked logs_pruned = 1 immediately.
    let silent_job = f.submit("app");
    let silent_attempt = f.start(&silent_job, &machine);
    f.finish(&silent_attempt, Outcome::Succeeded);
    assert_eq!(logs_pruned(silent_attempt.attempt_id.as_str()), 1);

    // An attempt with logs stays logs_pruned = 0 until retention expires and maintenance prunes it.
    let noisy_job = f.submit("app");
    let noisy_attempt = f.start(&noisy_job, &machine);
    f.ledger
        .append_log(&LogChunk {
            attempt: noisy_attempt.clone(),
            step: "build".into(),
            stream: LogStream::Stdout,
            offset: 0,
            data_b64: crate::common::base64(b"hello log line\n"),
            truncated: false,
        })
        .unwrap();
    f.finish(&noisy_attempt, Outcome::Succeeded);
    assert_eq!(logs_pruned(noisy_attempt.attempt_id.as_str()), 0);

    clock.advance(std::time::Duration::from_secs(8 * 24 * 3600));
    let report = f
        .ledger
        .maintenance(bella_ledger::RetentionPolicy::default())
        .unwrap();
    assert_eq!(report.log_chunks_pruned, 1);
    assert_eq!(logs_pruned(noisy_attempt.attempt_id.as_str()), 1);
}

#[test]
fn compact_file_enables_incremental_auto_vacuum_and_reclaims_freelist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.sqlite");
    // Simulate a legacy database created with `auto_vacuum = NONE` and a big freelist.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "auto_vacuum", "NONE").unwrap();
        conn.execute_batch(
            "CREATE TABLE scratch (id INTEGER PRIMARY KEY, blob BLOB);
             INSERT INTO scratch (blob)
             WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 300)
             SELECT zeroblob(4096) FROM cnt;
             DELETE FROM scratch;",
        )
        .unwrap();
        let auto_vac: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        let free: i64 = conn
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .unwrap();
        assert_eq!(auto_vac, 0);
        assert!(
            free > 200,
            "expected large freelist before compaction, got {free}"
        );
    }

    let report = bella_ledger::Ledger::compact_file(&path).unwrap();
    assert!(report.incremental_auto_vacuum);
    assert!(report.before_freelist_pages > 200);
    assert_eq!(report.after_freelist_pages, 0);
    assert!(report.after_bytes < report.before_bytes);
}

#[test]
fn maintenance_reclaims_freelist_pages_via_incremental_vacuum_and_passive_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let ledger = open(&path, &clock);

    // Generate enough rows + deletions to create a substantial freelist.
    ledger
        .with_transaction(|tx| {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS _vac_test (id INTEGER PRIMARY KEY, blob BLOB);
                 INSERT INTO _vac_test (blob)
                 WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 300)
                 SELECT zeroblob(4096) FROM cnt;
                 DELETE FROM _vac_test;
                 DROP TABLE _vac_test;",
            )?;
            Ok::<_, LedgerError>(())
        })
        .unwrap();

    let (pages_before, free_before): (i64, i64) = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        (
            conn.pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap(),
            conn.pragma_query_value(None, "freelist_count", |r| r.get(0))
                .unwrap(),
        )
    };
    assert!(
        free_before > 200,
        "expected freelist before maintenance, got {free_before}"
    );

    let report = ledger
        .maintenance(bella_ledger::RetentionPolicy::default())
        .unwrap();
    assert!(
        report.pages_reclaimed > 200,
        "expected maintenance to reclaim >200 pages, got {}",
        report.pages_reclaimed
    );
    ledger.optimize();
    let (wal_pages, ckpt_pages) = ledger.checkpoint_passive().unwrap();
    assert!(wal_pages >= ckpt_pages);

    let (pages_after, free_after): (i64, i64) = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        (
            conn.pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap(),
            conn.pragma_query_value(None, "freelist_count", |r| r.get(0))
                .unwrap(),
        )
    };
    assert!(
        pages_after < pages_before,
        "expected page_count to shrink ({pages_before} -> {pages_after})"
    );
    assert!(
        free_after < free_before,
        "expected freelist_count to shrink ({free_before} -> {free_after})"
    );
}

#[test]
fn file_backed_log_appends_and_batches_persist_off_writer_lock() {
    use bella_core::api::LogQuery;
    use bella_core::protocol::{LogChunk, LogStream};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let f = with_principals(open(&path, &clock), clock.clone());
    let machine = f.machine("builder");
    let job = f.submit("app");
    let attempt = f.start(&job, &machine);

    // Exercise both single `append_log` and coalesced `append_logs_batch`
    // (including payloads above COMPRESS_MIN_BYTES so zstd pre-compression runs).
    let chunk0 = b"hello single chunk\n".repeat(16);
    let b64 = |bytes: &[u8]| {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for group in bytes.chunks(3) {
            let b0 = group[0];
            let b1 = group.get(1).copied().unwrap_or(0);
            let b2 = group.get(2).copied().unwrap_or(0);
            let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(if group.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if group.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    };
    let r0 = f
        .ledger
        .append_log(&LogChunk {
            attempt: attempt.clone(),
            step: "build".into(),
            stream: LogStream::Stdout,
            offset: 0,
            data_b64: b64(&chunk0),
            truncated: false,
        })
        .unwrap();
    assert_eq!(r0.through_offset, chunk0.len() as u64);

    let chunk1 = b"batch part one\n".repeat(12);
    let chunk2 = b"batch part two\n".repeat(12);
    let batch_res = f
        .ledger
        .append_logs_batch(&[
            LogChunk {
                attempt: attempt.clone(),
                step: "build".into(),
                stream: LogStream::Stdout,
                offset: chunk0.len() as u64,
                data_b64: b64(&chunk1),
                truncated: false,
            },
            LogChunk {
                attempt: attempt.clone(),
                step: "build".into(),
                stream: LogStream::Stdout,
                offset: (chunk0.len() + chunk1.len()) as u64,
                data_b64: b64(&chunk2),
                truncated: false,
            },
        ])
        .unwrap();
    assert_eq!(batch_res.len(), 2);
    assert_eq!(
        batch_res[1].as_ref().unwrap().through_offset,
        (chunk0.len() + chunk1.len() + chunk2.len()) as u64
    );

    let page = f.ledger.read_logs(&job, &LogQuery::default()).unwrap();
    let combined: String = page.entries.iter().map(|e| e.text.as_str()).collect();
    let expected = format!(
        "{}{}{}",
        String::from_utf8_lossy(&chunk0),
        String::from_utf8_lossy(&chunk1),
        String::from_utf8_lossy(&chunk2),
    );
    assert_eq!(combined, expected);
}

#[test]
fn compact_file_compacts_uncompacted_finished_logs_and_shrinks_database() {
    use bella_core::api::LogQuery;
    use bella_core::protocol::{LogChunk, LogStream};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let f = with_principals(open(&path, &clock), clock.clone());
    let machine = f.machine("builder");
    let job = f.submit("app");
    let attempt = f.start(&job, &machine);

    // Append 600 small chunks to inflate `log_chunks` and its indexes in SQLite.
    let mut expected = String::new();
    let mut offset = 0u64;
    for i in 0..600 {
        let line = format!("compiling crate-{i:04} [ok]\n");
        let ack = f
            .ledger
            .append_log(&LogChunk {
                attempt: attempt.clone(),
                step: "compile".into(),
                stream: LogStream::Stdout,
                offset,
                data_b64: crate::common::base64(line.as_bytes()),
                truncated: false,
            })
            .unwrap();
        offset = ack.through_offset;
        expected.push_str(&line);
    }
    f.finish(&attempt, Outcome::Succeeded);
    let attempt_id = attempt.attempt_id.clone();
    drop(f);

    let raw_file = dir.path().join("logs").join(format!("{attempt_id}.log"));
    let compacted_file = dir.path().join("logs").join(format!("{attempt_id}.c.log"));
    assert!(raw_file.exists());
    assert!(!compacted_file.exists());

    // Offline compact_file compacts all finished uncompacted attempts regardless of grace.
    let report = Ledger::compact_file(&path).unwrap();
    assert_eq!(report.logs_compacted_attempts, 1);
    assert_eq!(report.log_chunks_removed, 599);
    assert!(report.after_bytes < report.before_bytes);
    assert!(!raw_file.exists());
    assert!(compacted_file.exists());

    // Reopen and verify exact log output and single compacted row.
    let reopened = open(&path, &clock);
    let page = reopened.read_logs(&job, &LogQuery::default()).unwrap();
    let got: String = page.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(got, expected);
    assert!(page.complete);

    let remaining_rows: i64 = reopened
        .with_read(|conn| -> bella_ledger::Result<i64> {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM log_chunks WHERE attempt_id = ?1",
                [attempt_id.as_str()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(remaining_rows, 1);
}

#[test]
fn upgrade_recovers_coverage_for_deduplicated_specs_without_changing_opt_outs() {
    use bella_core::job::CommandSpec;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = ManualClock::at(START);
    let f = with_principals(open(&path, &clock), clock.clone());
    let mut spec = crate::common::spec();
    spec.steps[0].command = CommandSpec::Shell {
        script: "podman build .".into(),
        shell: None,
    };
    let request = f.request("demo", spec);
    for _ in 0..2 {
        f.ledger.submit_job(&f.dev, None, &request).unwrap();
    }
    let mut fixed = crate::common::spec();
    fixed.auto_size = false;
    let fixed = f
        .ledger
        .submit_job(&f.dev, None, &f.request("demo", fixed))
        .unwrap();
    drop(f);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "DROP INDEX IF EXISTS events_by_at;
        DROP INDEX IF EXISTS attempts_unpruned_logs;
        DROP INDEX IF EXISTS jobs_unread_failed_threaded;
        DROP INDEX IF EXISTS jobs_unread_threaded;
        DROP INDEX jobs_finished_work;
        DROP INDEX jobs_missing_observation_policy;
        ALTER TABLE attempts DROP COLUMN logs_pruned;
        ALTER TABLE jobs DROP COLUMN delegates_to_daemon;
        ALTER TABLE jobs DROP COLUMN is_environment;
        ALTER TABLE machine_runtime DROP COLUMN allow_idle_entry;
        UPDATE jobs SET auto_size=1;
        UPDATE schema_versions SET version=17 WHERE component='ledger';",
    )
    .unwrap();
    drop(db);
    for _ in 0..2 {
        let ledger = open(&path, &clock);
        let jobs = ledger.list_jobs(&Default::default()).unwrap();
        assert_eq!(jobs.len(), 3);
        for job in jobs {
            assert!(!job.auto_size);
            assert_eq!(job.delegates_to_daemon, job.id != fixed.id);
            assert!(job.spec.is_none());
        }
    }
}
