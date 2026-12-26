//! Reproducible benchmark for worker materialization and journal reporting hot paths.

use bella_core::ids::{AttemptId, BootId, Digest, JobId, ProjectId, SnapshotId};
use bella_core::job::{CommandSpec, JobSpec, StepKind, StepSpec};
use bella_core::protocol::{
    AttemptRef, ExecutionAuthority, LocalAttemptState, LogStream, Offer, ReleaseProof,
};
use bella_core::resources::{ResourceEnvelope, ResourceVector};
use bella_core::snapshot::{Entry, Manifest, RootManifest};
use bella_core::store::ObjectStore;
use bella_core::{ManualClock, UnixMillis};
use bella_journal::Journal;
use bella_materialize::{MaterializeOptions, materialize};
use bella_store::{FsStore, StoreOptions};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

const START: UnixMillis = UnixMillis(1_800_000_000_000);

fn report(name: &str, iters: u32, elapsed: Duration) {
    let total_ms = elapsed.as_secs_f64() * 1000.0;
    let per_ms = total_ms / f64::from(iters);
    println!("METRIC {name:<34} iters={iters:<4} total_ms={total_ms:9.2} per_op_ms={per_ms:8.3}");
}

fn bench_materialize() {
    let store_dir = tempfile::tempdir().unwrap();
    let store = FsStore::open_with(
        store_dir.path().join("objects"),
        StoreOptions {
            durable: false,
            ..StoreOptions::default()
        },
    )
    .unwrap();

    let mut entries = Vec::with_capacity(1_500);
    for i in 0..1_500 {
        let body = format!(
            "// file {i}\npub fn f_{i}() -> usize {{ {} }}\n{}",
            i * 31,
            "let _pad = 1234567890usize;\n".repeat(40)
        );
        let (digest, size) = store.put(&mut Cursor::new(body.as_bytes()), None).unwrap();
        entries.push(Entry::File {
            path: format!("pkg_{:02}/sub_{:02}/file_{i:04}.rs", i % 15, (i / 15) % 10),
            digest,
            size,
            executable: false,
        });
    }
    let manifest = Manifest::new(vec![RootManifest {
        mount: ".".into(),
        entries,
    }]);

    let iters = 3;
    let opts = MaterializeOptions {
        max_total_bytes: 1 << 30,
        max_files: 100_000,
        threads: 4,
    };
    let t0 = Instant::now();
    for _ in 0..iters {
        let dest = tempfile::tempdir().unwrap();
        let rep = materialize(&manifest, &store, dest.path(), &opts).unwrap();
        assert_eq!(rep.files, 1_500);
    }
    report("worker_materialize_1500_files", iters, t0.elapsed());

    let opts8 = MaterializeOptions {
        max_total_bytes: 1 << 30,
        max_files: 100_000,
        threads: 8,
    };
    let t0 = Instant::now();
    for _ in 0..iters {
        let dest = tempfile::tempdir().unwrap();
        let rep = materialize(&manifest, &store, dest.path(), &opts8).unwrap();
        assert_eq!(rep.files, 1_500);
    }
    report("worker_materialize_1500_8t", iters, t0.elapsed());
}

