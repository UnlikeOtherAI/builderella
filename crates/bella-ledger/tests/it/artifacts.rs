use crate::common::{exited, fixture, lost, proof, released, spec};
use bella_core::api::{ArtifactInput, BuildClaim};
use bella_core::ids::Digest;
use bella_core::job::Outcome;
use bella_core::protocol::{ArtifactKind, AttemptEvent};
use bella_ledger::{LedgerError, LiveDigests, RetentionPolicy};
use std::collections::BTreeSet;
use std::time::Duration;

fn published(path: &str, kind: ArtifactKind, content: &[u8]) -> AttemptEvent {
    AttemptEvent::ArtifactPublished {
        path: path.into(),
        kind,
        digest: Digest::of_bytes(content),
        size: content.len() as u64,
    }
}

#[test]
fn artifacts_are_recorded_with_their_provenance() {
    let f = fixture();
    let machine = f.machine("builder");
    let job = f.submit("app");
    let attempt = f.start(&job, &machine);
    f.events(
        &attempt,
        1,
        vec![
            AttemptEvent::Preparing,
            published("target/app", ArtifactKind::Artifact, b"binary"),
            published("reports/junit.xml", ArtifactKind::TestReport, b"<xml/>"),
        ],
    );
    let listed = f
        .ledger
        .record_artifact(
            &attempt,
            "target/app.dSYM",
            ArtifactKind::Artifact,
            &Digest::of_bytes(b"symbols"),
            7,
        )
        .unwrap();
    assert_eq!(listed.len(), 3);

    let artifacts = f.ledger.job_artifacts(&job).unwrap();
    assert_eq!(artifacts, listed);
    let summary: Vec<_> = artifacts
        .iter()
        .map(|a| (a.kind, a.path.as_str(), a.size))
        .collect();
    assert_eq!(
        summary,
        [
            (ArtifactKind::Artifact, "target/app", 6),
            (ArtifactKind::Artifact, "target/app.dSYM", 7),
            (ArtifactKind::TestReport, "reports/junit.xml", 6)
        ]
    );
    let snapshot = f.ledger.job(&job).unwrap().snapshot_id;
    for artifact in &artifacts {
        assert_eq!(artifact.job_id, job);
        assert_eq!(artifact.attempt_id, attempt.attempt_id);
        assert_eq!(
            artifact.snapshot_id, snapshot,
            "results stay tied to their source"
        );
    }
    assert_eq!(artifacts[0].digest, Digest::of_bytes(b"binary"));

    // Publishing a path again replaces it and keeps its id.
    f.events(
        &attempt,
        4,
        vec![published("target/app", ArtifactKind::Artifact, b"rebuilt!")],
    );
    let again = f.ledger.job_artifacts(&job).unwrap();
    assert_eq!(again.len(), 3);
    assert_eq!(again[0].id, artifacts[0].id);
    assert_eq!(again[0].digest, Digest::of_bytes(b"rebuilt!"));
    assert_eq!(again[0].size, 8);

    // Results are closed once the attempt is released.
    f.events(&attempt, 5, vec![exited(Outcome::Succeeded), released()]);
    assert!(matches!(
        f.ledger.record_artifact(
            &attempt,
            "late",
            ArtifactKind::Artifact,
            &Digest::of_bytes(b"late"),
            4
        ),
        Err(LedgerError::InvalidState(_))
    ));
    assert_eq!(f.ledger.job_artifacts(&job).unwrap().len(), 3);
    assert_eq!(
        f.ledger
            .attempt_artifacts(&attempt.attempt_id)
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn a_job_shows_the_artifacts_of_its_current_attempt() {
    let f = fixture();
    let machine = f.machine("builder");
    let job = f.submit("app");
    let first = f.start(&job, &machine);
    f.events(
        &first,
        1,
        vec![
            published("partial.log", ArtifactKind::Artifact, b"partial"),
            exited(lost()),
        ],
    );
    f.ledger.record_release(&first, &proof()).unwrap();
    // While the retry has produced nothing, the job has no results.
    let second = f.start(&job, &machine);
    assert!(f.ledger.job_artifacts(&job).unwrap().is_empty());
    f.events(
        &second,
        1,
        vec![published("target/app", ArtifactKind::Artifact, b"binary")],
    );
    f.events(&second, 2, vec![exited(Outcome::Succeeded), released()]);

    let current = f.ledger.job_artifacts(&job).unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].path, "target/app");
    assert_eq!(current[0].attempt_id, second.attempt_id);
    let earlier = f.ledger.attempt_artifacts(&first.attempt_id).unwrap();
    assert_eq!(earlier.len(), 1);
    assert_eq!(earlier[0].path, "partial.log");
}

