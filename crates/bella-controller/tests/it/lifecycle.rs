//! Jobs from submission to release, through the real HTTP API and a
//! scripted worker on the real WebSocket.

use crate::common::*;
use bella_core::api::{ArtifactView, ExplainResponse, JobView, LogPage, WaitResponse};
use bella_core::ids::{AttemptId, Digest, JobId, MachineId};
use bella_core::job::{CleanupState, JobPhase, Outcome, QueueReasonCode};
use bella_core::machine::AvailabilityFlag;
use bella_core::protocol::{
    ArtifactKind, AttemptEvent, AttemptRef, AttemptReport, ControllerCommand, ControllerMsg,
    LocalAttemptState, OfferDecision, ReconcileAction, StepState, WorkerMsg,
};
use bella_core::snapshot::Manifest;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

/// How long a test listens to be sure that something does not happen.
const QUIET: Duration = Duration::from_millis(600);

fn current(job: &JobView) -> &bella_core::api::AttemptView {
    job.current_attempt().expect("the job has an attempt")
}

/// Read messages for `limit` and return the offers among them.
async fn offers_within(
    worker: &mut FakeWorker,
    limit: Duration,
) -> Vec<(bella_core::ids::CommandId, bella_core::protocol::Offer)> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut offers = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return offers;
        }
        match worker.poll(left).await {
            Some(ControllerMsg::Command { envelope }) => match envelope.command {
                ControllerCommand::Offer { offer } => offers.push((envelope.command_id, *offer)),
                other => worker.skipped.push(ControllerMsg::Command {
                    envelope: bella_core::protocol::CommandEnvelope {
                        command: other,
                        ..envelope
                    },
                }),
            },
            Some(other) => worker.skipped.push(other),
            None => return offers,
        }
    }
}

/// Assert that `worker` is sent no `Start` and no `Offer` for a while.
async fn assert_no_start_or_offer(worker: &mut FakeWorker, what: &str) {
    let deadline = tokio::time::Instant::now() + QUIET;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return;
        }
        match worker.poll(left).await {
            Some(ControllerMsg::Command { envelope }) => match &envelope.command {
                ControllerCommand::Start { .. } | ControllerCommand::Offer { .. } => {
                    panic!("{what}: unexpected {:?}", envelope.command)
                }
                _ => {}
            },
            Some(_) => {}
            None => return,
        }
    }
}

fn revoke_for(message: &ControllerMsg, attempt: &AttemptRef) -> bool {
    matches!(message, ControllerMsg::Command { envelope }
        if matches!(&envelope.command, ControllerCommand::Revoke { attempt: a, .. } if a == attempt))
}

/// The whole path: enrollment, connection, submission, offer, start, logs,
/// an artifact, the outcome and the release, all readable over the API.
#[tokio::test]
async fn happy_path_from_enrollment_to_release() {
    let harness = Harness::start().await;
    let mut worker = harness.worker("builder").await;
    let machine_api = harness.api(&worker.token);
    let developer = harness.developer().await;

    let mut job_spec = spec();
    job_spec.outputs.artifacts = vec!["out/app".into()];
    let job = harness.submit(&developer, "app", job_spec).await;
    assert_eq!(job.phase, JobPhase::Queued);

    let offer = worker.start_next().await;
    assert_eq!(offer.job_id, job.id);
    let attempt = offer.attempt.clone();
    worker
        .events(
            &attempt,
            vec![
                AttemptEvent::Preparing,
                AttemptEvent::StepChanged {
                    step: "compile".into(),
                    state: StepState::Running,
                    exit_code: None,
                },
            ],
        )
        .await;
    let running = harness.job(&job.id).await;
    assert_eq!(running.phase, JobPhase::Executing);
    assert!(current(&running).start_committed);

    worker
        .log(&attempt, "compile", b"hello from the build\n")
        .await;
    worker.log(&attempt, "compile", b"second line\n").await;

    let artifact = b"\x7fELF built program".to_vec();
    let digest = Digest::of_bytes(&artifact);
    machine_api.put_object(&digest, &artifact).await;
    worker
        .events(
            &attempt,
            vec![
                AttemptEvent::StepChanged {
                    step: "compile".into(),
                    state: StepState::Succeeded,
                    exit_code: Some(0),
                },
                AttemptEvent::Collecting,
                AttemptEvent::ArtifactPublished {
                    path: "out/app".into(),
                    kind: ArtifactKind::Artifact,
                    digest: digest.clone(),
                    size: artifact.len() as u64,
                },
                exited(Outcome::Succeeded),
            ],
        )
        .await;
    // The outcome is known while the reservation is still held.
    let exited_job = harness.job(&job.id).await;
    assert_eq!(exited_job.outcome, Some(Outcome::Succeeded));
    assert!(!harness.machine(&worker.machine_id).await.reserved.is_zero());

    worker.event(&attempt, released()).await;
    let waited: WaitResponse = developer
        .get(&format!("/jobs/{}/wait?timeout_ms=10000", job.id))
        .await;
    assert!(!waited.timed_out);
    assert_eq!(waited.job.outcome, Some(Outcome::Succeeded));
    let done = harness
        .job_until(&job.id, "the release", |job| {
            job.phase == JobPhase::Finished
        })
        .await;
    assert_eq!(current(&done).cleanup, CleanupState::Released);

    let logs: LogPage = developer.get(&format!("/jobs/{}/logs", job.id)).await;
    let text: String = logs
        .entries
        .iter()
        .map(|entry| entry.text.as_str())
        .collect();
    assert_eq!(text, "hello from the build\nsecond line\n");
    assert!(!logs.truncated);

    let artifacts: Vec<ArtifactView> = developer.get(&format!("/jobs/{}/artifacts", job.id)).await;
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].path, "out/app");
    assert_eq!(artifacts[0].digest, digest);
    let fetched = developer
        .raw(reqwest::Method::GET, &format!("/objects/{digest}?raw=1"))
        .await
        .bytes()
        .await
        .unwrap();
    assert_eq!(&fetched[..], &artifact[..]);

    let machine = harness.machine(&worker.machine_id).await;
    assert!(machine.reserved.is_zero());
    assert!(machine.attempts.is_empty());
    let explain: ExplainResponse = developer.get(&format!("/jobs/{}/explain", job.id)).await;
    assert_eq!(explain.phase, JobPhase::Finished);

    // A wait on a finished job answers at once; one that times out on a
    // running job cancels nothing.
    let other = harness.submit(&developer, "app", spec()).await;
    let offer = worker.start_next().await;
    assert_eq!(offer.job_id, other.id);
    let waited: WaitResponse = developer
        .get(&format!("/jobs/{}/wait?timeout_ms=200", other.id))
        .await;
    assert!(waited.timed_out);
    let still = harness.job(&other.id).await;
    assert!(!still.cancel_requested);
    assert!(still.outcome.is_none());
}

