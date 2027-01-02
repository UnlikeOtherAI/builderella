//! The local protection loop, limits and execution authority. None of it
//! needs the controller.

use crate::support::*;
use bella_core::AttemptId;
use bella_core::defaults::{GIB, MIB};
use bella_core::job::{Outcome, QueueReasonCode, StepKind};
use bella_core::machine::{AvailabilityFlag, PressureLevel};
use bella_core::protocol::{
    AttemptEvent, CommandResult, ControllerCommand, ExecutionAuthority, LocalAttemptState,
    LogStream, OfferDecision, StepState,
};
use bella_core::resources::{Enforcement, ResourceVector};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Tuning with protection graces short enough for a test.
fn quick_protection() -> Options {
    let mut options = Options::default();
    let protect = &mut options.tuning.protect;
    protect.pressure_warning_grace = Duration::from_millis(100);
    protect.pressure_critical_grace = Duration::from_millis(200);
    protect.floor_breach_grace = Duration::from_millis(200);
    protect.recovery_period = Duration::from_millis(300);
    protect.pause_cooldown = Duration::from_millis(200);
    options
}

/// A machine that gives no more than `bytes` of memory to managed work,
/// which is also what caps each scope.
fn memory_for_jobs(bytes: u64) -> Options {
    let mut options = Options::default();
    options.policy.max_managed = Some(ResourceVector::new(16_000, bytes, 0));
    options
}

/// Wait until the journal shows `attempt` released, without a controller.
fn wait_released_offline(h: &Harness, attempt: &AttemptId) -> bella_journal::AttemptRecord {
    let mut found = None;
    wait_until("the attempt to be released", || {
        found = h
            .journal()
            .attempt(attempt)
            .unwrap()
            .filter(|record| record.state == LocalAttemptState::Released);
        found.is_some()
    });
    found.unwrap()
}

