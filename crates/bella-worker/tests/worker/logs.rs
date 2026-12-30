//! Log spooling, delivery across reconnects, truncation and floods.

use crate::support::*;
use bella_core::job::Outcome;
use bella_core::protocol::{CommandResult, ControllerMsg, LogStream, StepState};
use std::time::{Duration, Instant};

#[test]
fn a_reconnect_mid_run_resends_events_and_logs_without_duplication() {
    let mut h = Harness::new();
    h.start_connected();
    h.ctl.auto_ack = false;
    let offer = h.launch(spec(vec![helper("tick", "tick|60|20")]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait("some output", |ctl| {
        ctl.log(&id, "tick", LogStream::Stdout)
            .contains("line 0010")
            .then_some(())
    });
    // Part of what arrived is acknowledged, the rest is not. A slow machine
    // may deliver any number of lines at once, so wait for whatever is new.
    let received = |ctl: &Ctl| {
        let output = ctl.log(&id, "tick", LogStream::Stdout).len();
        (ctl.event_seq.get(&id).copied(), output)
    };
    h.ctl.ack_everything();
    let acknowledged = received(&h.ctl);
    h.ctl.wait("something new", |ctl| {
        (received(ctl) != acknowledged).then_some(())
    });
    let acked_seq = h.ctl.acked_seq.get(&id).copied().unwrap_or(0);
    assert!(acked_seq > 0);

    h.ctl.drop_connection();
    // The worker reconnects on its own; the report tells where it is.
    let hello = h.ctl.accept_hello();
    let report = hello
        .attempts
        .iter()
        .find(|report| report.attempt.attempt_id == id)
        .expect("the running attempt is reported");
    assert!(report.last_event_seq >= acked_seq);
    // What the worker sends again is acknowledged as it arrives. Repeating
    // the old acknowledgement instead would read as a sequence gap once the
    // worker is two events ahead, and it would rightly send them again.
    h.ctl.auto_ack = true;
    h.ctl.welcome();
    h.ctl
        .reconcile(vec![bella_core::protocol::ReconcileVerdict {
            attempt: offer.attempt.clone(),
            action: bella_core::protocol::ReconcileAction::Continue,
        }]);
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));

    // The controller saw every line exactly once, in order, with no gap
    // in offsets or sequences (the scripted controller checks those).
    let out = h.ctl.log(&id, "tick", LogStream::Stdout);
    let lines: Vec<&str> = out
        .lines()
        .filter(|line| line.starts_with("line "))
        .collect();
    let expected: Vec<String> = (0..60).map(|i| format!("line {i:04}")).collect();
    assert_eq!(lines, expected);
    assert!(
        h.ctl.resent_events > 0 || h.ctl.resent_log_bytes > 0,
        "what was not acknowledged was sent again"
    );
}

#[test]
fn the_log_allowance_truncates_with_a_marker_and_the_step_still_finishes() {
    let mut h = Harness::new();
    h.start_connected();
    let mut spec = spec(vec![
        helper("flood", "flood|3000000"),
        helper("after", "lines|1|0").needs(&["flood"]),
    ]);
    spec.outputs.max_log_bytes = 10_000;
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    assert_eq!(
        h.ctl.step_states(&id, "flood"),
        [StepState::Running, StepState::Succeeded]
    );
    let captured: usize = [LogStream::Stdout, LogStream::Stderr]
        .into_iter()
        .flat_map(|stream| ["flood", "after"].map(|step| (step, stream)))
        .map(|(step, stream)| h.ctl.log(&id, step, stream).len())
        .sum();
    assert_eq!(captured, 10_000, "exactly the allowance was captured");
    assert!(
        !h.ctl
            .log(&id, "flood", LogStream::Stdout)
            .contains("flood-done")
    );
    let system = h.ctl.log(&id, "flood", LogStream::System);
    assert!(system.contains("log truncated at 10000 bytes"), "{system}");
    assert!(
        h.ctl
            .truncated
            .contains(&(id.clone(), "flood".to_string(), LogStream::Stdout)),
        "the last chunk carries the truncation mark"
    );
    let offsets = h
        .journal()
        .log_offsets(&id, "flood", LogStream::Stdout)
        .unwrap();
    assert!(offsets.truncated);
}