#[test]
fn live_digests_cover_unfinished_snapshots_and_retained_artifacts() {
    let f = fixture();
    let machine = f.machine("builder");
    assert_eq!(f.ledger.live_digests().unwrap(), LiveDigests::default());

    let manifest = |project: &str| Digest::of_bytes(format!("manifest of {project}").as_bytes());
    // A registered snapshot that no job uses is not live.
    f.snapshot("unused", "unused");
    assert!(
        f.ledger
            .live_digests()
            .unwrap()
            .snapshot_manifests
            .is_empty()
    );

    let app = f.submit("app");
    let lib = f.submit("lib");
    let second_app = f.submit_spec("app", spec());
    assert_eq!(
        f.ledger.live_digests().unwrap().snapshot_manifests,
        BTreeSet::from([manifest("app"), manifest("lib")])
    );

    // `lib` finishes: its source is no longer needed, its artifact is.
    let attempt = f.start(&lib, &machine);
    f.events(
        &attempt,
        1,
        vec![published("lib.a", ArtifactKind::Artifact, b"archive")],
    );
    assert!(
        f.ledger
            .live_digests()
            .unwrap()
            .artifacts
            .contains(&Digest::of_bytes(b"archive"))
    );
    f.events(&attempt, 2, vec![exited(Outcome::Succeeded), released()]);
    let live = f.ledger.live_digests().unwrap();
    assert_eq!(live.snapshot_manifests, BTreeSet::from([manifest("app")]));
    assert_eq!(
        live.artifacts,
        BTreeSet::from([Digest::of_bytes(b"archive")])
    );

    // A snapshot stays live until every job that uses it has finished.
    f.ledger.request_cancel(&app).unwrap();
    assert_eq!(
        f.ledger.live_digests().unwrap().snapshot_manifests,
        BTreeSet::from([manifest("app")])
    );
    f.ledger.request_cancel(&second_app).unwrap();
    assert!(
        f.ledger
            .live_digests()
            .unwrap()
            .snapshot_manifests
            .is_empty()
    );
}

#[test]
fn maintenance_prunes_expired_artifacts_and_clears_result_cache_key() {
    let f = fixture();
    let machine = f.machine("builder");
    let job = f.submit("app");
    let attempt = f.start(&job, &machine);
    let digest = Digest::of_bytes(b"big-build-output");
    f.events(
        &attempt,
        1,
        vec![
            published(
                "dist/app.tar.zst",
                ArtifactKind::Artifact,
                b"big-build-output",
            ),
            exited(Outcome::Succeeded),
            released(),
        ],
    );
    assert!(f.ledger.live_digests().unwrap().artifacts.contains(&digest));

    // Within retention: artifacts stay live.
    f.clock.advance(Duration::from_secs(6 * 86_400));
    let early = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(early.artifacts_pruned, 0);
    assert!(f.ledger.live_digests().unwrap().artifacts.contains(&digest));

    // Past the 7-day retention window: artifacts are pruned and unreferenced.
    f.clock.advance(Duration::from_secs(2 * 86_400));
    let pruned = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(pruned.artifacts_pruned, 1);
    assert!(!f.ledger.live_digests().unwrap().artifacts.contains(&digest));
    assert!(f.ledger.job_artifacts(&job).unwrap().is_empty());
}

#[test]
fn rejected_offer_exposes_release_reason_and_rejection_detail() {
    use bella_core::job::QueueReasonCode;
    use bella_core::protocol::OfferDecision;

    let f = fixture();
    let machine = f.machine("builder");
    let job = f.submit("app");
    let offer = f.offer(&job, &machine);
    f.ledger
        .record_offer_reply(
            &offer,
            &OfferDecision::Rejected {
                code: QueueReasonCode::ForegroundProtection,
                message: "only 6.2 GiB of available memory remains".into(),
            },
        )
        .unwrap();

    let view = f.ledger.job(&job).unwrap();
    assert_eq!(view.attempts.len(), 1);
    assert_eq!(view.attempts[0].release_reason.as_deref(), Some("rejected"));
    assert_eq!(
        view.attempts[0].rejection_detail.as_deref(),
        Some(
            "the machine rejected the offer (foreground_protection): only 6.2 GiB of available memory remains"
        )
    );
}