/// A01: concurrent submissions with repeated idempotency keys make one job
/// per key, and two workers taking every offer are never reserved beyond
/// their budget.
#[tokio::test]
async fn a01_idempotent_concurrent_submissions_never_over_reserve() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let snapshot = harness
        .snapshot(&developer, "app", &[("main.rs", &b"fn main() {}\n"[..])])
        .await;
    let mut worker_a = harness.worker("builder-a").await;
    let mut worker_b = harness.worker("builder-b").await;
    // Each machine fits three of these at once (48 GiB of budget).
    let job_spec = spec_with_memory(13);
    let keys = 40;
    let mut tasks = Vec::new();
    for n in 0..120 {
        let api = developer.clone();
        let body = request("app", snapshot.clone(), job_spec.clone());
        let key = format!("key-{}", n % keys);
        tasks.push(tokio::spawn(async move {
            let job = api.submit(&body, Some(&key)).await.expect("submitted");
            (key, job.id)
        }));
    }
    let mut by_key: HashMap<String, HashSet<JobId>> = HashMap::new();
    for task in tasks {
        let (key, id) = task.await.unwrap();
        by_key.entry(key).or_default().insert(id);
    }
    assert_eq!(by_key.len(), keys);
    assert!(by_key.values().all(|ids| ids.len() == 1), "{by_key:?}");
    let jobs: HashSet<JobId> = by_key.into_values().flatten().collect();
    assert_eq!(jobs.len(), keys);

    // The same key with a different body is refused.
    let mut different = job_spec.clone();
    different.timeout_secs += 1;
    let refusal = developer
        .submit(&request("app", snapshot.clone(), different), Some("key-0"))
        .await
        .unwrap_err();
    assert_eq!(
        refusal.error.code,
        bella_core::ErrorCode::IdempotencyMismatch
    );

    // Run every job to completion on the two workers, checking after every
    // offer that neither machine is reserved beyond what it reported.
    let budget = worker_a.budget.clone();
    let mut finished: HashSet<JobId> = HashSet::new();
    let mut held: HashMap<MachineId, usize> = HashMap::new();
    let mut job_of: HashMap<AttemptId, JobId> = HashMap::new();
    let mut max_held = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while finished.len() < keys {
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {} jobs finished",
            finished.len()
        );
        for worker in [&mut worker_a, &mut worker_b] {
            let Some(message) = worker.poll(Duration::from_millis(20)).await else {
                continue;
            };
            let ControllerMsg::Command { envelope } = message else {
                continue;
            };
            match envelope.command {
                ControllerCommand::Offer { offer } => {
                    let count = held.entry(worker.machine_id.clone()).or_default();
                    *count += 1;
                    max_held = max_held.max(*count);
                    assert!(*count <= 3, "more offers held than fit on the machine");
                    let view = harness.machine(&worker.machine_id).await;
                    assert!(
                        view.reserved.fits_within(&budget),
                        "over-reserved: {:?} of {:?}",
                        view.reserved,
                        budget
                    );
                    job_of.insert(offer.attempt.attempt_id.clone(), offer.job_id.clone());
                    worker.accept(&envelope.command_id, &offer).await;
                }
                ControllerCommand::Start { attempt, .. } => {
                    worker.ack(&envelope.command_id).await;
                    worker.send_event(&attempt, AttemptEvent::Preparing).await;
                    worker
                        .send_event(&attempt, exited(Outcome::Succeeded))
                        .await;
                    worker.send_event(&attempt, released()).await;
                    *held.get_mut(&worker.machine_id).unwrap() -= 1;
                    finished.insert(job_of[&attempt.attempt_id].clone());
                }
                _ => {}
            }
        }
    }
    assert!(max_held >= 2, "the machines were used in parallel");
    for id in &jobs {
        harness
            .job_until(id, "every job to finish", |job| {
                job.phase == JobPhase::Finished
            })
            .await;
    }
    for id in [&worker_a.machine_id, &worker_b.machine_id] {
        let machine = harness
            .machine_until(id, "the releases", |machine| machine.reserved.is_zero())
            .await;
        assert!(machine.attempts.is_empty());
    }
}

/// A02: two jobs that each need most of a machine's memory: one is
/// offered, the other stays queued with a reason.
#[tokio::test]
async fn a02_two_jobs_compete_for_the_last_memory() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let mut worker = harness.worker("builder").await;
    let first = harness
        .submit(&developer, "app", spec_with_memory(30))
        .await;
    let second = harness
        .submit(&developer, "app", spec_with_memory(30))
        .await;

    let offers = offers_within(&mut worker, Duration::from_secs(2)).await;
    assert_eq!(offers.len(), 1, "exactly one of the two jobs fits");
    let offered = offers[0].1.job_id.clone();
    let waiting = if offered == first.id {
        &second.id
    } else {
        &first.id
    };
    assert_eq!(offers[0].1.reservation.memory_bytes, 30 * GIB);

    let queued = harness
        .job_until(waiting, "a queue reason", |job| job.queue_reason.is_some())
        .await;
    assert_eq!(queued.phase, JobPhase::Queued);
    let reason = queued.queue_reason.unwrap();
    assert_eq!(
        reason.code,
        QueueReasonCode::WaitingForCapacity,
        "{reason:?}"
    );
    let explain: ExplainResponse = developer.get(&format!("/jobs/{waiting}/explain")).await;
    assert_eq!(explain.reason.code, QueueReasonCode::WaitingForCapacity);
    assert_eq!(explain.position, Some(1));
    assert!(!explain.suggestions.is_empty());
    let machine = harness.machine(&worker.machine_id).await;
    assert_eq!(machine.reserved.memory_bytes, 30 * GIB);

    // Once the first is rejected the second gets its turn.
    let (command_id, offer) = &offers[0];
    worker
        .reply(
            command_id,
            offer,
            OfferDecision::Rejected {
                code: QueueReasonCode::MemoryPressure,
                message: "busy".into(),
            },
        )
        .await;
    let (_, next) = worker.expect_offer().await;
    assert_eq!(&next.job_id, waiting);
}

/// A37: the job runs against the snapshot registered when it was
/// submitted, whatever is registered later.
#[tokio::test]
async fn a37_the_offer_names_the_snapshot_registered_at_submission() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let before = harness
        .snapshot(&developer, "app", &[("main.rs", &b"version one\n"[..])])
        .await;
    let job: JobView = developer
        .post("/jobs", &request("app", before.clone(), spec()))
        .await;
    assert_eq!(job.snapshot_id, before);
    // The author keeps editing.
    let after = harness
        .snapshot(&developer, "app", &[("main.rs", &b"version two\n"[..])])
        .await;
    assert_ne!(before, after);

    let mut worker = harness.worker("builder").await;
    let (_, offer) = worker.expect_offer().await;
    assert_eq!(offer.job_id, job.id);
    assert_eq!(offer.snapshot_id, before);
    assert_eq!(&offer.manifest_digest, before.digest());
    // What the worker fetches is exactly the submitted tree.
    let manifest_bytes = harness
        .api(&worker.token)
        .raw(
            reqwest::Method::GET,
            &format!("/objects/{}?raw=1", offer.manifest_digest),
        )
        .await
        .bytes()
        .await
        .unwrap();
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest.id(), before);
    assert_eq!(
        manifest.digests().into_iter().collect::<Vec<_>>(),
        vec![Digest::of_bytes(b"version one\n")]
    );

    // A job naming a snapshot that was never registered is refused.
    let unknown = Manifest::new(Vec::new()).id();
    let refusal = developer
        .try_post::<JobView>("/jobs", &request("app", unknown, spec()))
        .await
        .unwrap_err();
    assert!(
        refusal.status == 404 || refusal.status == 422,
        "{refusal:?}"
    );
}

