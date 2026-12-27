//! Reproducible benchmark for capture, component scoping, and HTTP upload pipeline.

use bella_capture::{CapturePolicy, RootSpec, capture};
use bella_client::BlockingClient;
use bella_controller::{Controller, ControllerConfig, Tls, Tuning};
use bella_core::api::{PlanRequest, RegisterSnapshotRequest, SubmitJobRequest};
use bella_core::ids::Digest;
use bella_core::job::{CommandSpec, JobSpec, Priority, StepKind, StepSpec};
use bella_core::platform::{
    Arch, CapabilityRequirement, Compatibility, Os, Platform, PlatformSelector,
};
use bella_core::resources::{ResourceEnvelope, ResourceVector};
use bella_core::snapshot::{Consistency, Entry, Manifest, RootManifest, SnapshotMeta};
use bella_core::{ManualClock, UnixMillis};
use bella_net::ControllerUrl;
use bella_store::{FsStore, StoreOptions};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

const START: UnixMillis = UnixMillis(1_800_000_000_000);

fn report(name: &str, iters: u32, elapsed: Duration) {
    let total_ms = elapsed.as_secs_f64() * 1000.0;
    let per_ms = total_ms / f64::from(iters);
    println!("METRIC {name:<34} iters={iters:<4} total_ms={total_ms:9.2} per_op_ms={per_ms:8.3}");
}

fn bench_capture() {
    let src = tempfile::tempdir().unwrap();
    for i in 0..1_500 {
        let dir = src
            .path()
            .join(format!("pkg_{:02}/sub_{:02}", i % 15, (i / 15) % 10));
        fs::create_dir_all(&dir).unwrap();
        let body = format!(
            "// file {i}\npub fn f_{i}() -> usize {{ {} }}\n{}",
            i * 31,
            "let _pad = 1234567890usize;\n".repeat(40)
        );
        fs::write(dir.join(format!("file_{i:04}.rs")), body).unwrap();
    }

    let iters = 3;
    let t0 = Instant::now();
    for _ in 0..iters {
        let spool = tempfile::tempdir().unwrap();
        let store = FsStore::open_with(
            spool.path().join("objects"),
            StoreOptions {
                durable: false,
                ..StoreOptions::default()
            },
        )
        .unwrap();
        let res = capture(
            &[RootSpec::single(src.path().to_path_buf())],
            &CapturePolicy::default(),
            &store,
            None,
        )
        .unwrap();
        assert_eq!(res.stats.files, 1_500);
    }
    report("cli_capture_1500_files", iters, t0.elapsed());
}