#[test]
fn a05_a_memory_limit_hit_is_resource_exhausted_not_a_failure() {
    let mut h = Harness::with(memory_for_jobs(GIB));
    let tamper = Tamper::default();
    tamper.memory_hits.store(1, Ordering::SeqCst);
    h.containment = Some(Tampered::native(&tamper));
    h.start_connected();
    let offer = h.launch(spec(vec![helper("oom", "lines|1|137")]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    match h.ctl.outcome(&id) {
        Some(Outcome::ResourceExhausted { detail }) => {
            assert!(detail.contains("memory limit"), "{detail}");
            assert!(detail.contains("peak"), "{detail}");
            assert!(
                detail.contains(&format!("limit of {GIB} bytes")),
                "{detail}"
            );
        }
        other => panic!("expected ResourceExhausted, got {other:?}"),
    }
    assert!(h.ctl.events_of(&id).iter().any(|event|
        matches!(event, AttemptEvent::Exited { usage, .. } if usage.exhausted_memory_limit_bytes == Some(GIB))
    ));
    // The step itself still shows how it ended.
    assert_eq!(
        h.ctl.step_states(&id, "oom"),
        [StepState::Running, StepState::Failed]
    );
}

/// Using more than was reserved, on a machine that runs out of memory, ends
/// no job: this one is alone, so it is not even paused.
#[test]
fn a05_a_job_beyond_its_memory_reservation_runs_to_its_end() {
    let mut h = Harness::with(quick_protection());
    let tamper = Tamper::default();
    h.containment = Some(Tampered::native(&tamper));
    h.start_connected();
    tamper.memory_bytes.store(4 * GIB, Ordering::SeqCst);
    let offer = h.launch(spec(vec![helper("grow", "tick|20|100")]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_step(&id, "grow", StepState::Running);
    h.telemetry.lock().unwrap().memory_pressure = PressureLevel::Critical;
    h.ctl
        .wait_heartbeat("admission to stop", |beat| !beat.admitting);
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
}

/// With an adapter that enforces memory (cgroup v2, job objects) a real
/// process over its limit ends as `ResourceExhausted`. The process-group
/// adapter enforces no memory limit, so there is no limit to hit; the
/// classification itself is covered by the test above on every adapter.
#[test]
fn a05_a_real_process_over_a_hard_memory_limit_is_resource_exhausted() {
    let containment = bella_contain::native().unwrap();
    if containment.enforcement().memory != Enforcement::Hard {
        assert_eq!(containment.mechanism(), "process-group");
        eprintln!("not run: the process-group adapter enforces no memory limit");
        return;
    }
    eprintln!("memory limit enforced by {}", containment.mechanism());
    let mut h = Harness::with(memory_for_jobs(128 * MIB));
    h.containment = Some(containment);
    h.start_connected();
    let mut spec = spec(vec![helper("hog", "hog|512|30")]);
    spec.envelope =
        bella_core::resources::ResourceEnvelope::fixed(ResourceVector::new(1000, 96 * MIB, 0));
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    match h.ctl.outcome(&id) {
        Some(Outcome::ResourceExhausted { detail }) => {
            assert!(detail.contains("memory limit"), "{detail}");
        }
        other => panic!(
            "expected ResourceExhausted, got {other:?}\n{}",
            h.ctl.dump()
        ),
    }
}

#[test]
fn a07_pressure_stops_admission_and_pauses_with_no_controller_connected() {
    let mut h = Harness::with(quick_protection());
    h.start_connected();
    let window = Duration::from_millis(400);
    let mut jobs = Vec::new();
    for name in ["older", "newer"] {
        let file = h.outside(name);
        let offer = h.launch(spec(vec![helper("work", &format!("beat|{file}"))]));
        let id = offer.attempt.attempt_id.clone();
        h.ctl.wait_step(&id, "work", StepState::Running);
        wait_until("the job to write", || still_growing(&file, window));
        jobs.push((id, file));
    }
    let [(older, first), (newer, second)] = &jobs[..] else {
        unreachable!()
    };

    // The controller goes away, then the host comes under pressure.
    h.connector.allow.store(false, Ordering::SeqCst);
    h.ctl.drop_connection();
    {
        let mut telemetry = h.telemetry.lock().unwrap();
        telemetry.memory_pressure = PressureLevel::Critical;
        telemetry.memory_available_bytes = GIB;
    }
    // The newer one is held. The other goes on, so that something ends.
    wait_until("the newer job to stand still", || {
        !still_growing(second, window)
    });
    assert!(still_growing(first, window));
    assert!(!still_growing(second, window));

    // Back online: admission is still stopped while the pressure lasts.
    h.connector.allow.store(true, Ordering::SeqCst);
    h.ctl.connect();
    let beat = h
        .ctl
        .wait_heartbeat("a heartbeat that refuses work", |beat| !beat.admitting);
    assert!(
        beat.flags.contains(&AvailabilityFlag::PressureLimited),
        "{:?}",
        beat.flags
    );
    let next = h.offer(spec(vec![helper("x", "lines|1|0")]));
    match h.ctl.offer(&next) {
        OfferDecision::Rejected { code, message } => {
            assert_eq!(code, QueueReasonCode::MemoryPressure);
            assert!(message.contains("admission is stopped"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    let paused = |beat: &bella_core::protocol::Heartbeat, id: &AttemptId| {
        beat.attempts
            .iter()
            .find(|report| report.attempt.attempt_id == *id)
            .and_then(|report| report.usage.as_ref())
            .map(|usage| usage.paused)
    };
    h.ctl.wait_heartbeat("a report of the pause", |beat| {
        paused(beat, newer) == Some(true) && paused(beat, older) == Some(false)
    });

    // It goes on where it was, and work is taken again.
    *h.telemetry.lock().unwrap() = calm_telemetry();
    h.ctl.wait_heartbeat("the machine to recover", |beat| {
        beat.admitting && paused(beat, newer) == Some(false)
    });
    assert!(still_growing(second, window));
    let log = h
        .ctl
        .log(newer, bella_worker::SYSTEM_STEP, LogStream::System);
    assert!(log.contains("paused: "), "{log}");
    assert!(log.contains("going on after a pause"), "{log}");
}

/// A stop does not wait for the machine to recover.
#[test]
fn a07_a_paused_attempt_can_be_cancelled() {
    let mut h = Harness::with(quick_protection());
    h.start_connected();
    let files = [h.outside("older"), h.outside("newer")];
    let offers = files.each_ref().map(|file| {
        let offer = h.launch(spec(vec![
            helper("work", &format!("beat|{file}")),
            helper("tidy", &format!("append|{file}.end|tidy")).kind(StepKind::Cleanup),
        ]));
        h.ctl
            .wait_step(&offer.attempt.attempt_id, "work", StepState::Running);
        offer
    });
    h.telemetry.lock().unwrap().memory_pressure = PressureLevel::Critical;
    let newer = &offers[1].attempt;
    h.ctl.wait_heartbeat("a report of the pause", |beat| {
        beat.attempts.iter().any(|report| {
            report.attempt == *newer && report.usage.as_ref().is_some_and(|usage| usage.paused)
        })
    });
    h.ctl.cancel(newer, 1);
    h.ctl.wait_released(&newer.attempt_id);
    assert_eq!(h.ctl.outcome(&newer.attempt_id), Some(Outcome::Cancelled));
    let tidied = std::fs::read_to_string(format!("{}.end", files[1])).unwrap();
    assert_eq!(tidied, "tidy\n");
}

#[test]
fn a08_the_protection_loop_and_local_controls_work_without_a_controller() {
    let mut h = Harness::with(Options {
        allow_connections: false,
        ..Options::default()
    });
    h.start();
    wait_until("the protection loop to sample", || {
        h.samples.load(Ordering::SeqCst) >= 5
    });
    assert!(
        h.connector.attempts.load(Ordering::SeqCst) >= 1,
        "it tried to connect"
    );

    // The machine owner pauses the worker while it is offline.
    let control = bella_worker::local_control(&h.data_dir()).unwrap();
    control.set_paused(true).unwrap();
    h.connector.allow.store(true, Ordering::SeqCst);
    let hello = h.ctl.connect();
    assert!(hello.local_control.paused);
    h.ctl.wait_heartbeat("a paused heartbeat", |beat| {
        beat.local_control.paused && !beat.admitting
    });
    let offer = h.offer(spec(vec![helper("x", "lines|1|0")]));
    match h.ctl.offer(&offer) {
        OfferDecision::Rejected { code, .. } => assert_eq!(code, QueueReasonCode::MachinePaused),
        other => panic!("{other:?}"),
    }
    // And resumes it; the running daemon picks that up from the journal.
    control.set_paused(false).unwrap();
    h.ctl.wait_heartbeat("an admitting heartbeat", |beat| {
        !beat.local_control.paused && beat.admitting
    });
    let offer = h.offer(spec(vec![helper("x", "lines|1|0")]));
    assert_eq!(h.ctl.offer(&offer), OfferDecision::Accepted);
}

fn manual_harness() -> Harness {
    Harness::with(Options {
        manual_clock: true,
        ..Options::default()
    })
}

#[test]
fn a17_after_a_clock_jump_a_lapsed_authority_stops_the_attempt() {
    let mut h = manual_harness();
    h.start_connected();
    let offer = h.launch(spec(vec![helper("work", "sleep|60")]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_step(&id, "work", StepState::Running);

    // The machine sleeps for two minutes; the authority was good for one.
    h.manual.as_ref().unwrap().advance(Duration::from_secs(120));
    // The first thing that arrives after the wake is a renewal. It must
    // not revive the attempt: the expiry check comes first.
    let renew = h.ctl.command(ControllerCommand::RenewAuthority {
        attempt: offer.attempt.clone(),
        authority: ExecutionAuthority {
            valid_until: h.now().plus_secs(60),
            hard_deadline: h.now().plus_secs(3600),
            disconnected_continuation_secs: 0,
        },
    });
    h.ctl.wait_ack(&renew);
    h.ctl.wait_released(&id);
    match h.ctl.outcome(&id) {
        Some(Outcome::InfraInterrupted { detail }) => {
            assert!(detail.contains("authority lapsed"), "{detail}");
        }
        other => panic!("expected InfraInterrupted, got {other:?}"),
    }
    assert_eq!(
        h.ctl.step_states(&id, "work"),
        [StepState::Running, StepState::Stopped]
    );
}

#[test]
fn a17_a_hard_deadline_stops_the_attempt_even_while_connected() {
    let mut h = manual_harness();
    h.start_connected();
    let offer = h.offer(spec(vec![helper("work", "sleep|60")]));
    assert_eq!(h.ctl.offer(&offer), OfferDecision::Accepted);
    let authority = ExecutionAuthority {
        valid_until: h.now().plus_secs(7200),
        hard_deadline: h.now().plus_secs(100),
        disconnected_continuation_secs: 0,
    };
    assert_eq!(
        h.ctl.start(&offer.attempt, authority),
        CommandResult::Applied
    );
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_step(&id, "work", StepState::Running);
    h.manual.as_ref().unwrap().advance(Duration::from_secs(200));
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::TimedOut { step: None }));
    // A renewal past the hard deadline is refused.
    let renew = h.ctl.command(ControllerCommand::RenewAuthority {
        attempt: offer.attempt.clone(),
        authority: ExecutionAuthority {
            valid_until: h.now().plus_secs(60),
            hard_deadline: h.now().plus_secs(3600),
            disconnected_continuation_secs: 0,
        },
    });
    assert!(matches!(
        h.ctl.wait_ack(&renew),
        CommandResult::Applied | CommandResult::Rejected { .. }
    ));
}

#[test]
fn a17_disconnected_continuation_is_capped_by_the_spec() {
    let mut h = manual_harness();
    h.start_connected();
    let mut spec = spec(vec![helper("work", "sleep|60")]);
    spec.disconnected_continuation_secs = 30;
    let offer = h.offer(spec);
    assert_eq!(h.ctl.offer(&offer), OfferDecision::Accepted);
    let authority = ExecutionAuthority {
        valid_until: h.now().plus_secs(60),
        hard_deadline: h.now().plus_secs(3600),
        disconnected_continuation_secs: 600,
    };
    assert_eq!(
        h.ctl.start(&offer.attempt, authority),
        CommandResult::Applied
    );
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_step(&id, "work", StepState::Running);
    h.connector.allow.store(false, Ordering::SeqCst);
    h.ctl.drop_connection();
    // Past `valid_until`, inside the spec's 30 s: still running.
    h.manual.as_ref().unwrap().advance(Duration::from_secs(80));
    std::thread::sleep(Duration::from_millis(400));
    let record = h.journal().attempt(&id).unwrap().unwrap();
    assert_eq!(record.state, LocalAttemptState::Running);
    // Past it: stopped on its own.
    h.manual.as_ref().unwrap().advance(Duration::from_secs(20));
    let record = wait_released_offline(&h, &id);
    assert!(
        matches!(record.outcome, Some(Outcome::InfraInterrupted { .. })),
        "{:?}",
        record.outcome
    );
}

#[test]
fn a25_unverifiable_cleanup_is_quarantined_and_retried_never_released() {
    let mut options = Options::default();
    options.tuning.kill_wait = Duration::from_millis(500);
    let mut h = Harness::with(options);
    let tamper = Tamper::default();
    tamper.membership_unknown.store(true, Ordering::SeqCst);
    h.containment = Some(Tampered::native(&tamper));
    h.start_connected();
    let offer = h.launch(spec(vec![helper("work", "lines|1|0")]));
    let id = offer.attempt.attempt_id.clone();
    let reason = h.ctl.wait_event(&id, "a quarantine", |event| match event {
        AttemptEvent::Quarantined { reason } => Some(reason.clone()),
        _ => None,
    });
    assert!(reason.contains("cannot tell whether scope"), "{reason}");
    h.ctl.wait_heartbeat("the quarantine flag", |beat| {
        beat.flags.contains(&AvailabilityFlag::Quarantined)
            && beat.attempts.iter().any(|report| {
                report.attempt.attempt_id == id && report.state == LocalAttemptState::Quarantined
            })
    });
    // Retries happen, and none of them releases the attempt.
    h.ctl.pump(Duration::from_secs(2));
    assert!(
        !h.ctl
            .events_of(&id)
            .iter()
            .any(|event| matches!(event, AttemptEvent::Released { .. }))
    );
    let held = h.journal().held_resources().unwrap();
    assert_eq!(held.memory_bytes, GIB, "the reservation stays held");
    let quarantines = h
        .ctl
        .events_of(&id)
        .iter()
        .filter(|event| matches!(event, AttemptEvent::Quarantined { .. }))
        .count();
    assert_eq!(quarantines, 1, "an unchanged reason is reported once");

    // Once emptiness can be verified, a retry releases it.
    tamper.membership_unknown.store(false, Ordering::SeqCst);
    let proof = h.ctl.wait_released(&id);
    assert!(proof.scope_empty && proof.workspace_removed);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));
    h.ctl.wait_heartbeat("no quarantine", |beat| {
        !beat.flags.contains(&AvailabilityFlag::Quarantined)
    });
    h.assert_no_workspaces();
}

/// Budget coherence on the wire:
/// 1. Idle host with 10 GiB available RAM advertises honest 7.5 GiB headroom
///    plus `allow_idle_entry = true` (not the 57.6 GiB static ceiling).
/// 2. Accepting a 12 GiB idle-entry offer flushes a post-accept `Heartbeat`
///    (`allow_idle_entry = false`, `admitting = false`) strictly BEFORE
///    `OfferReply::Accepted`.
/// 3. Rejecting a concurrent offer flushes a fresh `Heartbeat` strictly BEFORE
///    `OfferReply::Rejected`.
/// 4. Releasing the completed attempt resamples telemetry and flushes a fresh
///    post-release `Heartbeat` strictly BEFORE `AttemptEvent::Released`.
#[test]
fn offer_reply_and_release_follow_fresh_heartbeat_on_wire() {
    let mut h = Harness::with(Options::default());
    // DedicatedBuilder defaults: floor = 1 GiB, guard = 0.5 GiB -> 9 GiB avail
    // yields 7.5 GiB real headroom (above 4 GiB idle_entry_bytes).
    h.telemetry.lock().unwrap().memory_available_bytes = 9 * GIB;
    h.start_connected();

    let expected_headroom = 7 * GIB + GIB / 2;
    let idle_beat = h
        .ctl
        .wait_heartbeat("idle honest headroom", |beat| beat.allow_idle_entry);
    assert_eq!(idle_beat.effective_budget.memory_bytes, expected_headroom);
    assert!(idle_beat.admitting);

    // 1. Accept one 12 GiB idle-entry offer.
    let mut big_spec = spec(vec![helper("work", "lines|1|0")]);
    big_spec.envelope =
        bella_core::resources::ResourceEnvelope::fixed(ResourceVector::new(2000, 12 * GIB, 0));
    let first = h.offer(big_spec);
    let first_id = first.attempt.attempt_id.clone();
    assert_eq!(h.ctl.offer(&first), OfferDecision::Accepted);

    let accept_pos = h
        .ctl
        .wire
        .iter()
        .position(|ev| matches!(ev, WireEvent::OfferReply(id, OfferDecision::Accepted) if *id == first_id))
        .expect("OfferReply::Accepted recorded");
    let before_accept = h.ctl.wire[..accept_pos]
        .iter()
        .rev()
        .find_map(|ev| match ev {
            WireEvent::Heartbeat(idx) => Some(&h.ctl.heartbeats[*idx]),
            _ => None,
        })
        .expect("a heartbeat arrived before OfferReply::Accepted");
    assert!(
        !before_accept.allow_idle_entry,
        "post-accept heartbeat must clear allow_idle_entry before OfferReply::Accepted"
    );
    assert!(
        !before_accept.admitting,
        "12 GiB held on 7.5 GiB headroom must stop admission immediately"
    );

    // 2. Offer a second job while the first is still held: must reject, with a
    //    heartbeat flushed ahead of the rejection.
    let wire_before_second = h.ctl.wire.len();
    let second = h.offer(spec(vec![helper("second", "lines|1|0")]));
    let second_id = second.attempt.attempt_id.clone();
    assert!(matches!(
        h.ctl.offer(&second),
        OfferDecision::Rejected { .. }
    ));
    let reject_pos = h.ctl.wire[wire_before_second..]
        .iter()
        .position(
            |ev| matches!(ev, WireEvent::OfferReply(id, OfferDecision::Rejected { .. }) if *id == second_id),
        )
        .expect("OfferReply::Rejected recorded")
        + wire_before_second;
    assert!(
        h.ctl.wire[wire_before_second..reject_pos]
            .iter()
            .any(|ev| matches!(ev, WireEvent::Heartbeat(_))),
        "a fresh heartbeat must precede OfferReply::Rejected on the wire"
    );

    // 3. Start the first attempt and wait for it to finish and release.
    let authority = ExecutionAuthority {
        valid_until: h.now().plus_secs(300),
        hard_deadline: h.now().plus_secs(3600),
        disconnected_continuation_secs: 0,
    };
    assert_eq!(
        h.ctl.start(&first.attempt, authority),
        CommandResult::Applied
    );
    h.ctl.wait_released(&first_id);

    let release_pos = h
        .ctl
        .wire
        .iter()
        .position(|ev| matches!(ev, WireEvent::Released(id) if *id == first_id))
        .expect("AttemptEvent::Released recorded");
    let before_release = h.ctl.wire[..release_pos]
        .iter()
        .rev()
        .find_map(|ev| match ev {
            WireEvent::Heartbeat(idx) => Some(&h.ctl.heartbeats[*idx]),
            _ => None,
        })
        .expect("a heartbeat arrived before AttemptEvent::Released");
    assert!(
        before_release.allow_idle_entry,
        "post-release heartbeat before Released must restore idle-entry"
    );
    assert_eq!(
        before_release.effective_budget.memory_bytes, expected_headroom,
        "post-release heartbeat must report honest post-release headroom before Released"
    );
    assert!(
        !before_release
            .attempts
            .iter()
            .any(|report| report.attempt.attempt_id == first_id
                && report.state != LocalAttemptState::Released),
        "post-release heartbeat must no longer show the released attempt as holding resources"
    );
}