/// A13: an offer that expires or is rejected before it starts puts the job
/// back in the queue, and a late acceptance of the expired offer starts
/// nothing.
#[tokio::test]
async fn a13_expired_or_rejected_offers_requeue_and_late_accepts_start_nothing() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let mut worker = harness.worker("builder").await;
    let job = harness.submit(&developer, "app", spec()).await;
    let (command_id, offer) = worker.expect_offer().await;

    harness.advance(Duration::from_secs(16));
    worker.heartbeat().await;
    worker
        .expect("the expiry's Revoke", |message| {
            revoke_for(message, &offer.attempt).then_some(())
        })
        .await;
    let requeued = harness
        .job_until(&job.id, "the job back in the queue", |job| {
            job.phase == JobPhase::Queued
        })
        .await;
    assert_eq!(requeued.attempts.len(), 1);
    assert!(!requeued.attempts[0].start_committed);
    assert!(harness.machine(&worker.machine_id).await.reserved.is_zero());

    // The worker answers too late: it is told to drop the offer, and no
    // Start follows.
    worker.accept(&command_id, &offer).await;
    worker
        .expect("a Revoke for the late acceptance", |message| {
            revoke_for(message, &offer.attempt).then_some(())
        })
        .await;
    assert_no_start_or_offer(&mut worker, "after a late acceptance").await;
    let still = harness.job(&job.id).await;
    assert_eq!(still.phase, JobPhase::Queued);
    assert!(
        still
            .attempts
            .iter()
            .all(|attempt| !attempt.start_committed)
    );

    // After the back-off the job is offered again, with a new generation;
    // this time it is rejected and goes back to the queue once more.
    // Keep the worker connected during the 30-second offer back-off. A
    // single 31-second jump also crosses the unreachable-worker deadline
    // and can require a new Hello before the second offer.
    for seconds in [10, 10, 11] {
        harness.advance(Duration::from_secs(seconds));
        let now = harness.clock.now_millis();
        worker.heartbeat().await;
        harness
            .machine_until(&worker.machine_id, "the back-off heartbeat", |machine| {
                machine
                    .telemetry
                    .as_ref()
                    .is_some_and(|t| t.sampled_at == now)
            })
            .await;
    }
    let (command_id, second) = worker.expect_offer().await;
    assert_eq!(second.job_id, job.id);
    assert!(second.attempt.generation > offer.attempt.generation);
    worker
        .reply(
            &command_id,
            &second,
            OfferDecision::Rejected {
                code: QueueReasonCode::ForegroundProtection,
                message: "the user is busy".into(),
            },
        )
        .await;
    let requeued = harness
        .job_until(&job.id, "the rejection", |job| {
            job.phase == JobPhase::Queued && job.attempts.len() == 2
        })
        .await;
    assert!(
        requeued
            .attempts
            .iter()
            .all(|attempt| !attempt.start_committed)
    );
    assert!(harness.machine(&worker.machine_id).await.reserved.is_zero());
}

/// A12: the worker accepts, the controller commits the start, and the
/// worker never acknowledges it and goes away. The attempt is assumed to
/// be running: it stays held, becomes uncertain, and no second attempt is
/// made anywhere.
#[tokio::test]
async fn a12_a_lost_start_acknowledgement_keeps_the_attempt_held() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let mut lost = harness.worker("lost").await;
    let job = harness.submit(&developer, "app", spec()).await;
    let (command_id, offer) = lost.expect_offer().await;
    lost.accept(&command_id, &offer).await;
    let _ = lost.expect_start(&offer.attempt).await;
    let lost_id = lost.machine_id.clone();
    lost.disconnect().await;

    let mut other = harness.worker("other").await;
    harness.advance(Duration::from_secs(31));
    other.heartbeat().await;
    let machine = harness
        .machine_until(&lost_id, "the unreachable flag", |machine| {
            machine.flags.contains(&AvailabilityFlag::Unreachable)
        })
        .await;
    assert_eq!(machine.reserved.memory_bytes, GIB);
    let held = harness
        .job_until(&job.id, "the attempt to become uncertain", |job| {
            current(job).uncertain
        })
        .await;
    assert_eq!(held.attempts.len(), 1);
    assert!(current(&held).start_committed);
    assert_ne!(held.phase, JobPhase::Queued);
    assert!(held.outcome.is_none());
    assert_no_start_or_offer(&mut other, "a second attempt of a job that may be running").await;
    assert_eq!(harness.job(&job.id).await.attempts.len(), 1);
}

/// A14: a machine whose heartbeats stop is flagged stale, then
/// unreachable. Its reservation stays held and it is offered nothing new
/// until it is heard from again.
#[tokio::test]
async fn a14_silent_machines_are_flagged_but_keep_their_reservations() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let enrolled = harness.enroll("builder", 16, 64).await;
    let (mut worker, _) = FakeWorker::connect(&harness, &enrolled, boot(1), 1, Vec::new()).await;
    worker.heartbeat().await;
    let running = harness.submit(&developer, "app", spec()).await;
    let offer = worker.start_next().await;
    worker.event(&offer.attempt, AttemptEvent::Preparing).await;

    harness.advance(Duration::from_secs(16));
    let stale = harness
        .machine_until(&worker.machine_id, "the stale flag", |machine| {
            machine.flags.contains(&AvailabilityFlag::Stale)
        })
        .await;
    assert!(!stale.flags.contains(&AvailabilityFlag::Unreachable));
    assert_eq!(stale.reserved.memory_bytes, GIB);

    let waiting = harness.submit(&developer, "app", spec()).await;
    assert_no_start_or_offer(&mut worker, "a stale machine").await;
    let queued = harness
        .job_until(&waiting.id, "a queue reason", |job| {
            job.queue_reason.is_some()
        })
        .await;
    assert_eq!(queued.phase, JobPhase::Queued);

    harness.advance(Duration::from_secs(15));
    let unreachable = harness
        .machine_until(&worker.machine_id, "the unreachable flag", |machine| {
            machine.flags.contains(&AvailabilityFlag::Unreachable)
        })
        .await;
    assert_eq!(unreachable.reserved.memory_bytes, GIB);
    let uncertain = harness
        .job_until(&running.id, "the attempt to become uncertain", |job| {
            current(job).uncertain
        })
        .await;
    assert!(uncertain.outcome.is_none());
    assert_no_start_or_offer(&mut worker, "an unreachable machine").await;

    // A frame on the original socket restores contact, but cannot settle
    // the running attempt or permit another offer.
    worker.send(WorkerMsg::Pong { nonce: 1 }).await;
    harness
        .machine_until(&worker.machine_id, "contact to resume", |machine| {
            !machine.flags.contains(&AvailabilityFlag::Unreachable)
        })
        .await;
    assert_no_start_or_offer(&mut worker, "a returning worker before Hello").await;
    worker.heartbeat().await;
    assert!(worker.expect_close().await.contains("reconcile"));
    assert!(current(&harness.job(&running.id).await).uncertain);

    let report = AttemptReport {
        attempt: offer.attempt.clone(),
        job_id: running.id.clone(),
        state: LocalAttemptState::Running,
        last_event_seq: 1,
        reserved: offer.reservation.clone(),
        usage_sampled_at: None,
        usage: None,
    };
    let (mut worker, verdicts) =
        FakeWorker::connect(&harness, &enrolled, boot(1), 2, vec![report]).await;
    assert_eq!(verdicts.len(), 1);
    assert_eq!(verdicts[0].attempt, offer.attempt);
    assert_eq!(verdicts[0].action, ReconcileAction::Continue);
    assert!(!current(&harness.job(&running.id).await).uncertain);
    worker.heartbeat().await;
    let (_, next) = worker.expect_offer().await;
    assert_eq!(next.job_id, waiting.id);
    let machine = harness.machine(&worker.machine_id).await;
    assert!(!machine.flags.contains(&AvailabilityFlag::Stale));
    assert!(!machine.flags.contains(&AvailabilityFlag::Unreachable));
}