#[test]
fn maintenance_prunes_old_finished_artifacts_while_preserving_active_and_consumed_ones() {
    let f = fixture();
    let machine = f.machine("builder");

    // 1. Old finished job whose artifact should be pruned after retention.
    let old_job = f.submit("app");
    let old_att = f.start(&old_job, &machine);
    f.events(
        &old_att,
        1,
        vec![
            published("old.bin", ArtifactKind::Artifact, b"old-artifact"),
            exited(Outcome::Succeeded),
            released(),
        ],
    );

    // 2. Old finished producer job referenced by a non-finished distributed consumer.
    let producer = f.submit("app");
    let producer_att = f.start(&producer, &machine);
    f.events(
        &producer_att,
        1,
        vec![
            published("lib.a", ArtifactKind::Artifact, b"producer-artifact"),
            exited(Outcome::Succeeded),
            released(),
        ],
    );
    let mut consumer_spec = spec();
    consumer_spec.source_lan_only = true;
    let mut consumer_req = f.request("app", consumer_spec);
    consumer_req.build = Some(BuildClaim {
        key: "consumer-build".into(),
        digest: Digest::of_bytes(b"consumer-task"),
        share: false,
        imports: vec![ArtifactInput {
            job_id: producer.clone(),
            path: "lib.a".into(),
        }],
    });
    let consumer = f.ledger.submit_job(&f.dev, None, &consumer_req).unwrap().id;

    // 3. Active (non-finished) job with an already-published artifact.
    let active_job = f.submit("app");
    let active_att = f.start(&active_job, &machine);
    f.events(
        &active_att,
        1,
        vec![published(
            "live.bin",
            ArtifactKind::Artifact,
            b"live-artifact",
        )],
    );

    // Advance 6 days (still within default 7-day artifact retention).
    f.advance_secs(6 * 24 * 3600);
    // 4. Recent finished job created at day 6.
    let recent_job = f.submit("app");
    let recent_att = f.start(&recent_job, &machine);
    f.events(
        &recent_att,
        1,
        vec![
            published("recent.bin", ArtifactKind::Artifact, b"recent-artifact"),
            exited(Outcome::Succeeded),
            released(),
        ],
    );

    // Advance 2 more days (old_job & producer are 8 days old; recent_job is 2 days old).
    f.advance_secs(2 * 24 * 3600);

    let report = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(report.artifacts_pruned, 1);

    let live = f.ledger.live_digests().unwrap();
    assert!(
        !live.artifacts.contains(&Digest::of_bytes(b"old-artifact")),
        "old finished job artifact should be pruned from live_digests"
    );
    assert!(
        live.artifacts
            .contains(&Digest::of_bytes(b"producer-artifact")),
        "producer artifact referenced by active consumer must be kept"
    );
    assert!(
        live.artifacts.contains(&Digest::of_bytes(b"live-artifact")),
        "active job artifact must be kept"
    );
    assert!(
        live.artifacts
            .contains(&Digest::of_bytes(b"recent-artifact")),
        "recent finished job artifact must be kept"
    );
    assert!(f.ledger.job_artifacts(&old_job).unwrap().is_empty());

    // Once the distributed-build consumer finishes, the old producer's artifact can be pruned.
    f.ledger.request_cancel(&consumer).unwrap();
    let policy = RetentionPolicy {
        artifacts: Duration::from_secs(7 * 24 * 3600),
        ..RetentionPolicy::default()
    };
    let after_consumer = f.ledger.maintenance(policy).unwrap();
    assert_eq!(after_consumer.artifacts_pruned, 1);
    assert!(
        !f.ledger
            .live_digests()
            .unwrap()
            .artifacts
            .contains(&Digest::of_bytes(b"producer-artifact"))
    );
}

