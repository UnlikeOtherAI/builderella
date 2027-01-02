//! Reproducible micro- and integration-benchmark suite for selection,
//! ledger reporting queries, and controller HTTP hot paths.

use bella_core::api::{ListJobsQuery, ProjectPolicy, Role, SubmitJobRequest};
use bella_core::ids::{BootId, Digest, JobId, MachineId, ProjectId, SessionId};
use bella_core::job::{CommandSpec, JobSpec, LeaseSpec, Outcome, Priority, StepKind, StepSpec};
use bella_core::machine::{Hardware, Inventory, MachinePolicy, MachineProfile, OsInfo};
use bella_core::platform::{
    Arch, Capability, CapabilityRequirement, CapabilityState, Compatibility, Os, Platform,
    PlatformSelector,
};
use bella_core::protocol::{
    AttemptEvent, AttemptEventMsg, LogChunk, LogStream, OfferDecision, ReleaseProof, UsageSummary,
};
use bella_core::resources::{EnforcementReport, ResourceEnvelope, ResourceVector};
use bella_core::snapshot::{Consistency, Entry, Manifest, RootManifest, SnapshotMeta};
use bella_core::{ManualClock, UnixMillis};
use bella_ledger::{Ledger, NewMachine, NewSnapshot};
use bella_scheduler::{
    FleetState, HeldAttempt, MachineState, ProjectState, QueuedJob, SchedulerConfig,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const GIB: u64 = 1024 * 1024 * 1024;
const START: UnixMillis = UnixMillis(1_800_000_000_000);

fn report(name: &str, iters: u32, elapsed: Duration) {
    let total_ms = elapsed.as_secs_f64() * 1000.0;
    let per_ms = total_ms / f64::from(iters);
    println!("METRIC {name:<34} iters={iters:<4} total_ms={total_ms:9.2} per_op_ms={per_ms:8.3}");
}

fn cap(name: &str, version: &str) -> Capability {
    Capability {
        name: name.to_string(),
        version: Some(version.to_string()),
        state: CapabilityState::Installed,
        attributes: BTreeMap::new(),
    }
}

fn make_caps(idx: usize) -> Vec<Capability> {
    let mut caps = vec![
        cap("rust", "1.89.0"),
        cap("cargo", "1.89.0"),
        cap("node", "22.12.0"),
        cap("npm", "10.9.0"),
        cap("pnpm", "9.15.0"),
        cap("python", "3.12.4"),
        cap("git", "2.45.0"),
        cap("cmake", "3.30.0"),
        cap("ninja", "1.12.1"),
        cap("docker", "27.1.0"),
        cap("jdk", "17.0.9"),
        cap("jdk", "21.0.4"),
        cap("gradle", "8.10.0"),
        cap("go", "1.23.2"),
        cap("clang", "18.1.8"),
        cap("gcc", "14.2.0"),
        cap("pkg-config", "0.29.2"),
        cap("sqlite3", "3.46.0"),
        cap("curl", "8.9.1"),
        cap("playwright-chromium", "1148"),
    ];
    if idx.is_multiple_of(7) {
        caps.last_mut().unwrap().state = CapabilityState::Unhealthy;
    }
    caps
}

fn make_spec(
    recipe: &str,
    cpu_milli: u64,
    mem_gib: u64,
    priority: Priority,
    with_req: bool,
) -> JobSpec {
    let mut requires = Vec::new();
    if with_req {
        requires.push(CapabilityRequirement {
            name: "rust".into(),
            version: Some(">=1.89".into()),
            attributes: BTreeMap::new(),
        });
        requires.push(CapabilityRequirement {
            name: "node".into(),
            version: Some(">=22".into()),
            attributes: BTreeMap::new(),
        });
        requires.push(CapabilityRequirement::named("playwright-chromium"));
    }
    let mut env = BTreeMap::new();
    for i in 0..8 {
        env.insert(
            format!("BUILD_VAR_{i}"),
            format!("value_{i}_padding_for_realistic_spec"),
        );
    }
    JobSpec {
        recipe: recipe.into(),
        recipe_digest: Digest::of_bytes(recipe.as_bytes()),
        steps: vec![
            StepSpec {
                name: "fmt".into(),
                kind: StepKind::Task,
                command: CommandSpec::Argv {
                    argv: vec!["cargo".into(), "fmt".into(), "--check".into()],
                },
                cwd: None,
                env: BTreeMap::new(),
                depends_on: Vec::new(),
                readiness: None,
                timeout_secs: Some(300),
                no_output_timeout_secs: None,
                resources: None,
                ports: Vec::new(),
            },
            StepSpec {
                name: "test".into(),
                kind: StepKind::Task,
                command: CommandSpec::Argv {
                    argv: vec!["cargo".into(), "test".into(), "--workspace".into()],
                },
                cwd: None,
                env: BTreeMap::new(),
                depends_on: vec!["fmt".into()],
                readiness: None,
                timeout_secs: Some(1800),
                no_output_timeout_secs: None,
                resources: None,
                ports: Vec::new(),
            },
        ],
        envelope: ResourceEnvelope::fixed(
            ResourceVector::new(cpu_milli, mem_gib * GIB, 5 * GIB).with_token("build-slot", 1),
        ),
        compatibility: Compatibility {
            build_hosts: vec![PlatformSelector::default()],
            requires,
            ..Compatibility::default()
        },
        placement: Default::default(),
        priority,
        retry_class: Default::default(),
        max_attempts: 1,
        timeout_secs: 3600,
        cleanup_timeout_secs: 60,
        no_output_timeout_secs: None,
        cloud: Default::default(),
        source_lan_only: false,
        outputs: Default::default(),
        environment: None,
        env,
        caches: Vec::new(),
        auto_size: true,
        disconnected_continuation_secs: 0,
        parallelism: None,
    }
}

fn bench_scheduler() {
    let linux = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };
    let machines: Vec<MachineState> = (0..50usize)
        .map(|i| {
            let mut ceiling = ResourceVector::new(16_000, 32 * GIB, 500 * GIB)
                .with_token("build-slot", 4)
                .with_token("gpu", u64::from(i.is_multiple_of(5)));
            let reserved = if i < 40 {
                ResourceVector::new(14_000, 28 * GIB, 50 * GIB).with_token("build-slot", 3)
            } else {
                ResourceVector::new(4_000, 8 * GIB, 10 * GIB).with_token("build-slot", 1)
            };
            if i % 10 == 9 {
                ceiling = ResourceVector::new(8_000, 16 * GIB, 200 * GIB);
            }
            let logical_cpus = u32::try_from(ceiling.cpu_milli / 1000).unwrap_or(16);
            MachineState {
                id: MachineId::derive(format!("machine-{i:03}").as_bytes()),
                name: format!("worker-{i:03}"),
                platform: linux,
                os_version: "24.04".into(),
                capabilities: make_caps(i),
                policy: MachinePolicy::defaults_for(MachineProfile::DedicatedBuilder),
                managed_ceiling: ceiling.clone(),
                effective_budget: Some(ceiling),
                allow_idle_entry: false,
                reserved,
                staying: ResourceVector::ZERO,
                held_attempts: if i < 40 { 3 } else { 1 },
                connected: i % 13 != 0,
                admitting: true,
                flags: Vec::new(),
                telemetry_age_ms: Some(1_000),
                reconciled: true,
                on_lan: true,
                enforcement: EnforcementReport::none(),
                case_sensitive_fs: true,
                supports_symlinks: true,
                logical_cpus,
                live_cpu_used_milli: 0,
                adaptive_cpu_scale_bps: 10_000,
                adaptive_memory_scale_bps: 10_000,
                external_reserved: ResourceVector::ZERO,
                external_exclusive: false,
                external_reservation_summary: None,
            }
        })
        .collect();

    let projects: Vec<ProjectState> = (0..50)
        .map(|i| ProjectState {
            id: ProjectId::derive(format!("project-{i:03}").as_bytes()),
            name: format!("project-{i:03}"),
            policy: ProjectPolicy {
                allow_urgent: true,
                ..ProjectPolicy::default()
            },
            held_attempts: (i % 4) as u32,
            reserved: ResourceVector::new((i % 4) as u64 * 2000, (i % 4) as u64 * 4 * GIB, 0),
            environments: 0,
        })
        .collect();

    let priorities = [
        Priority::Maintenance,
        Priority::Background,
        Priority::Normal,
        Priority::Interactive,
        Priority::Urgent,
    ];
    let queue: Vec<QueuedJob> = (0..2_000usize)
        .map(|i| {
            let p = &projects[i % projects.len()];
            let prio = priorities[i % priorities.len()];
            let spec = Arc::new(make_spec(
                &format!("recipe-{}", i % 16),
                if i.is_multiple_of(5) { 8_000 } else { 4_000 },
                if i.is_multiple_of(5) { 16 } else { 8 },
                prio,
                true,
            ));
            let age = if i < 20 { 700_000 } else { (i as u64) * 100 };
            QueuedJob {
                id: JobId::derive(format!("job-{i:05}").as_bytes()),
                project: p.id.clone(),
                session: Some(SessionId::derive(format!("sess-{}", i % 500).as_bytes())),
                spec,
                origin_platform: linux,
                queued_at: UnixMillis(START.0 - age),
                attempts_made: 0,
                snapshot_windows_incompatible: None,
                snapshot_case_sensitive_only: false,
                snapshot_has_symlinks: false,
                has_unresolved_attempt: false,
                recently_rejected_by: Vec::new(),
                service_ms: Default::default(),
                history: Default::default(),
            }
        })
        .collect();

    let held: Vec<HeldAttempt> = (0..100)
        .map(|i| HeldAttempt {
            project: projects[i % projects.len()].id.clone(),
            session: Some(SessionId::derive(format!("sess-{}", i % 500).as_bytes())),
            priority: priorities[i % priorities.len()],
            reserved: ResourceVector::new(2_000, 4 * GIB, 0),
        })
        .collect();

    let state = FleetState {
        now: START,
        reconciling: false,
        machines,
        queue,
        projects,
        held,
        config: SchedulerConfig::default(),
    };

    // Warmup
    let warmup = bella_scheduler::schedule(&state);
    assert!(!warmup.offers.is_empty());

    let iters = 5;
    let t0 = Instant::now();
    let mut total_offers = 0usize;
    for _ in 0..iters {
        let s = bella_scheduler::schedule(&state);
        total_offers += s.offers.len();
    }
    report("scheduler_schedule_2000q_50m", iters, t0.elapsed());
    assert!(total_offers > 0);

    // Dependency warnings across all 2000 queued jobs (as dispatch::pass does)
    let iters = 3;
    let t0 = Instant::now();
    let mut warn_count = 0usize;
    for _ in 0..iters {
        let all = bella_scheduler::dependency_warnings_all(&state);
        warn_count += all.values().map(Vec::len).sum::<usize>();
    }
    report("scheduler_dep_warnings_2000q_50m", iters, t0.elapsed());
    assert!(warn_count > 0);

    // Queue position for 500 queued jobs
    let iters = 3;
    let t0 = Instant::now();
    let mut pos_sum = 0u64;
    for _ in 0..iters {
        for j in state.queue.iter().take(500) {
            pos_sum += u64::from(bella_scheduler::queue_position(&state, &j.id).unwrap_or(0));
        }
    }
    report("scheduler_queue_position_500q", iters, t0.elapsed());
    assert!(pos_sum > 0);

    let iters = 10;
    let t0 = Instant::now();
    let mut pos_sum = 0u64;
    for _ in 0..iters {
        let map = bella_scheduler::queue_positions(&state);
        for j in state.queue.iter().take(500) {
            pos_sum += u64::from(map.get(&j.id).copied().unwrap_or(0));
        }
    }
    report("scheduler_queue_positions_batch", iters, t0.elapsed());
    assert!(pos_sum > 0);
}