/// A frame that has arrived counts as contact even before it is handled,
/// so a machine that keeps talking is never flagged stale.
#[tokio::test]
async fn a14_arriving_frames_count_as_contact() {
    let harness = Harness::start().await;
    let mut worker = harness.worker("builder").await;

    for _ in 0..3 {
        harness.advance(Duration::from_secs(10));
        worker.send(WorkerMsg::Pong { nonce: 1 }).await;
        // Several liveness sweeps run before the next step.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let machine = harness.machine(&worker.machine_id).await;
        assert!(
            !machine.flags.contains(&AvailabilityFlag::Stale),
            "a machine whose frames keep arriving is not silent"
        );
    }

    // Silence still counts.
    harness.advance(Duration::from_secs(16));
    harness
        .machine_until(&worker.machine_id, "the stale flag", |machine| {
            machine.flags.contains(&AvailabilityFlag::Stale)
        })
        .await;
}

/// A15 and A60: after a controller restart the epoch is new, a
/// reconnecting worker is reconciled before it is offered anything, and an
/// event from the attempt the restart made obsolete never sets the job's
/// result.
#[tokio::test]
async fn a15_a60_restart_reconciles_before_offers_and_fences_old_generations() {
    let mut harness = Harness::start().await;
    let developer_token = harness.token(bella_core::api::Role::Developer).await;
    let developer = harness.api(&developer_token);
    let enrolled = harness.enroll("builder", 16, 64).await;
    let (mut worker, _) = FakeWorker::connect(&harness, &enrolled, boot(1), 1, Vec::new()).await;
    worker.heartbeat().await;
    let first_epoch = worker.epoch;
    let job = harness.submit(&developer, "app", spec()).await;
    let offer = worker.start_next().await;
    let old = offer.attempt.clone();
    worker.event(&old, AttemptEvent::Preparing).await;

    harness.restart().await;
    let developer = harness.api(&developer_token);
    let reason = worker.expect_close().await;
    assert!(reason.contains("shutting down"), "{reason}");
    assert_eq!(harness.handle().epoch(), first_epoch + 1);
    eventually("start-up recovery", || async {
        (!harness.fleet().await.reconciling).then_some(())
    })
    .await;
    // Disconnected and not reconciled: nothing is dispatched to it.
    let machine = harness.machine(&enrolled.machine_id).await;
    assert!(!machine.connected);
    assert_eq!(
        machine.reserved.memory_bytes, GIB,
        "the started attempt stays held"
    );

    // The machine rebooted, so its processes cannot have survived. The
    // handshake reconciles first: Welcome and Reconcile are the first two
    // messages, before any offer.
    let (mut worker, verdicts) =
        FakeWorker::connect(&harness, &enrolled, boot(2), 2, Vec::new()).await;
    assert_eq!(worker.epoch, first_epoch + 1);
    assert!(verdicts.is_empty(), "nothing reported, nothing to rule on");
    worker.heartbeat().await;
    let (command_id, retry) = worker.expect_offer().await;
    assert_eq!(retry.job_id, job.id);
    assert!(retry.attempt.generation > old.generation);
    let interrupted = harness.job(&job.id).await;
    let first = interrupted
        .attempts
        .iter()
        .find(|attempt| attempt.id == old.attempt_id)
        .unwrap();
    assert!(
        matches!(first.outcome, Some(Outcome::InfraInterrupted { .. })),
        "{first:?}"
    );

    // A late event from the old generation claims success. It is
    // acknowledged so the worker stops resending it, and changes nothing.
    worker
        .send_event_at(&old, 2, exited(Outcome::Succeeded))
        .await;
    worker.expect_events_acked(&old, 2).await;
    assert!(harness.job(&job.id).await.outcome.is_none());

    // The current generation decides.
    worker.accept(&command_id, &retry).await;
    let (start_id, _) = worker.expect_start(&retry.attempt).await;
    worker.ack(&start_id).await;
    worker
        .finish(
            &retry.attempt,
            Outcome::Failed {
                step: Some("compile".into()),
                exit_code: Some(2),
            },
        )
        .await;
    let done = harness
        .job_until(&job.id, "the job to finish", |job| {
            job.phase == JobPhase::Finished
        })
        .await;
    assert!(
        matches!(done.outcome, Some(Outcome::Failed { .. })),
        "{done:?}"
    );
    let _ = developer;
}

/// A worker that reconnects on the same boot still running a started
/// attempt is told to continue; one holding an offer the restart withdrew
/// is told to forget it.
#[tokio::test]
async fn a60_reconcile_verdicts_after_a_restart() {
    let mut harness = Harness::start().await;
    let developer_token = harness.token(bella_core::api::Role::Developer).await;
    let enrolled = harness.enroll("builder", 16, 64).await;
    let (mut worker, _) = FakeWorker::connect(&harness, &enrolled, boot(1), 1, Vec::new()).await;
    worker.heartbeat().await;
    let developer = harness.api(&developer_token);
    let running = harness.submit(&developer, "app", spec()).await;
    let started = worker.start_next().await;
    worker
        .event(&started.attempt, AttemptEvent::Preparing)
        .await;
    let pending = harness.submit(&developer, "app", spec()).await;
    let (_, offered) = worker.expect_offer().await;
    assert_eq!(offered.job_id, pending.id);

    harness.restart().await;
    let _ = worker.expect_close().await;
    eventually("start-up recovery", || async {
        (!harness.fleet().await.reconciling).then_some(())
    })
    .await;
    // The unstarted offer was withdrawn at start-up.
    harness
        .job_until(&pending.id, "the withdrawn offer", |job| {
            job.phase == JobPhase::Queued
        })
        .await;

    let report = |offer: &bella_core::protocol::Offer, state, seq| AttemptReport {
        attempt: offer.attempt.clone(),
        job_id: offer.job_id.clone(),
        state,
        last_event_seq: seq,
        reserved: offer.reservation.clone(),
        usage_sampled_at: None,
        usage: None,
    };
    let (mut worker, verdicts) = FakeWorker::connect(
        &harness,
        &enrolled,
        boot(1),
        2,
        vec![
            report(&started, LocalAttemptState::Running, 1),
            report(&offered, LocalAttemptState::OfferHeld, 0),
        ],
    )
    .await;
    let actions: BTreeMap<AttemptId, ReconcileAction> = verdicts
        .into_iter()
        .map(|verdict| (verdict.attempt.attempt_id, verdict.action))
        .collect();
    assert_eq!(
        actions[&started.attempt.attempt_id],
        ReconcileAction::Continue
    );
    assert_eq!(
        actions[&offered.attempt.attempt_id],
        ReconcileAction::Forget
    );

    // The started attempt carries on and finishes normally.
    worker.heartbeat().await;
    worker.finish(&started.attempt, Outcome::Succeeded).await;
    let done = harness
        .job_until(&running.id, "the job to finish", |job| {
            job.phase == JobPhase::Finished
        })
        .await;
    assert_eq!(done.outcome, Some(Outcome::Succeeded));
}