#[test]
fn maintenance_prunes_oldest_artifacts_to_stay_within_max_artifact_bytes() {
    let f = fixture();
    let machine = f.machine("builder");

    let payload_a = vec![b'a'; 1000];
    let payload_b = vec![b'b'; 1000];
    let payload_c = vec![b'c'; 1000];
    let payload_active = vec![b'x'; 1000];
    let payload_producer = vec![b'p'; 1000];

    // 1. Oldest finished job (should be evicted first once past min age).
    let job_a = f.submit("app");
    let att_a = f.start(&job_a, &machine);
    f.events(
        &att_a,
        1,
        vec![
            published("a.bin", ArtifactKind::Artifact, &payload_a),
            exited(Outcome::Succeeded),
            released(),
        ],
    );

    // 2. Oldest-tier finished producer referenced by an unresolved consumer (must be kept).
    let producer = f.submit("app");
    let producer_att = f.start(&producer, &machine);
    f.events(
        &producer_att,
        1,
        vec![
            published("p.bin", ArtifactKind::Artifact, &payload_producer),
            exited(Outcome::Succeeded),
            released(),
        ],
    );
    let mut consumer_spec = spec();
    consumer_spec.source_lan_only = true;
    let mut consumer_req = f.request("app", consumer_spec);
    consumer_req.build = Some(BuildClaim {
        key: "budget-consumer".into(),
        digest: Digest::of_bytes(b"budget-consumer-task"),
        share: false,
        imports: vec![ArtifactInput {
            job_id: producer.clone(),
            path: "p.bin".into(),
        }],
    });
    let _consumer = f.ledger.submit_job(&f.dev, None, &consumer_req).unwrap().id;

    // 3. Active job with published artifact (must be kept).
    let active_job = f.submit("app");
    let active_att = f.start(&active_job, &machine);
    f.events(
        &active_att,
        1,
        vec![published(
            "active.bin",
            ArtifactKind::Artifact,
            &payload_active,
        )],
    );

    f.advance_secs(60);

    // 4. Second finished job (evicted second if still over budget).
    let job_b = f.submit("app");
    let att_b = f.start(&job_b, &machine);
    f.events(
        &att_b,
        1,
        vec![
            published("b.bin", ArtifactKind::Artifact, &payload_b),
            exited(Outcome::Succeeded),
            released(),
        ],
    );

    // Advance 3 hours so job_a, producer, active_job, and job_b are past the 2h min age.
    f.advance_secs(3 * 3600);

    // 5. Fresh finished job (younger than 2h min age — protected from budget eviction).
    let job_c = f.submit("app");
    let att_c = f.start(&job_c, &machine);
    f.events(
        &att_c,
        1,
        vec![
            published("c.bin", ArtifactKind::Artifact, &payload_c),
            exited(Outcome::Succeeded),
            released(),
        ],
    );

    // Total deduplicated artifact bytes = 5000. Cap at 3500 -> excess 1500.
    // Eligible finished jobs past min age: job_a (1000) and job_b (1000).
    // Both job_a and job_b are pruned (bringing total to 3000 <= 3500);
    // producer, active_job, and fresh job_c stay live.
    let policy = RetentionPolicy {
        max_artifact_bytes: Some(3500),
        artifact_min_age: Duration::from_secs(2 * 3600),
        ..RetentionPolicy::default()
    };
    let report = f.ledger.maintenance(policy).unwrap();
    assert_eq!(report.artifacts_pruned, 2);

    let live = f.ledger.live_digests().unwrap();
    assert!(!live.artifacts.contains(&Digest::of_bytes(&payload_a)));
    assert!(!live.artifacts.contains(&Digest::of_bytes(&payload_b)));
    assert!(
        live.artifacts
            .contains(&Digest::of_bytes(&payload_producer))
    );
    assert!(live.artifacts.contains(&Digest::of_bytes(&payload_active)));
    assert!(live.artifacts.contains(&Digest::of_bytes(&payload_c)));
    assert!(f.ledger.job_artifacts(&job_a).unwrap().is_empty());
    assert!(f.ledger.job_artifacts(&job_b).unwrap().is_empty());

    // Even with a stricter cap (500 bytes), fresh job_c (< 2h min age),
    // active_job, and unresolved producer must NOT be evicted.
    let stricter = RetentionPolicy {
        max_artifact_bytes: Some(500),
        artifact_min_age: Duration::from_secs(2 * 3600),
        ..RetentionPolicy::default()
    };
    let protected = f.ledger.maintenance(stricter).unwrap();
    assert_eq!(protected.artifacts_pruned, 0);
    assert!(
        f.ledger
            .live_digests()
            .unwrap()
            .artifacts
            .contains(&Digest::of_bytes(&payload_c))
    );

    // Once job_c passes min age, it can be pruned to satisfy the cap.
    f.advance_secs(3 * 3600);
    let after_min_age = f.ledger.maintenance(stricter).unwrap();
    assert_eq!(after_min_age.artifacts_pruned, 1);
    assert!(
        !f.ledger
            .live_digests()
            .unwrap()
            .artifacts
            .contains(&Digest::of_bytes(&payload_c))
    );
}

#[test]
fn maintenance_byte_budget_counts_deduplicated_digests_once() {
    let f = fixture();
    let machine = f.machine("builder");
    let shared = vec![b's'; 1000];

    for _ in 0..3 {
        let job = f.submit("app");
        let att = f.start(&job, &machine);
        f.events(
            &att,
            1,
            vec![
                published("shared.bin", ArtifactKind::Artifact, &shared),
                exited(Outcome::Succeeded),
                released(),
            ],
        );
    }

    f.advance_secs(3 * 3600);

    // Three jobs reference the same 1000-byte digest: deduplicated size is 1000 <= 1200.
    let policy = RetentionPolicy {
        max_artifact_bytes: Some(1200),
        artifact_min_age: Duration::from_secs(2 * 3600),
        ..RetentionPolicy::default()
    };
    let report = f.ledger.maintenance(policy).unwrap();
    assert_eq!(report.artifacts_pruned, 0);
    assert!(
        f.ledger
            .live_digests()
            .unwrap()
            .artifacts
            .contains(&Digest::of_bytes(&shared))
    );
}