fn make_inventory(i: usize) -> Inventory {
    Inventory {
        revision: 1,
        hardware: Hardware {
            logical_cpus: 16,
            physical_cpus: Some(8),
            cpu_model: "Bench CPU".into(),
            memory_bytes: 32 * GIB,
            disks: Vec::new(),
            gpus: Vec::new(),
        },
        os: OsInfo {
            platform: Platform {
                os: Os::Linux,
                arch: Arch::X86_64,
            },
            os_version: "24.04".into(),
            kernel: "6.8".into(),
            hostname: format!("worker-{i:03}"),
        },
        capabilities: make_caps(i),
        executors: Vec::new(),
        worker_version: "0.1.0".into(),
    }
}

fn bench_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::at(START));
    let ledger = Ledger::open(dir.path().join("ledger.sqlite"), clock.clone()).unwrap();
    let principal = ledger
        .create_principal("bench", Role::Admin, "hash-admin")
        .unwrap();
    let linux = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };

    // Enroll 30 machines and connect/reconcile them
    let mut machines = Vec::new();
    for i in 0..30 {
        let inv = make_inventory(i);
        let boot = BootId::generate();
        let enrolled = ledger
            .enroll_machine(&NewMachine {
                name: &format!("m-{i:02}"),
                token_hash: &format!("mhash-{i:02}"),
                boot_id: &boot,
                inventory: &inv,
                profile: MachineProfile::DedicatedBuilder,
            })
            .unwrap();
        ledger.machine_connected(&enrolled.machine_id, 1).unwrap();
        ledger.reconcile(&enrolled.machine_id, &boot, &[]).unwrap();
        machines.push(enrolled.machine_id);
    }

    // Register 20 projects & snapshots
    let mut snaps = Vec::new();
    for p in 0..20 {
        let project_name = format!("proj-{p:02}");
        let manifest = Manifest::new(vec![RootManifest {
            mount: ".".into(),
            entries: vec![Entry::File {
                path: "Cargo.toml".into(),
                digest: Digest::of_bytes(project_name.as_bytes()),
                size: 128,
                executable: false,
            }],
        }]);
        let snap_id = manifest.id();
        ledger
            .register_snapshot(&NewSnapshot {
                id: &snap_id,
                project: &project_name,
                manifest_digest: snap_id.digest(),
                file_count: 1,
                total_bytes: 128,
                meta: &SnapshotMeta {
                    consistency: Consistency::BestEffort,
                    captured_at: START,
                    roots: Vec::new(),
                    windows_incompatible: None,
                    case_sensitive_only: false,
                    has_symlinks: false,
                },
            })
            .unwrap();
        snaps.push((project_name, snap_id));
    }

    let mut spec = make_spec("check", 2_000, 2, Priority::Normal, true);
    spec.envelope = ResourceEnvelope::fixed(ResourceVector::new(2_000, 2 * GIB, 5 * GIB));
    let cap_vec = ResourceVector::new(64_000, 128 * GIB, 500 * GIB);

    // Create 2,000 finished historical jobs (with attempts + release)
    for i in 0..2_000 {
        let (proj, snap) = &snaps[i % snaps.len()];
        let j = ledger
            .submit_job(
                &principal.id,
                None,
                &SubmitJobRequest {
                    project: proj.clone(),
                    snapshot_id: snap.clone(),
                    spec: spec.clone(),
                    origin_platform: linux,
                    session: None,
                    build: None,
                    cache_context: None,
                },
            )
            .unwrap();
        let mid = &machines[i % machines.len()];
        let offer = ledger
            .create_offer(
                &j.id,
                mid,
                &spec.envelope.peak,
                &cap_vec,
                None,
                UnixMillis(START.0 + 60_000),
            )
            .unwrap();
        ledger
            .record_offer_reply(&offer.attempt, &OfferDecision::Accepted)
            .unwrap();
        ledger.commit_start(&offer.attempt, ledger.epoch()).unwrap();
        ledger
            .record_attempt_event(&AttemptEventMsg {
                attempt: offer.attempt.clone(),
                seq: 1,
                at: START,
                event: AttemptEvent::Exited {
                    outcome: Outcome::Succeeded,
                    usage: UsageSummary::default(),
                },
            })
            .unwrap();
        ledger
            .record_release(
                &offer.attempt,
                &ReleaseProof {
                    scope_empty: true,
                    workspace_removed: true,
                    method: "bench".into(),
                },
            )
            .unwrap();
    }

    // Create 60 active (executing) attempts across 30 machines
    let mut active_attempt = None;
    for i in 0..60 {
        let (proj, snap) = &snaps[i % snaps.len()];
        let j = ledger
            .submit_job(
                &principal.id,
                None,
                &SubmitJobRequest {
                    project: proj.clone(),
                    snapshot_id: snap.clone(),
                    spec: spec.clone(),
                    origin_platform: linux,
                    session: None,
                    build: None,
                    cache_context: None,
                },
            )
            .unwrap();
        let mid = &machines[i % machines.len()];
        let offer = ledger
            .create_offer(
                &j.id,
                mid,
                &spec.envelope.peak,
                &cap_vec,
                None,
                UnixMillis(START.0 + 60_000),
            )
            .unwrap();
        ledger
            .record_offer_reply(&offer.attempt, &OfferDecision::Accepted)
            .unwrap();
        ledger.commit_start(&offer.attempt, ledger.epoch()).unwrap();
        ledger
            .record_attempt_event(&AttemptEventMsg {
                attempt: offer.attempt.clone(),
                seq: 1,
                at: START,
                event: AttemptEvent::Preparing,
            })
            .unwrap();
        if active_attempt.is_none() {
            active_attempt = Some(offer.attempt.clone());
        }
    }

    // Create 300 ended environments + 5 live environments
    let mut env_spec = spec.clone();
    env_spec.environment = Some(LeaseSpec::default());
    for i in 0..305 {
        let (proj, snap) = &snaps[i % snaps.len()];
        let j = ledger
            .submit_job(
                &principal.id,
                None,
                &SubmitJobRequest {
                    project: proj.clone(),
                    snapshot_id: snap.clone(),
                    spec: env_spec.clone(),
                    origin_platform: linux,
                    session: None,
                    build: None,
                    cache_context: None,
                },
            )
            .unwrap();
        let mid = &machines[i % machines.len()];
        let offer = ledger
            .create_offer(
                &j.id,
                mid,
                &env_spec.envelope.peak,
                &cap_vec,
                None,
                UnixMillis(START.0 + 60_000),
            )
            .unwrap();
        ledger
            .record_offer_reply(&offer.attempt, &OfferDecision::Accepted)
            .unwrap();
        ledger.commit_start(&offer.attempt, ledger.epoch()).unwrap();
        ledger
            .record_attempt_event(&AttemptEventMsg {
                attempt: offer.attempt.clone(),
                seq: 1,
                at: START,
                event: AttemptEvent::EnvironmentReady {
                    endpoints: Vec::new(),
                },
            })
            .unwrap();
        if i < 300 {
            ledger
                .record_attempt_event(&AttemptEventMsg {
                    attempt: offer.attempt.clone(),
                    seq: 2,
                    at: START,
                    event: AttemptEvent::Exited {
                        outcome: Outcome::Succeeded,
                        usage: UsageSummary::default(),
                    },
                })
                .unwrap();
            ledger
                .record_release(
                    &offer.attempt,
                    &ReleaseProof {
                        scope_empty: true,
                        workspace_removed: true,
                        method: "bench".into(),
                    },
                )
                .unwrap();
        }
    }

    // Create 400 queued jobs
    for i in 0..400 {
        let (proj, snap) = &snaps[i % snaps.len()];
        ledger
            .submit_job(
                &principal.id,
                None,
                &SubmitJobRequest {
                    project: proj.clone(),
                    snapshot_id: snap.clone(),
                    spec: spec.clone(),
                    origin_platform: linux,
                    session: None,
                    build: None,
                    cache_context: None,
                },
            )
            .unwrap();
    }

    // Measure ledger reporting & selection queries
    let iters = 10;
    let t0 = Instant::now();
    for _ in 0..iters {
        let jobs = ledger
            .list_jobs(&ListJobsQuery {
                active: Some(true),
                limit: Some(100),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(jobs.len(), 100);
    }
    report("ledger_list_jobs_active_100", iters, t0.elapsed());

    let iters = 5;
    let t0 = Instant::now();
    for _ in 0..iters {
        let jobs = ledger
            .list_jobs(&ListJobsQuery {
                limit: Some(1000),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(jobs.len(), 1000);
    }
    report("ledger_list_jobs_1000", iters, t0.elapsed());

    let iters = 10;
    let t0 = Instant::now();
    for _ in 0..iters {
        let q = ledger.queue_view().unwrap();
        assert_eq!(q.entries.len(), 400);
    }
    report("ledger_queue_view_400q", iters, t0.elapsed());

    let iters = 20;
    let t0 = Instant::now();
    for _ in 0..iters {
        let envs = ledger.environments(false).unwrap();
        assert_eq!(envs.len(), 5);
    }
    report("ledger_environments_live", iters, t0.elapsed());

    let iters = 20;
    let t0 = Instant::now();
    for _ in 0..iters {
        let live = ledger.live_digests().unwrap();
        assert!(!live.snapshot_manifests.is_empty());
    }
    report("ledger_live_digests", iters, t0.elapsed());

    let iters = 20;
    let t0 = Instant::now();
    for _ in 0..iters {
        let r = ledger.reports().unwrap();
        assert!(!r.findings.is_empty());
    }
    report("ledger_reports_400q_65held", iters, t0.elapsed());

    let iters = 20;
    let t0 = Instant::now();
    for _ in 0..iters {
        let ms = ledger.machine_statuses().unwrap();
        assert_eq!(ms.len(), 30);
    }
    report("ledger_machine_statuses_30m", iters, t0.elapsed());

    // Log append throughput (100 chunks x 8 KiB) - unbatched & batched
    let attempt = active_attempt.unwrap();
    let payload_b64 =
        "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFB".repeat(128);
    let raw_len = (payload_b64.len() / 4 * 3) as u64;
    let chunks_single: Vec<LogChunk> = (0..100u64)
        .map(|idx| LogChunk {
            attempt: attempt.clone(),
            step: "test".into(),
            stream: LogStream::Stdout,
            offset: idx * raw_len,
            data_b64: payload_b64.clone(),
            truncated: false,
        })
        .collect();
    let t0 = Instant::now();
    for chunk in &chunks_single {
        ledger.append_log(chunk).unwrap();
    }
    report("ledger_log_append_100chunks", 1, t0.elapsed());

    let chunks_batch: Vec<LogChunk> = (0..100u64)
        .map(|idx| LogChunk {
            attempt: attempt.clone(),
            step: "test".into(),
            stream: LogStream::Stderr,
            offset: idx * raw_len,
            data_b64: payload_b64.clone(),
            truncated: false,
        })
        .collect();
    let t0 = Instant::now();
    ledger.append_logs_batch(&chunks_batch).unwrap();
    report("ledger_log_batch_100chunks", 1, t0.elapsed());
}

fn main() {
    bench_scheduler();
    bench_ledger();
}