/// A22: when an environment's lease ends the worker is told to finish it,
/// and its reservation is released only on the worker's release proof. A
/// renewal that is refused leaves the deadline as it was.
#[tokio::test]
async fn a22_environment_lease_expiry_finishes_and_releases_on_proof() {
    let harness = Harness::start_with(|config| {
        // Long silences are part of this test; liveness is not.
        config.tuning.telemetry_stale_after = Duration::from_secs(86_400);
        config.tuning.unreachable_after = Duration::from_secs(86_400);
    })
    .await;
    let developer = harness.developer().await;
    let mut worker = harness.worker("builder").await;
    let mut job_spec = spec();
    job_spec.environment = Some(bella_core::job::LeaseSpec {
        idle_timeout_secs: 900,
        lease_secs: 1800,
        max_lifetime_secs: 14_400,
    });
    let job = harness.submit(&developer, "app", job_spec).await;
    let offer = worker.start_next().await;
    let attempt = offer.attempt.clone();
    worker
        .events(
            &attempt,
            vec![
                AttemptEvent::Preparing,
                AttemptEvent::EnvironmentReady {
                    endpoints: vec![bella_core::protocol::Endpoint {
                        step: "server".into(),
                        host: "127.0.0.1".into(),
                        port: 8080,
                    }],
                },
            ],
        )
        .await;
    let environments: Vec<bella_core::api::EnvironmentView> = developer.get("/environments").await;
    assert_eq!(environments.len(), 1);
    let environment = environments[0].clone();
    assert_eq!(environment.job_id, job.id);
    assert_eq!(environment.state, bella_core::api::EnvironmentState::Ready);

    // Renewal moves the deadline from now.
    harness.advance(Duration::from_secs(600));
    let renewed: bella_core::api::EnvironmentView = developer
        .action(&format!("/environments/{}/renew", environment.id))
        .await;
    assert!(renewed.effective_deadline > environment.effective_deadline);

    // The idle timeout passes: FinishEnvironment is sent.
    harness.advance(Duration::from_secs(901));
    worker
        .expect_command("FinishEnvironment", |command| match command {
            ControllerCommand::FinishEnvironment { attempt: a, .. } if *a == attempt => Some(()),
            _ => None,
        })
        .await;
    let finishing: bella_core::api::EnvironmentView = developer
        .get(&format!("/environments/{}", environment.id))
        .await;
    assert_eq!(
        finishing.state,
        bella_core::api::EnvironmentState::Finishing
    );
    // A renewal now is refused and changes nothing.
    let refused = developer
        .try_action::<bella_core::api::EnvironmentView>(&format!(
            "/environments/{}/renew",
            environment.id
        ))
        .await;
    assert!(
        refused.is_err(),
        "a finishing environment cannot be renewed"
    );
    let unchanged: bella_core::api::EnvironmentView = developer
        .get(&format!("/environments/{}", environment.id))
        .await;
    assert_eq!(unchanged.effective_deadline, finishing.effective_deadline);
    assert_eq!(unchanged.lease, finishing.lease);

    // Until the worker proves the cleanup the capacity stays held, and the
    // request is repeated.
    assert_eq!(
        harness
            .machine(&worker.machine_id)
            .await
            .reserved
            .memory_bytes,
        GIB
    );
    harness.advance(Duration::from_secs(6));
    worker
        .expect_command("FinishEnvironment again", |command| match command {
            ControllerCommand::FinishEnvironment { attempt: a, .. } if *a == attempt => Some(()),
            _ => None,
        })
        .await;
    assert_eq!(
        harness
            .machine(&worker.machine_id)
            .await
            .reserved
            .memory_bytes,
        GIB
    );

    worker.event(&attempt, exited(Outcome::Succeeded)).await;
    assert_eq!(
        harness
            .machine(&worker.machine_id)
            .await
            .reserved
            .memory_bytes,
        GIB
    );
    worker.event(&attempt, released()).await;
    harness
        .machine_until(&worker.machine_id, "the release", |machine| {
            machine.reserved.is_zero()
        })
        .await;
    let ended: bella_core::api::EnvironmentView = developer
        .get(&format!("/environments/{}", environment.id))
        .await;
    assert_eq!(ended.state, bella_core::api::EnvironmentState::Ended);
    let done = harness
        .job_until(&job.id, "the job to finish", |job| {
            job.phase == JobPhase::Finished
        })
        .await;
    assert_eq!(done.outcome, Some(Outcome::Succeeded));
}

/// A59: an attempt reports success, but the artifact it announced never
/// reached the store. The outcome is recorded; the artifact is listed only
/// once its object exists.
#[tokio::test]
async fn a59_an_announced_artifact_is_listed_only_once_published() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let mut worker = harness.worker("builder").await;
    let job = harness.submit(&developer, "app", spec()).await;
    let offer = worker.start_next().await;
    let content = b"report contents".to_vec();
    let digest = Digest::of_bytes(&content);
    worker
        .events(
            &offer.attempt,
            vec![
                AttemptEvent::Preparing,
                AttemptEvent::ArtifactPublished {
                    path: "report.xml".into(),
                    kind: ArtifactKind::TestReport,
                    digest: digest.clone(),
                    size: content.len() as u64,
                },
                exited(Outcome::Succeeded),
                released(),
            ],
        )
        .await;
    let done = harness
        .job_until(&job.id, "the job to finish", |job| {
            job.phase == JobPhase::Finished
        })
        .await;
    assert_eq!(done.outcome, Some(Outcome::Succeeded));
    let listed: Vec<ArtifactView> = developer.get(&format!("/jobs/{}/artifacts", job.id)).await;
    assert!(
        listed.is_empty(),
        "an artifact without its object is not listed"
    );

    harness
        .api(&worker.token)
        .put_object(&digest, &content)
        .await;
    let listed: Vec<ArtifactView> = developer.get(&format!("/jobs/{}/artifacts", job.id)).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].digest, digest);
    assert_eq!(listed[0].kind, ArtifactKind::TestReport);
}