#[test]
fn release_waits_for_the_log_tail_across_send_windows() {
    let mut h = Harness::new();
    h.tuning.max_unacked_log_bytes = 4096;
    h.start_connected();
    h.ctl.auto_ack = false;
    let offer = h.launch(spec(vec![helper("flood", "flood|64000")]));
    let id = offer.attempt.attempt_id;
    // The child has exited with more bytes than the connection can send.
    assert_eq!(h.ctl.wait_outcome(&id), Outcome::Succeeded);
    h.ctl.auto_ack = true;
    h.ctl.ack_everything();
    h.ctl.wait_released(&id);
    assert!(
        h.ctl
            .log(&id, "flood", LogStream::Stdout)
            .contains("flood-done")
    );
}

#[test]
fn restart_preserves_a_legacy_sealed_tail_without_sending_it_again() {
    let mut h = Harness::new();
    h.start_connected();
    let old = h
        .launch(spec(vec![helper("build", "lines|1|0")]))
        .attempt
        .attempt_id;
    h.ctl.wait_released(&old);
    wait_until("the controller's release acknowledgement", || {
        let record = h.journal().attempt(&old).unwrap().unwrap();
        record.acked_event_seq == record.last_event_seq
    });
    h.stop().unwrap();

    // Earlier workers could persist a release acknowledgement while bytes
    // still remained on disk past the controller's sealed log offset.
    let spool = h
        .data_dir()
        .join(bella_worker::SPOOL_DIR)
        .join(old.as_str());
    std::fs::create_dir_all(&spool).unwrap();
    let tail = spool.join("legacy.stdout.00000000000000000000.log");
    std::fs::write(&tail, [b'x'; 8192]).unwrap();
    h.journal()
        .record_log_produced(&old, "legacy", LogStream::Stdout, 8192)
        .unwrap();
    h.tuning.max_unacked_log_bytes = 4096;
    h.start_connected();
    let next = h
        .launch(spec(vec![helper("after", "lines|1|0")]))
        .attempt
        .attempt_id;
    h.ctl.wait_released(&next);
    assert!(!h.ctl.log(&next, "after", LogStream::Stdout).is_empty());
    assert!(h.ctl.log(&old, "legacy", LogStream::Stdout).is_empty());
    assert_eq!(
        h.journal()
            .log_offsets(&old, "legacy", LogStream::Stdout)
            .unwrap()
            .acked,
        0
    );
    assert_eq!(std::fs::metadata(tail).unwrap().len(), 8192);
}