fn bench_http_upload() {
    // Build a 300-file workspace and upload to an in-process controller via BlockingClient
    let src = tempfile::tempdir().unwrap();
    for i in 0..300 {
        let dir = src.path().join(format!("mod_{:02}", i % 10));
        fs::create_dir_all(&dir).unwrap();
        let body = format!(
            "// upload file {i}\n{}\n",
            "const DATA: &str = \"builderella-perf-payload-0123456789\";\n".repeat(80)
        );
        fs::write(dir.join(format!("f_{i:04}.rs")), body).unwrap();
    }

    let spool = tempfile::tempdir().unwrap();
    let local = FsStore::open_with(
        spool.path().join("objects"),
        StoreOptions {
            durable: false,
            ..StoreOptions::default()
        },
    )
    .unwrap();
    let captured = capture(
        &[RootSpec::single(src.path().to_path_buf())],
        &CapturePolicy::default(),
        &local,
        None,
    )
    .unwrap();

    let mut digests = Vec::new();
    let mut seen = BTreeSet::new();
    for root in &captured.manifest.roots {
        for entry in &root.entries {
            if let Entry::File { digest, .. } = entry
                && seen.insert(digest.clone())
            {
                digests.push(digest.clone());
            }
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let ctrl_dir = tempfile::tempdir().unwrap();
    let handle = rt
        .block_on(Controller::start(ControllerConfig {
            data_dir: ctrl_dir.path().to_path_buf(),
            listen: "127.0.0.1:0".parse().unwrap(),
            public_url: None,
            tls: Tls::Disabled,
            allow_insecure: true,
            tuning: Tuning {
                scheduler_tick: Duration::from_secs(30),
                sweep_interval: Duration::from_secs(30),
                ..Tuning::default()
            },
            clock: Arc::new(ManualClock::at(START)),
            alerts: None,
        }))
        .unwrap();
    let token = handle.bootstrap_admin_token.clone().unwrap();
    let url = ControllerUrl::parse(&format!("http://{}", handle.local_addr), true).unwrap();
    let client = BlockingClient::new(&url, None, Some(token)).unwrap();

    let remote = client.object_store();
    let t0 = Instant::now();
    let missing = remote.missing(&digests).unwrap();
    assert_eq!(missing.len(), 300);
    remote
        .put_compressed_batch(&missing, 16, |d| local.open_compressed(d))
        .unwrap();
    report("cli_http_upload_300_files", 1, t0.elapsed());

    // Queue 400 jobs and benchmark HTTP selection & reporting endpoints (plan, explain, queue, list_jobs)
    let snap = client
        .register_snapshot(&RegisterSnapshotRequest {
            project: "demo".into(),
            manifest: captured.manifest.clone(),
            meta: SnapshotMeta {
                consistency: Consistency::BestEffort,
                captured_at: START,
                roots: Vec::new(),
                windows_incompatible: None,
                case_sensitive_only: false,
                has_symlinks: false,
            },
        })
        .unwrap();
    let linux = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };
    let spec = JobSpec {
        recipe: "check".into(),
        recipe_digest: Digest::of_bytes(b"check"),
        steps: vec![StepSpec {
            name: "test".into(),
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
        envelope: ResourceEnvelope::fixed(ResourceVector::new(2_000, 2 << 30, 0)),
        compatibility: Compatibility {
            build_hosts: vec![PlatformSelector::default()],
            requires: vec![CapabilityRequirement::named("rust")],
            ..Compatibility::default()
        },
        placement: Default::default(),
        priority: Priority::Normal,
        retry_class: Default::default(),
        max_attempts: 1,
        timeout_secs: 600,
        cleanup_timeout_secs: 60,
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
    let mut last_job_id = None;
    for i in 0..400 {
        let j = client
            .submit_job(
                &SubmitJobRequest {
                    project: "demo".into(),
                    snapshot_id: snap.id.clone(),
                    spec: spec.clone(),
                    origin_platform: linux,
                    session: None,
                    build: None,
                    cache_context: None,
                },
                &format!("bench-key-{i:04}"),
            )
            .unwrap();
        last_job_id = Some(j.id);
    }
    let last_job_id = last_job_id.unwrap();

    let plan_req = PlanRequest {
        project: "demo".into(),
        spec: spec.clone(),
        origin_platform: linux,
    };
    let iters = 15;
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = client.plan(&plan_req).unwrap();
    }
    report("http_plan_with_400q", iters, t0.elapsed());

    let iters = 15;
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = client.explain_job(&last_job_id).unwrap();
    }
    report("http_explain_with_400q", iters, t0.elapsed());

    let iters = 15;
    let t0 = Instant::now();
    for _ in 0..iters {
        let q = client.queue().unwrap();
        assert_eq!(q.entries.len(), 400);
    }
    report("http_queue_with_400q", iters, t0.elapsed());

    rt.block_on(handle.shutdown());
}

fn bench_component_scoping_baseline() {
    // 10,000-entry manifest across 32 packages + shared
    let mut entries = Vec::with_capacity(10_000);
    for i in 0..10_000usize {
        let pkg = if i.is_multiple_of(20) {
            "shared".to_string()
        } else {
            format!("pkg_{:02}", i % 32)
        };
        entries.push(Entry::File {
            path: format!("{pkg}/src/file_{i:05}.ts"),
            digest: Digest::of_bytes(format!("body-{i}").as_bytes()),
            size: 1024,
            executable: false,
        });
    }
    let manifest = Manifest::new(vec![RootManifest {
        mount: ".".into(),
        entries,
    }]);

    let component_inputs: Vec<Vec<String>> = (0..32)
        .map(|i| vec![format!("pkg_{i:02}"), "shared".to_string()])
        .collect();

    // Sorted-entry range scoping (mirrors optimized `bella_cli::components::scope_from`
    // + superset-invariant `refresh_scoped_metadata` in `submit_build`).
    let iters = 3;
    let t0 = Instant::now();
    for _ in 0..iters {
        for inputs in &component_inputs {
            let mut roots = Vec::with_capacity(manifest.roots.len());
            let mut files = 0u64;
            let mut bytes = 0u64;
            for root in &manifest.roots {
                let mut indices = Vec::new();
                let mut sorted = true;
                let mut last = 0usize;
                for prefix in inputs {
                    if let Ok(idx) = root.entries.binary_search_by(|e| e.path().cmp(prefix)) {
                        if !indices.is_empty() && idx <= last {
                            sorted = false;
                        }
                        last = idx;
                        indices.push(idx);
                    }
                    let mut slash = String::with_capacity(prefix.len() + 1);
                    slash.push_str(prefix);
                    slash.push('/');
                    let start = root.entries.partition_point(|e| e.path() < slash.as_str());
                    let mut i = start;
                    while i < root.entries.len()
                        && root.entries[i].path().starts_with(slash.as_str())
                    {
                        if !indices.is_empty() && i <= last {
                            sorted = false;
                        }
                        last = i;
                        indices.push(i);
                        i += 1;
                    }
                }
                if !sorted {
                    indices.sort_unstable();
                    indices.dedup();
                }
                let mut kept = Vec::with_capacity(indices.len());
                for idx in indices {
                    let entry = &root.entries[idx];
                    if let Entry::File { size, .. } = entry {
                        files += 1;
                        bytes += *size;
                    }
                    kept.push(entry.clone());
                }
                roots.push(RootManifest {
                    mount: root.mount.clone(),
                    entries: kept,
                });
            }
            let m = Manifest {
                version: manifest.version,
                roots,
            };
            let _id = m.id();
            assert!(files > 0 && bytes > 0);
        }
    }
    report("cli_component_scope_32x10k", iters, t0.elapsed());
}

fn main() {
    bench_component_scoping_baseline();
    bench_capture();
    bench_http_upload();
}