#[tokio::test]
async fn cancelling_queued_offered_and_running_jobs() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;

    // Queued: nothing is reserved, so it ends at once.
    let queued = harness
        .submit(&developer, "app", spec_with_memory(500))
        .await;
    let cancelled: JobView = developer
        .action(&format!("/jobs/{}/cancel", queued.id))
        .await;
    assert_eq!(cancelled.phase, JobPhase::Finished);
    assert_eq!(cancelled.outcome, Some(Outcome::Cancelled));

    // Offered: the offer is withdrawn and the worker told so.
    let mut worker = harness.worker("builder").await;
    let offered = harness.submit(&developer, "app", spec()).await;
    let (command_id, offer) = worker.expect_offer().await;
    let cancelled: JobView = developer
        .action(&format!("/jobs/{}/cancel", offered.id))
        .await;
    assert_eq!(cancelled.phase, JobPhase::Finished);
    assert_eq!(cancelled.outcome, Some(Outcome::Cancelled));
    worker
        .expect("the Revoke", |message| {
            revoke_for(message, &offer.attempt).then_some(())
        })
        .await;
    // Accepting it now starts nothing.
    worker.accept(&command_id, &offer).await;
    assert_no_start_or_offer(&mut worker, "a cancelled offer").await;
    assert!(harness.machine(&worker.machine_id).await.reserved.is_zero());

    // Running: a request, repeated until the worker shows cleanup, also
    // across a reconnect, and finished only by the release proof.
    let running = harness.submit(&developer, "app", spec()).await;
    let offer = worker.start_next().await;
    worker.event(&offer.attempt, AttemptEvent::Preparing).await;
    let requested: JobView = developer
        .action(&format!("/jobs/{}/cancel", running.id))
        .await;
    assert!(requested.cancel_requested);
    assert_ne!(requested.phase, JobPhase::Finished);
    let is_cancel = |command: &ControllerCommand| match command {
        ControllerCommand::Cancel { attempt, .. } if *attempt == offer.attempt => Some(()),
        _ => None,
    };
    worker.expect_command("Cancel", is_cancel).await;
    harness.advance(Duration::from_secs(6));
    worker.heartbeat().await;
    worker.expect_command("Cancel again", is_cancel).await;

    let enrolled = Enrolled {
        machine_id: worker.machine_id.clone(),
        token: worker.token.clone(),
        inventory: worker.inventory.clone(),
    };
    worker.disconnect().await;
    let (mut worker, verdicts) = FakeWorker::connect(
        &harness,
        &enrolled,
        boot(1),
        2,
        vec![AttemptReport {
            attempt: offer.attempt.clone(),
            job_id: running.id.clone(),
            state: LocalAttemptState::Running,
            last_event_seq: 1,
            reserved: offer.reservation.clone(),
            usage_sampled_at: None,
            usage: None,
        }],
    )
    .await;
    assert_eq!(verdicts.len(), 1);
    assert_eq!(verdicts[0].action, ReconcileAction::Abort);
    worker.heartbeat().await;
    harness.advance(Duration::from_secs(6));
    worker
        .expect_command("Cancel after the reconnect", is_cancel)
        .await;
    assert_eq!(
        harness
            .machine(&worker.machine_id)
            .await
            .reserved
            .memory_bytes,
        GIB
    );

    worker
        .send_event_at(
            &offer.attempt,
            2,
            AttemptEvent::Cleanup {
                state: CleanupState::ProcessesStopped,
                detail: "stopped".into(),
            },
        )
        .await;
    worker.expect_events_acked(&offer.attempt, 2).await;
    worker
        .send_event_at(&offer.attempt, 3, exited(Outcome::Cancelled))
        .await;
    worker.send_event_at(&offer.attempt, 4, released()).await;
    worker.expect_events_acked(&offer.attempt, 4).await;
    let done = harness
        .job_until(&running.id, "the cancelled job to finish", |job| {
            job.phase == JobPhase::Finished
        })
        .await;
    assert_eq!(done.outcome, Some(Outcome::Cancelled));
    assert!(harness.machine(&worker.machine_id).await.reserved.is_zero());
}

/// The first frame must be a `Hello` in a protocol version this controller
/// speaks, naming the machine the token belongs to; anything else is
/// closed with the reason.
#[tokio::test]
async fn the_handshake_refuses_a_wrong_first_frame() {
    use bella_core::machine::LocalControl;
    use bella_core::protocol::{PROTOCOL_VERSION, WorkerMsg};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let harness = Harness::start().await;
    let enrolled = harness.enroll("builder", 4, 8).await;
    let hello = |protocol_version, machine_id: MachineId| WorkerMsg::Hello {
        protocol_version,
        machine_id,
        boot_id: boot(1),
        connection_generation: 1,
        known_epoch: 0,
        inventory: Box::new(enrolled.inventory.clone()),
        policy_revision: 1,
        local_control: LocalControl::default(),
        attempts: Vec::new(),
    };
    let firsts = [
        serde_json::json!({ "type": "heartbeat" }).to_string(),
        serde_json::to_string(&hello(PROTOCOL_VERSION + 1, enrolled.machine_id.clone())).unwrap(),
        serde_json::to_string(&hello(PROTOCOL_VERSION, MachineId::generate())).unwrap(),
    ];
    for first in firsts {
        let mut socket = open_socket(harness.addr(), None, &enrolled.token)
            .await
            .unwrap();
        socket.send(Message::text(first.clone())).await.unwrap();
        let mut reason = None;
        while let Some(Ok(frame)) = socket.next().await {
            match frame {
                Message::Text(text) => match serde_json::from_str(text.as_str()) {
                    Ok(ControllerMsg::Close { reason: given }) => reason = Some(given),
                    _ => panic!("nothing but Close may follow a bad first frame: {text}"),
                },
                Message::Close(_) => break,
                _ => {}
            }
        }
        assert!(
            reason.is_some(),
            "the controller says why it refuses {first}"
        );
    }
    assert!(!harness.machine(&enrolled.machine_id).await.connected);
}

/// One connection per machine: a newer one replaces the older, which is
/// told why.
#[tokio::test]
async fn a_second_connection_replaces_the_first() {
    let harness = Harness::start().await;
    let enrolled = harness.enroll("builder", 16, 64).await;
    let (mut first, _) = FakeWorker::connect(&harness, &enrolled, boot(1), 1, Vec::new()).await;
    let (mut second, _) = FakeWorker::connect(&harness, &enrolled, boot(1), 2, Vec::new()).await;
    let reason = first.expect_close().await;
    assert!(reason.contains("replaced"), "{reason}");
    second.heartbeat().await;
    let developer = harness.developer().await;
    let job = harness.submit(&developer, "app", spec()).await;
    let (_, offer) = second.expect_offer().await;
    assert_eq!(offer.job_id, job.id);
    assert!(harness.machine(&enrolled.machine_id).await.connected);
}

/// A running attempt's execution authority is renewed on its own interval
/// while its machine is connected.
#[tokio::test]
async fn running_attempts_get_their_authority_renewed() {
    let harness = Harness::start_with(|config| {
        config.tuning.authority_renew_interval = Duration::from_millis(50);
    })
    .await;
    let developer = harness.developer().await;
    let mut worker = harness.worker("builder").await;
    harness.submit(&developer, "app", spec()).await;
    let (command_id, offer) = worker.expect_offer().await;
    worker.accept(&command_id, &offer).await;
    let (start_id, granted) = worker.expect_start(&offer.attempt).await;
    worker.ack(&start_id).await;
    harness.advance(Duration::from_secs(10));
    worker.heartbeat().await;
    let (_, renewed) = worker
        .expect_command("RenewAuthority", |command| match command {
            ControllerCommand::RenewAuthority { attempt, authority }
                if *attempt == offer.attempt && authority.valid_until > granted.valid_until =>
            {
                Some(*authority)
            }
            _ => None,
        })
        .await;
    assert_eq!(renewed.hard_deadline, granted.hard_deadline);
}

/// A heartbeat whose sequence skips ahead is not explained away: the
/// connection is closed so that the worker reconnects and reconciles.
#[tokio::test]
async fn a_heartbeat_sequence_gap_forces_a_reconcile() {
    use bella_core::protocol::WorkerMsg;

    let harness = Harness::start().await;
    let mut worker = harness.worker("builder").await;
    worker.heartbeat_message();
    worker.heartbeat_message();
    let skipped = worker.heartbeat_message();
    worker
        .send(WorkerMsg::Heartbeat {
            heartbeat: Box::new(skipped),
        })
        .await;
    let reason = worker.expect_close().await;
    assert!(reason.contains("reconcile"), "{reason}");
}