#[test]
fn a68_a_log_flood_does_not_delay_commands_or_heartbeats() {
    let mut h = Harness::new();
    h.start_connected();
    let offer = h.launch(spec(vec![helper("flood", "flood|20000000")]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait("the flood to start", |ctl| {
        (ctl.log(&id, "flood", LogStream::Stdout).len() > 100_000).then_some(())
    });
    let mut worst = Duration::ZERO;
    for nonce in 0..5u64 {
        let sent = Instant::now();
        h.ctl.send(ControllerMsg::Ping { nonce });
        h.ctl
            .wait("a pong", |ctl| ctl.pongs.contains(&nonce).then_some(()));
        worst = worst.max(sent.elapsed());
        let beats = h.ctl.heartbeats.len();
        let waited = Instant::now();
        h.ctl.wait("a heartbeat", |ctl| {
            (ctl.heartbeats.len() > beats).then_some(())
        });
        worst = worst.max(
            waited
                .elapsed()
                .saturating_sub(h.tuning.heartbeat_interval.unwrap()),
        );
    }
    assert!(
        worst < Duration::from_secs(2),
        "a reply took {worst:?} during a flood"
    );
    assert_eq!(h.ctl.cancel(&offer.attempt, 0), CommandResult::Applied);
    h.ctl.wait_released(&id);
}

#[test]
fn gap_ack_unblocks_released_attempt_without_reconnect() {
    let mut h = Harness::new();
    h.tuning.max_unacked_log_bytes = 64 * 1024;
    h.start_connected();
    h.ctl.emulate_gaps = true;
    // Drop the first stdout chunk; subsequent chunks will trigger controller
    // `LogsAcked(0)` gap replies, which must rewind `sent` and deliver the full
    // log + `Released` on the same connection.
    h.ctl.drop_next_stdout_chunks = 1;
    let offer = h.launch(spec(vec![helper("flood", "flood|40000")]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));
    assert!(
        h.ctl
            .log(&id, "flood", LogStream::Stdout)
            .contains("flood-done"),
        "the full log tail must arrive before Released"
    );
    assert_eq!(
        h.connector
            .attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "recovered on the same connection without reconnecting"
    );
}

#[test]
fn stalled_unacked_log_tail_recovers_after_timeout_without_reconnect() {
    let mut options = Options {
        manual_clock: true,
        ..Options::default()
    };
    options.tuning.delivery_stall_timeout = Duration::from_secs(5);
    let mut h = Harness::with(options);
    h.start_connected();
    h.ctl.emulate_gaps = true;
    // Drop all of stdout silently, in however many chunks it arrives (no
    // later chunk triggers a LogGap reply, so only the stall timer can
    // recover it).
    h.ctl.drop_next_stdout_chunks = usize::MAX;
    let offer = h.launch(spec(vec![helper("build", "lines|3|0")]));
    let id = offer.attempt.attempt_id.clone();
    assert_eq!(h.ctl.wait_outcome(&id), Outcome::Succeeded);
    // Wait until the worker locally releases the attempt while stdout is still
    // unacknowledged.
    wait_until("attempt locally released with unacked tail", || {
        h.journal()
            .attempt(&id)
            .unwrap()
            .is_some_and(|r| r.state == bella_core::protocol::LocalAttemptState::Released)
    });
    assert!(
        h.ctl.log(&id, "build", LogStream::Stdout).is_empty(),
        "dropped stdout chunk has not arrived yet"
    );
    h.ctl.drop_next_stdout_chunks = 0;
    // Advance the manual clock past `delivery_stall_timeout`; the protection
    // tick must rewind and resend the tail, then deliver `Released`.
    h.manual
        .as_ref()
        .expect("manual clock")
        .advance(Duration::from_secs(6));
    h.ctl.wait_released(&id);
    assert!(
        h.ctl
            .log(&id, "build", LogStream::Stdout)
            .contains("line 0002"),
        "missing stdout tail was resent after stall timeout"
    );
    assert_eq!(
        h.connector
            .attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "recovered on the same connection without reconnecting"
    );
}

#[test]
fn sequence_gap_event_ack_rewinds_and_delivers_released() {
    let mut h = Harness::new();
    h.start_connected();
    h.ctl.emulate_gaps = true;
    // Drop one intermediate attempt event; subsequent events hit SequenceGap
    // and trigger `EventsAcked(last)`, which must rewind `event_sent` and
    // deliver every event through `Released` on the same connection.
    h.ctl.drop_next_events = 1;
    let offer = h.launch(spec(vec![helper("build", "lines|2|0")]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));
    assert_eq!(
        h.connector
            .attempts
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "recovered on the same connection without reconnecting"
    );
}

#[test]
fn expired_legacy_sealed_tail_is_cleaned_up_after_released_retention() {
    let mut options = Options {
        manual_clock: true,
        ..Options::default()
    };
    options.tuning.released_retention = Duration::from_secs(60);
    options.tuning.quarantine_retry_interval = Duration::from_millis(50);
    let mut h = Harness::with(options);
    h.start_connected();
    let old = h
        .launch(spec(vec![helper("build", "lines|1|0")]))
        .attempt
        .attempt_id;
    h.ctl.wait_released(&old);
    wait_until("the controller's release acknowledgement", || {
        let record = h.journal().attempt(&old).unwrap().unwrap();
        record.acked_event_seq == record.last_event_seq
    });
    h.stop().unwrap();

    // Simulate a legacy unacknowledged log tail past the controller's sealed
    // offset (as left behind by older workers).
    let spool = h
        .data_dir()
        .join(bella_worker::SPOOL_DIR)
        .join(old.as_str());
    std::fs::create_dir_all(&spool).unwrap();
    let tail = spool.join("_bella.system.00000000000000000000.log");
    std::fs::write(&tail, [b'z'; 128]).unwrap();
    h.journal()
        .record_log_produced(&old, "_bella", LogStream::System, 128)
        .unwrap();

    h.start_connected();
    // Advance past `released_retention` (and the 5-minute journal GC cadence)
    // so the worker forgets the sealed attempt and removes its spool directory.
    h.manual
        .as_ref()
        .expect("manual clock")
        .advance(Duration::from_secs(600));
    wait_until(
        "expired sealed attempt forgotten from journal and spool",
        || h.journal().attempt(&old).unwrap().is_none() && !spool.exists(),
    );
}