fn make_offer(i: usize, boot_time: UnixMillis) -> Offer {
    let attempt_id = AttemptId::generate();
    let job_id = JobId::generate();
    let project_id = ProjectId::generate();
    let snap = SnapshotId(Digest::of_bytes(format!("snap-{i}").as_bytes()));
    let spec = JobSpec {
        recipe: "build".into(),
        recipe_digest: Digest::of_bytes(b"recipe"),
        steps: vec![StepSpec {
            name: "build".into(),
            kind: StepKind::Task,
            command: CommandSpec::Argv {
                argv: vec!["true".into()],
            },
            cwd: None,
            env: BTreeMap::new(),
            depends_on: Vec::new(),
            readiness: None,
            timeout_secs: Some(60),
            no_output_timeout_secs: None,
            resources: None,
            ports: Vec::new(),
        }],
        envelope: ResourceEnvelope::fixed(ResourceVector::new(1000, 1 << 30, 0)),
        compatibility: Default::default(),
        placement: Default::default(),
        priority: Default::default(),
        retry_class: Default::default(),
        max_attempts: 1,
        timeout_secs: 60,
        cleanup_timeout_secs: 30,
        no_output_timeout_secs: None,
        cloud: Default::default(),
        source_lan_only: false,
        outputs: Default::default(),
        environment: None,
        env: BTreeMap::new(),
        caches: Vec::new(),
        auto_size: true,
        disconnected_continuation_secs: 0,
        parallelism: None,
    };
    Offer {
        attempt: AttemptRef {
            attempt_id,
            generation: 1,
        },
        job_id,
        project_id,
        snapshot_id: snap.clone(),
        manifest_digest: snap.digest().clone(),
        spec,
        reservation: ResourceVector::new(1000, 1 << 30, 0),
        policy_revision: 1,
        expires_at: UnixMillis(boot_time.0 + 60_000),
    }
}

fn bench_journal() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::at(START));
    let journal = Journal::open(dir.path().join("journal.sqlite"), clock).unwrap();
    let boot = BootId::generate();
    journal.recover(&boot).unwrap();

    // Populate 300 released historical attempts to simulate 1h retention
    for i in 0..300 {
        let offer = make_offer(i, START);
        journal.hold_offer(&offer).unwrap();
        journal
            .authorize_start(
                &offer.attempt,
                ExecutionAuthority {
                    valid_until: UnixMillis(START.0 + 60_000),
                    disconnected_continuation_secs: 0,
                    hard_deadline: UnixMillis(START.0 + 120_000),
                },
            )
            .unwrap();
        journal
            .set_state(&offer.attempt.attempt_id, LocalAttemptState::Cleaning)
            .unwrap();
        journal
            .release(
                &offer.attempt,
                ReleaseProof {
                    scope_empty: true,
                    workspace_removed: true,
                    method: "bench".into(),
                },
            )
            .unwrap();
    }

    // One active attempt for log streaming benchmark
    let active_offer = make_offer(999, START);
    let active_id = active_offer.attempt.attempt_id.clone();
    journal.hold_offer(&active_offer).unwrap();
    journal
        .authorize_start(
            &active_offer.attempt,
            ExecutionAuthority {
                valid_until: UnixMillis(START.0 + 60_000),
                disconnected_continuation_secs: 0,
                hard_deadline: UnixMillis(START.0 + 120_000),
            },
        )
        .unwrap();

    // Measure reports() + expire() with 300 retained released attempts
    let iters = 20;
    let t0 = Instant::now();
    for _ in 0..iters {
        let reps = journal.reports().unwrap();
        assert!(!reps.is_empty());
        let _ = journal.expire(START).unwrap();
    }
    report("journal_reports_expire_300rel", iters, t0.elapsed());

    // Measure 100 log produced + ack cycles (unbatched & batched)
    let t0 = Instant::now();
    for i in 1..=100u64 {
        let offset = i * 32_768;
        journal
            .record_log_produced(&active_id, "build", LogStream::Stdout, offset)
            .unwrap();
        journal
            .ack_log(&active_id, "build", LogStream::Stdout, offset)
            .unwrap();
    }
    report("journal_log_cycle_100", 1, t0.elapsed());

    let prod_batch: Vec<_> = (1..=100u64)
        .map(|i| (&active_id, "build", LogStream::Stderr, i * 32_768))
        .collect();
    let t0 = Instant::now();
    journal.record_log_produced_batch(&prod_batch).unwrap();
    journal.ack_log_batch(&prod_batch).unwrap();
    report("journal_log_batch_100", 1, t0.elapsed());
}

fn main() {
    bench_materialize();
    bench_journal();
}