/// Garbage collection removes unreferenced objects past the grace period
/// and keeps the manifest and files of a snapshot a live job uses.
#[tokio::test]
async fn garbage_collection_keeps_what_live_jobs_need() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let orphan = b"nobody refers to this".to_vec();
    let orphan_digest = Digest::of_bytes(&orphan);
    developer.put_object(&orphan_digest, &orphan).await;
    let source = b"fn main() {}\n".to_vec();
    let job = harness
        .submit(&developer, "app", spec_with_memory(500))
        .await;
    let snapshot: bella_core::api::SnapshotView = developer
        .get(&format!("/snapshots/{}", job.snapshot_id))
        .await;

    // Within the grace period nothing is removed.
    let kept = harness.handle().collect_garbage().await.unwrap();
    assert_eq!(kept.objects_removed, 0);
    assert!(kept.objects_in_grace >= 1);

    harness.advance(Duration::from_secs(2 * 24 * 60 * 60));
    let collected = harness.handle().collect_garbage().await.unwrap();
    assert_eq!(collected.objects_removed, 1, "{collected:?}");
    let status = |digest: Digest| {
        let api = developer.clone();
        async move {
            api.raw(reqwest::Method::HEAD, &format!("/objects/{digest}"))
                .await
                .status()
                .as_u16()
        }
    };
    assert_eq!(status(orphan_digest).await, 404);
    assert_eq!(status(Digest::of_bytes(&source)).await, 200);
    assert_eq!(status(snapshot.manifest_digest.clone()).await, 200);

    // Once the job has finished its snapshot is no longer needed.
    let _: JobView = developer.action(&format!("/jobs/{}/cancel", job.id)).await;
    harness.advance(Duration::from_secs(2 * 24 * 60 * 60));
    let collected = harness.handle().collect_garbage().await.unwrap();
    assert_eq!(collected.objects_removed, 2, "{collected:?}");
    assert_eq!(status(snapshot.manifest_digest).await, 404);
}

/// Planning, the queue, and an administrator renaming, draining and
/// retiring a machine.
#[tokio::test]
async fn plan_queue_and_machine_administration() {
    use bella_core::api::{PlanRequest, PlanResponse, UpdateMachineRequest};

    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let plan = |memory_gib| PlanRequest {
        project: "app".into(),
        spec: spec_with_memory(memory_gib),
        origin_platform: platform(),
    };
    let empty: PlanResponse = developer.post("/plan", &plan(1)).await;
    assert!(!empty.feasible);
    assert!(!empty.issues.is_empty());

    let mut worker = harness.worker("builder").await;
    let fits: PlanResponse = developer.post("/plan", &plan(1)).await;
    assert!(fits.feasible, "{fits:?}");
    assert_eq!(fits.placements.len(), 1);
    assert!(fits.placements[0].eligible_now);
    assert_eq!(fits.placements[0].machine_name, "builder");
    let too_big: PlanResponse = developer.post("/plan", &plan(4096)).await;
    assert!(!too_big.placements[0].eligible_now);
    assert!(too_big.placements[0].blocker.is_some());
    // Planning submits nothing.
    assert!(developer.get::<Vec<JobView>>("/jobs").await.is_empty());

    let admin = harness.admin_api();
    let path = format!("/machines/{}", worker.machine_id);
    let renamed: bella_core::api::MachineView = admin
        .try_patch(
            &path,
            &UpdateMachineRequest {
                name: Some("renamed".into()),
                drain: Some(true),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.name, "renamed");
    assert!(renamed.flags.contains(&AvailabilityFlag::Draining));
    worker
        .expect_command("SetDrain", |command| match command {
            ControllerCommand::SetDrain { draining: true } => Some(()),
            _ => None,
        })
        .await;

    // A draining machine is offered nothing; the job waits in the queue.
    let waiting = harness.submit(&developer, "app", spec()).await;
    assert_no_start_or_offer(&mut worker, "a draining machine").await;
    let queue: bella_core::api::QueueView = developer.get("/queue").await;
    assert_eq!(queue.entries.len(), 1);
    let _: bella_core::api::MachineView = admin
        .try_patch(
            &path,
            &UpdateMachineRequest {
                drain: Some(false),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    let (_, offer) = worker.expect_offer().await;
    assert_eq!(offer.job_id, waiting.id);

    // Retiring closes its connection and its token stops working.
    let token = worker.token.clone();
    let _: bella_core::api::MachineView = admin
        .try_patch(
            &path,
            &UpdateMachineRequest {
                retire: Some(true),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    let reason = worker.expect_close().await;
    assert!(reason.contains("retired"), "{reason}");
    assert_eq!(
        open_socket(harness.addr(), None, &token).await.err(),
        Some(401)
    );
}

#[tokio::test]
async fn never_runnable_jobs_are_automatically_rejected_after_ttl() {
    let harness = Harness::start_with(|config| {
        config.tuning.never_runnable_ttl = Duration::from_secs(60);
    })
    .await;
    let developer_token = harness.token(bella_core::api::Role::Developer).await;
    let developer = harness.api(&developer_token);
    let enrolled = harness.enroll("linux-builder", 8, 32).await;
    let (mut worker, _) = FakeWorker::connect(&harness, &enrolled, boot(1), 1, Vec::new()).await;
    worker.heartbeat().await;

    // Permanently unrunnable: requires a capability no machine has.
    let mut impossible = spec();
    impossible
        .compatibility
        .requires
        .push(bella_core::platform::CapabilityRequirement::named(
            "nonexistent-sdk",
        ));
    let doomed = harness.submit(&developer, "app", impossible).await;
    assert_eq!(doomed.phase, JobPhase::Queued);

    // Wait until the first scheduling pass records `no_compatible_machine`.
    harness
        .job_until(&doomed.id, "never_runnable queue reason", |job| {
            job.queue_reason
                .as_ref()
                .is_some_and(|r| r.code == bella_core::job::QueueReasonCode::NoCompatibleMachine)
        })
        .await;

    // Before TTL expires, the job stays queued with a never_runnable warning.
    harness.advance(Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mid = harness.job(&doomed.id).await;
    assert_eq!(mid.phase, JobPhase::Queued);
    assert!(
        mid.warnings
            .iter()
            .any(|w| w.code == bella_core::api::WarningCode::NeverRunnable),
        "{:?}",
        mid.warnings
    );

    // Once TTL elapses, the controller rejects the job automatically.
    harness.advance(Duration::from_secs(35));
    let rejected = harness
        .job_until(&doomed.id, "automatic rejection", |job| {
            job.phase == JobPhase::Finished
        })
        .await;
    match rejected.outcome {
        Some(Outcome::Rejected { detail }) => {
            assert!(
                detail.contains("automatically rejected") && detail.contains("fix:"),
                "{detail}"
            );
        }
        other => panic!("expected automatic Outcome::Rejected, got {other:?}"),
    }
    let queue: bella_core::api::QueueView = developer.get("/queue").await;
    assert!(queue.entries.is_empty(), "{:?}", queue.entries);
}

#[tokio::test]
async fn stale_dependency_warnings_clear_after_controller_restart() {
    let mut harness = Harness::start_with(|config| {
        config.tuning.never_runnable_ttl = Duration::ZERO;
    })
    .await;
    let developer_token = harness.token(bella_core::api::Role::Developer).await;
    let developer = harness.api(&developer_token);
    let enrolled = harness.enroll("linux-builder", 8, 32).await;
    let (mut worker, _) = FakeWorker::connect(&harness, &enrolled, boot(1), 1, Vec::new()).await;
    worker.heartbeat().await;

    let mut needs_bun = spec();
    needs_bun
        .compatibility
        .requires
        .push(bella_core::platform::CapabilityRequirement::named("bun"));
    let queued = harness.submit(&developer, "app", needs_bun).await;
    assert_eq!(queued.phase, JobPhase::Queued);
    assert!(
        !queued.dependency_warnings.is_empty(),
        "expected initial missing-capability warning for linux-builder"
    );

    // Restart the controller without reconnecting the worker: the dispatch loop
    // begins with an empty in-memory reports map while SQLite still holds the
    // stale warning. The first dispatch pass must clear it.
    drop(worker);
    harness.restart().await;
    let developer = harness.api(&developer_token);

    let cleared = harness
        .job_until(&queued.id, "stale dependency warnings cleared", |job| {
            job.dependency_warnings.is_empty()
        })
        .await;
    assert!(cleared.dependency_warnings.is_empty());

    let reports: bella_core::api::FleetReports = developer.get("/reports").await;
    assert!(
        !reports.findings.iter().any(|f| {
            f.job_id == queued.id && f.kind == bella_core::api::FindingKind::MissingDependency
        }),
        "stale MissingDependency remained in reports: {:?}",
        reports.findings
    );
}

#[tokio::test]
async fn submission_dependency_warnings_respect_historical_memory_growth() {
    use bella_core::api::{FindingKind, FleetReports, UpdateMachineRequest};
    use bella_core::platform::{Capability, CapabilityRequirement, CapabilityState};
    use bella_core::protocol::UsageSummary;

    let harness = Harness::start_with(|config| {
        config.tuning.never_runnable_ttl = Duration::ZERO;
    })
    .await;
    let admin = harness.admin_api();
    let developer = harness.developer().await;

    let small_enrolled = harness.enroll("small-host", 4, 12).await;
    let (mut small, _) =
        FakeWorker::connect(&harness, &small_enrolled, boot(1), 1, Vec::new()).await;
    small.budget = bella_core::resources::ResourceVector::new(4_000, 12 * GIB, 100 * GIB);
    small.heartbeat().await;

    let large_enrolled = harness.enroll("large-host", 4, 32).await;
    let (mut large, _) =
        FakeWorker::connect(&harness, &large_enrolled, boot(2), 1, Vec::new()).await;
    large.budget = bella_core::resources::ResourceVector::new(4_000, 32 * GIB, 100 * GIB);
    let mut large_inv = large.inventory.clone();
    large_inv.revision += 1;
    large_inv.capabilities.push(Capability {
        name: "android-sdk".into(),
        version: Some("37.0".into()),
        state: CapabilityState::Installed,
        attributes: Default::default(),
    });
    large
        .send(WorkerMsg::InventoryChanged {
            inventory: Box::new(large_inv),
        })
        .await;
    large.heartbeat().await;

    // Wait until `large-host` advertises `android-sdk`.
    eventually("large-host advertises android-sdk", || async {
        let m = harness.machine(&large.machine_id).await;
        m.inventory
            .capabilities
            .iter()
            .any(|c| c.name == "android-sdk" && c.state == CapabilityState::Installed)
            .then_some(())
    })
    .await;

    let mut android = spec_with_memory(10);
    android.recipe = "mobile-android".into();
    android
        .compatibility
        .requires
        .push(CapabilityRequirement::named("android-sdk"));

    // Run 1 on large-host records 14 GiB peak memory so historical growth lifts
    // effective memory above small-host's 12 GiB ceiling.
    let first = harness.submit(&developer, "app", android.clone()).await;
    let offer = large.start_next().await;
    assert_eq!(offer.job_id, first.id);
    large.event(&offer.attempt, AttemptEvent::Preparing).await;
    harness.clock.advance(Duration::from_secs(30));
    large
        .events(
            &offer.attempt,
            vec![
                AttemptEvent::Exited {
                    outcome: Outcome::Succeeded,
                    usage: UsageSummary {
                        cpu_time_ms: 15_000,
                        memory_current_bytes: 14 * GIB,
                        memory_peak_bytes: 14 * GIB,
                        ..UsageSummary::default()
                    },
                },
                released(),
            ],
        )
        .await;
    harness
        .job_until(&first.id, "first android job finishes", |j| {
            j.phase == JobPhase::Finished && j.cleanup == CleanupState::Released
        })
        .await;

    // Drain large-host so the second submission stays queued for inspection.
    let _: bella_core::api::MachineView = admin
        .try_patch(
            &format!("/machines/{}", large.machine_id),
            &UpdateMachineRequest {
                drain: Some(true),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    large
        .expect_command("SetDrain", |command| match command {
            ControllerCommand::SetDrain { draining: true } => Some(()),
            _ => None,
        })
        .await;

    let second = harness.submit(&developer, "app", android).await;
    assert_eq!(second.phase, JobPhase::Queued);
    assert!(
        second.dependency_warnings.is_empty(),
        "small-host is permanently too small after historical growth and must not emit missing-capability warnings: {:?}",
        second.dependency_warnings
    );

    let reports: FleetReports = developer.get("/reports").await;
    assert!(
        !reports
            .findings
            .iter()
            .any(|f| f.job_id == second.id && f.kind == FindingKind::MissingDependency),
        "unexpected MissingDependency report: {:?}",
        reports.findings
    );
}

#[tokio::test]
async fn consecutive_capacity_rejections_pause_machine_until_next_heartbeat() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let mut worker = harness.worker("builder").await;

    // Submit three jobs that each take most of the worker's memory so only
    // one can be offered at a time.
    let _j1 = harness
        .submit(&developer, "app", spec_with_memory(30))
        .await;
    let _j2 = harness
        .submit(&developer, "app", spec_with_memory(30))
        .await;
    let _j3 = harness
        .submit(&developer, "app", spec_with_memory(30))
        .await;

    // First rejection lets a second queued job try once.
    let (cmd1, offer1) = worker.expect_offer().await;
    worker
        .reply(
            &cmd1,
            &offer1,
            OfferDecision::Rejected {
                code: QueueReasonCode::ForegroundProtection,
                message: "foreground pressure".into(),
            },
        )
        .await;

    // Second consecutive host-wide capacity rejection pauses offers to this
    // worker until its fresh heartbeat arrives, preventing queue-wide storms.
    let (cmd2, offer2) = worker.expect_offer().await;
    assert_ne!(offer2.job_id, offer1.job_id);
    worker
        .reply(
            &cmd2,
            &offer2,
            OfferDecision::Rejected {
                code: QueueReasonCode::ForegroundProtection,
                message: "foreground pressure".into(),
            },
        )
        .await;
    assert_no_start_or_offer(&mut worker, "while in capacity cooldown before heartbeat").await;

    // Once the worker sends a fresh heartbeat, dispatch immediately offers the
    // third job against the updated budget.
    worker.heartbeat().await;
    let (_, offer3) = worker.expect_offer().await;
    assert_ne!(offer3.job_id, offer1.job_id);
    assert_ne!(offer3.job_id, offer2.job_id);
}
