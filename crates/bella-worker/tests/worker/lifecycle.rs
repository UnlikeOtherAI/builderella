//! An attempt from offer to release: steps, services, environments,
//! outputs, timeouts, cancellation and cleanup.

use crate::support::*;
use bella_core::job::{LeaseSpec, Outcome, ReadinessProbe, StepKind};
use bella_core::protocol::{
    ArtifactKind, AttemptEvent, CommandResult, ControllerCommand, LocalAttemptState, LogStream,
    StepState,
};
use bella_core::resources::Enforcement;
use bella_core::store::ObjectStore;
use std::time::Duration;

fn position(events: &[&AttemptEvent], pick: impl Fn(&AttemptEvent) -> bool) -> usize {
    events
        .iter()
        .position(|event| pick(event))
        .unwrap_or_else(|| panic!("event missing from {events:#?}"))
}

#[test]
fn happy_path_streams_logs_publishes_artifacts_and_releases_with_proof() {
    let mut h = Harness::new();
    h.start_connected();
    let mut spec = spec(vec![
        step(
            "greet",
            bella_core::job::CommandSpec::Shell {
                script: "echo shell-ok".to_string(),
                shell: None,
            },
        ),
        helper("build", "lines|3|0").needs(&["greet"]),
        helper("make", "write|result.bin|1000|0").needs(&["build"]),
        helper("report", "write|report.xml|10|0")
            .kind(StepKind::Test)
            .needs(&["make"]),
    ]);
    spec.outputs.artifacts = vec!["*.bin".to_string()];
    spec.outputs.test_reports = vec!["*.xml".to_string()];
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();

    let proof = h.ctl.wait_released(&id);
    assert!(proof.scope_empty && proof.workspace_removed, "{proof:?}");
    assert!(!proof.method.is_empty());
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));

    let events = h.ctl.events_of(&id);
    let preparing = position(&events, |e| matches!(e, AttemptEvent::Preparing));
    let started = position(&events, |e| matches!(e, AttemptEvent::Started { .. }));
    let collecting = position(&events, |e| matches!(e, AttemptEvent::Collecting));
    let published = position(&events, |e| {
        matches!(e, AttemptEvent::ArtifactPublished { .. })
    });
    let exited = position(&events, |e| matches!(e, AttemptEvent::Exited { .. }));
    let released = position(&events, |e| matches!(e, AttemptEvent::Released { .. }));
    assert!(preparing < started && started < collecting && collecting < published);
    assert!(published < exited && exited < released, "{events:#?}");
    assert_eq!(released, events.len() - 1, "nothing follows the release");

    let artifacts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AttemptEvent::ArtifactPublished {
                path,
                kind,
                digest,
                size,
            } => Some((path.clone(), *kind, digest.clone(), *size)),
            _ => None,
        })
        .collect();
    assert_eq!(artifacts.len(), 2, "{artifacts:?}");
    for (path, kind, digest, size) in &artifacts {
        let expected = if path == "result.bin" {
            (ArtifactKind::Artifact, 1000)
        } else {
            assert_eq!(path, "report.xml");
            (ArtifactKind::TestReport, 10)
        };
        assert_eq!((*kind, *size), expected);
        assert!(h.remote.contains(digest).unwrap(), "{path} is in the store");
    }

    assert!(
        h.ctl
            .log(&id, "greet", LogStream::Stdout)
            .contains("shell-ok")
    );
    for step in ["greet", "build", "make", "report"] {
        assert_eq!(
            h.ctl.step_states(&id, step),
            [StepState::Running, StepState::Succeeded],
            "{step}"
        );
    }
    h.ctl.wait("all log bytes", |ctl| {
        let out = ctl.log(&id, "build", LogStream::Stdout);
        let err = ctl.log(&id, "build", LogStream::Stderr);
        (out.contains("line 0002") && err.contains("last words")).then_some(())
    });
    let system = h.ctl.log(&id, bella_worker::SYSTEM_STEP, LogStream::System);
    assert!(system.contains("materialized 1 file(s)"), "{system}");

    let record = h.journal().attempt(&id).unwrap().unwrap();
    assert_eq!(record.state, LocalAttemptState::Released);
    h.assert_no_workspaces();
    h.stop().unwrap();
}

#[test]
fn a19_a_service_and_a_test_step_are_alive_at_the_same_time() {
    let mut h = Harness::new();
    h.start_connected();
    let port = free_port();
    let offer = h.launch(spec(vec![
        helper("db", &format!("listen|{port}"))
            .kind(StepKind::Service)
            .ready(ReadinessProbe::Tcp { port }, 30)
            .port(port),
        helper("tests", &format!("connect|{port}"))
            .kind(StepKind::Test)
            .needs(&["db"]),
    ]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    assert_eq!(
        h.ctl.step_states(&id, "db"),
        [StepState::Running, StepState::Ready, StepState::Stopped]
    );
    assert_eq!(
        h.ctl.step_states(&id, "tests"),
        [StepState::Running, StepState::Succeeded]
    );
    assert!(
        h.ctl
            .log(&id, "tests", LogStream::Stdout)
            .contains("connected")
    );
    assert!(!port_open(port), "the service ended with the attempt");
    h.assert_no_workspaces();
}

#[test]
fn an_environment_is_held_until_it_is_finished() {
    let mut h = Harness::new();
    h.start_connected();
    let port = free_port();
    let mut spec = spec(vec![
        helper("web", &format!("listen|{port}"))
            .kind(StepKind::Service)
            .ready(
                ReadinessProbe::Http {
                    port,
                    path: "/health".to_string(),
                    status: Some(200),
                },
                30,
            )
            .port(port),
        helper("seed", &format!("connect|{port}")).needs(&["web"]),
    ]);
    spec.environment = Some(LeaseSpec::default());
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();

    let endpoints = h
        .ctl
        .wait_event(&id, "the environment", |event| match event {
            AttemptEvent::EnvironmentReady { endpoints } => Some(endpoints.clone()),
            _ => None,
        });
    assert_eq!(endpoints.len(), 1);
    assert_eq!(
        (endpoints[0].step.as_str(), endpoints[0].port),
        ("web", port)
    );
    assert_eq!(endpoints[0].host, "127.0.0.1");
    // Held: the service stays up and nothing is released.
    h.ctl.pump(Duration::from_millis(500));
    assert!(port_open(port));
    assert_eq!(h.ctl.outcome(&id), None);
    let record = h.journal().attempt(&id).unwrap().unwrap();
    assert_eq!(record.state, LocalAttemptState::EnvironmentHeld);

    let finish = h.ctl.command(ControllerCommand::FinishEnvironment {
        attempt: offer.attempt.clone(),
        reason: "done with it".to_string(),
    });
    assert_eq!(h.ctl.wait_ack(&finish), CommandResult::Applied);
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));
    assert!(!port_open(port));
    // A late repeat finds nothing left to finish.
    let again = h.ctl.command(ControllerCommand::FinishEnvironment {
        attempt: offer.attempt.clone(),
        reason: "again".to_string(),
    });
    assert_eq!(h.ctl.wait_ack(&again), CommandResult::Applied);
    h.assert_no_workspaces();
}

#[test]
fn a_step_that_hangs_past_its_time_limit_is_timed_out_and_cleanup_still_runs() {
    let mut h = Harness::new();
    h.start_connected();
    let marker = h.outside("cleanup-ran");
    let offer = h.launch(spec(vec![
        helper("slow", "sleep|60").timeout(1).no_output_timeout(1),
        helper("after", "lines|1|0").needs(&["slow"]),
        helper("tidy", &format!("append|{marker}|tidy")).kind(StepKind::Cleanup),
    ]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::TimedOut {
            step: Some("slow".to_string())
        })
    );
    assert_eq!(
        h.ctl.step_states(&id, "slow"),
        [StepState::Running, StepState::TimedOut]
    );
    assert_eq!(h.ctl.step_states(&id, "after"), [StepState::Skipped]);
    assert_eq!(
        h.ctl.step_states(&id, "tidy"),
        [StepState::Running, StepState::Succeeded]
    );
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "tidy\n");
    let note = h.ctl.log(&id, "slow", LogStream::System);
    assert!(note.contains("passed its time limit of 1 s"), "{note}");
    assert!(note.contains("so it hangs"), "{note}");
}

#[test]
fn a_failed_dependency_skips_its_dependants_and_keeps_the_last_lines() {
    let mut h = Harness::new();
    h.start_connected();
    let marker = h.outside("cleanup-ran");
    let offer = h.launch(spec(vec![
        helper("compile", "lines|200|3"),
        helper("link", "lines|1|0").needs(&["compile"]),
        helper("package", "lines|1|0").needs(&["link"]),
        helper("lint", "lines|1|0"),
        helper("tidy", &format!("append|{marker}|tidy")).kind(StepKind::Cleanup),
    ]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Failed {
            step: Some("compile".to_string()),
            exit_code: Some(3)
        })
    );
    assert_eq!(h.ctl.step_states(&id, "link"), [StepState::Skipped]);
    assert_eq!(h.ctl.step_states(&id, "package"), [StepState::Skipped]);
    assert_eq!(
        h.ctl.step_states(&id, "lint"),
        [StepState::Running, StepState::Succeeded]
    );
    assert!(std::fs::read_to_string(&marker).unwrap().contains("tidy"));
    h.ctl.wait("the failing step's last lines", |ctl| {
        let out = ctl.log(&id, "compile", LogStream::Stdout);
        let err = ctl.log(&id, "compile", LogStream::Stderr);
        (out.contains("line 0199") && err.contains("last words")).then_some(())
    });
}

/// The marker the environment test plants in its own process.
const LEAK_MARKER: &str = "BELLA_TEST_LEAK_MARKER";

#[test]
fn a_step_sees_only_the_constructed_environment() {
    if std::env::var_os(LEAK_MARKER).is_none() {
        // Run this test again in a child process that carries the marker,
        // so the marker is really part of the worker's own environment.
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "lifecycle::a_step_sees_only_the_constructed_environment",
                "--exact",
                "--test-threads=1",
            ])
            .env(LEAK_MARKER, "leaked-value")
            .status()
            .unwrap();
        assert!(status.success(), "the test failed in its child process");
        return;
    }
    assert_eq!(std::env::var(LEAK_MARKER).unwrap(), "leaked-value");

    let mut h = Harness::new();
    h.start_connected();
    let dump = h.outside("env.txt");
    let mut spec = spec(vec![
        helper("show", &format!("env|{dump}"))
            .var("FROM_STEP", "step")
            .var("SHARED", "step-wins"),
    ]);
    spec.env.insert("FROM_JOB".to_string(), "job".to_string());
    spec.env.insert("SHARED".to_string(), "job".to_string());
    spec.env.insert("BELLA_JOBS".to_string(), "9".to_string());
    spec.parallelism = Some(5);
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));

    let text = std::fs::read_to_string(&dump).unwrap();
    let env: std::collections::BTreeMap<String, String> = text
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once('=')?;
            Some((name.to_string(), value.to_string()))
        })
        .collect();
    let get = |name: &str| -> Option<&str> {
        env.iter()
            .find(|(key, _)| {
                if cfg!(windows) {
                    key.eq_ignore_ascii_case(name)
                } else {
                    key.as_str() == name
                }
            })
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(
        get(LEAK_MARKER),
        None,
        "the worker's environment leaked: {text}"
    );
    assert!(!text.contains(TOKEN), "the machine token reached a step");
    assert!(
        !text.contains(CONTROLLER_URL),
        "the controller URL reached a step"
    );
    assert!(!text.contains("leaked-value"));
    assert_eq!(get("BELLA_ATTEMPT_ID"), Some(id.as_str()));
    assert_eq!(get("BELLA_JOB_ID"), Some(offer.job_id.as_str()));
    assert_eq!(
        get("BELLA_SNAPSHOT_ID"),
        Some(offer.snapshot_id.digest().as_str())
    );
    assert_eq!(get("BELLA_CPU_MILLI"), Some("2000"));
    assert_eq!(get("BELLA_MEMORY_BYTES"), Some("1073741824"));
    assert_eq!(get("CI"), Some("true"));
    // The recipe's own variables come after the worker's.
    assert_eq!(get("BELLA_JOBS"), Some("9"));
    assert_eq!(get("FROM_JOB"), Some("job"));
    assert_eq!(get("FROM_STEP"), Some("step"));
    assert_eq!(get("SHARED"), Some("step-wins"));
    let workspace = get("BELLA_WORKSPACE").expect("BELLA_WORKSPACE");
    assert!(
        std::path::Path::new(workspace).starts_with(h.work_root()),
        "{workspace}"
    );
    let tmp = if cfg!(windows) {
        get("TEMP")
    } else {
        get("TMPDIR")
    };
    let tmp = tmp.expect("a temporary directory");
    assert!(
        std::path::Path::new(tmp).starts_with(h.work_root()),
        "{tmp}"
    );
    assert!(get("PATH").is_some());

    let allowed: &[&str] = if cfg!(windows) {
        &[
            "PATH",
            "SystemRoot",
            "SystemDrive",
            "ComSpec",
            "PATHEXT",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "TEMP",
            "TMP",
            "CI",
        ]
    } else {
        &["PATH", "HOME", "USER", "LANG", "TMPDIR", "CI"]
    };
    let auto_caches: &[&str] = &[
        "PNPM_STORE_DIR",
        "npm_config_cache",
        "YARN_CACHE_FOLDER",
        "BUN_INSTALL_CACHE_DIR",
        "GRADLE_USER_HOME",
        "UV_CACHE_DIR",
        "PIP_CACHE_DIR",
        "GOCACHE",
        "GOMODCACHE",
        "TURBO_CACHE_DIR",
        "CCACHE_DIR",
        "SCCACHE_DIR",
        "CP_HOME_DIR",
    ];
    for name in env.keys() {
        let known = name.starts_with("BELLA_")
            || name.starts_with("FROM_")
            || name == "SHARED"
            || name.to_ascii_lowercase().starts_with("programfiles")
            || allowed.iter().chain(auto_caches.iter()).any(|allowed| {
                if cfg!(windows) {
                    allowed.eq_ignore_ascii_case(name)
                } else {
                    allowed == name
                }
            })
            // Set by the containment adapter itself, see bella-contain.
            || name == "BELLA_SCOPE"
            // Added by the operating system to every process it starts.
            || (cfg!(windows) && name.starts_with('='))
            || (cfg!(target_os = "macos") && name == "__CF_USER_TEXT_ENCODING");
        assert!(known, "unexpected variable {name} in a step: {text}");
    }
}

#[test]
fn cancel_converges_on_cleanup_and_repeats_change_nothing() {
    let mut h = Harness::new();
    h.start_connected();
    let marker = h.outside("cleanup-ran");
    let offer = h.launch(spec(vec![
        helper("wait", "sleep|60"),
        helper("tidy", &format!("append|{marker}|tidy")).kind(StepKind::Cleanup),
    ]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_step(&id, "wait", StepState::Running);
    assert_eq!(h.ctl.cancel(&offer.attempt, 1), CommandResult::Applied);
    assert_eq!(h.ctl.cancel(&offer.attempt, 1), CommandResult::Applied);
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Cancelled));
    assert_eq!(
        h.ctl.step_states(&id, "wait"),
        [StepState::Running, StepState::Stopped]
    );
    assert_eq!(
        h.ctl.step_states(&id, "tidy"),
        [StepState::Running, StepState::Succeeded],
        "{}",
        h.ctl.dump()
    );
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "tidy\n");
    // Cancelling a released attempt is a no-op too.
    assert_eq!(h.ctl.cancel(&offer.attempt, 1), CommandResult::Applied);
    h.ctl.pump(Duration::from_millis(300));
    let releases = h
        .ctl
        .events_of(&id)
        .iter()
        .filter(|event| matches!(event, AttemptEvent::Released { .. }))
        .count();
    assert_eq!(releases, 1);
    h.assert_no_workspaces();
}

#[test]
fn cancel_with_zero_grace_still_runs_cleanup_step() {
    let mut h = Harness::new();
    h.start_connected();
    let marker = h.outside("cleanup-after-kill");
    let offer = h.launch(spec(vec![
        helper("wait", "sleep|60"),
        helper("tidy", &format!("append|{marker}|tidy")).kind(StepKind::Cleanup),
    ]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_step(&id, "wait", StepState::Running);
    // Zero grace forces an immediate hard kill before cleanup steps run.
    assert_eq!(h.ctl.cancel(&offer.attempt, 0), CommandResult::Applied);
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Cancelled));
    assert_eq!(
        h.ctl.step_states(&id, "tidy"),
        [StepState::Running, StepState::Succeeded],
        "{}",
        h.ctl.dump()
    );
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "tidy\n");
    h.assert_no_workspaces();
}

/// A25: Windows can keep a workspace file open after all job processes exit.
#[cfg(windows)]
#[test]
fn a25_reports_stopped_processes_while_workspace_removal_is_blocked() {
    use bella_core::job::CleanupState;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;

    let mut h = Harness::new();
    h.start_connected();
    let offer = h.launch(spec(vec![helper("wait", "sleep|60")]));
    let id = &offer.attempt.attempt_id;
    h.ctl.wait_step(id, "wait", StepState::Running);
    let workspace = h.journal().attempt(id).unwrap().unwrap().workspace.unwrap();
    let lock = OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(0)
        .open(Path::new(&workspace).join("held-open"))
        .unwrap();

    assert_eq!(h.ctl.cancel(&offer.attempt, 1), CommandResult::Applied);
    h.ctl.wait_event(id, "workspace quarantine", |event| {
        matches!(event, AttemptEvent::Quarantined { .. }).then_some(())
    });
    let events = h.ctl.events_of(id);
    let stopped = position(&events, |event| {
        matches!(
            event,
            AttemptEvent::Cleanup {
                state: CleanupState::ProcessesStopped,
                ..
            }
        )
    });
    let quarantined = position(&events, |event| {
        matches!(event, AttemptEvent::Quarantined { .. })
    });
    assert!(stopped < quarantined);
    assert_eq!(h.journal().held_resources().unwrap(), offer.reservation);
    drop(lock);

    let proof = h.ctl.wait_released(id);
    assert!(proof.scope_empty && proof.workspace_removed);
    h.assert_no_workspaces();
}

#[test]
fn a24_a_daemon_left_by_a_step_keeps_the_attempt_until_it_is_killed() {
    let mut h = Harness::new();
    h.start_connected();
    let beat = h.outside("beat");
    let offer = h.launch(spec(vec![helper("spawn", &format!("daemon|{beat}"))]));
    let id = offer.attempt.attempt_id.clone();
    wait_until("the daemon to beat", || {
        std::fs::metadata(&beat).is_ok_and(|meta| meta.len() > 0)
    });
    let proof = h.ctl.wait_released(&id);
    assert!(proof.scope_empty, "{proof:?}");
    // Released only once the daemon was gone.
    assert!(
        !still_growing(&beat, Duration::from_millis(400)),
        "the daemon outlived the release"
    );
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));
    h.assert_no_workspaces();
}

#[test]
fn a66_a_hidden_background_process_is_never_released_while_known_alive() {
    let mut h = Harness::new();
    let containment = bella_contain::native().unwrap();
    let tree = containment.enforcement().process_tree;
    h.containment = Some(containment);
    h.start_connected();
    let beat = h.outside("beat");
    let offer = h.launch(spec(vec![helper("spawn", &format!("hide|{beat}"))]));
    let id = offer.attempt.attempt_id.clone();
    wait_until("the hidden process to beat", || {
        std::fs::metadata(&beat).is_ok_and(|meta| meta.len() > 0)
    });
    let ended = h.ctl.wait("a release or a quarantine", |ctl| {
        ctl.events_of(&id)
            .into_iter()
            .find_map(|event| match event {
                AttemptEvent::Released { proof } => Some(Ok(proof.clone())),
                AttemptEvent::Quarantined { reason } => Some(Err(reason.clone())),
                _ => None,
            })
    });
    let pid = pid_after(&h.ctl.log(&id, "spawn", LogStream::Stdout), "hidden");
    let alive = still_growing(&beat, Duration::from_millis(400));
    if tree == Enforcement::Hard {
        // The whole tree is in the scope: it dies with it.
        let proof = ended.expect("a hard adapter releases the attempt");
        assert!(proof.scope_empty);
        assert!(!alive, "the hidden process survived a hard scope");
    } else {
        // The process-group adapter can lose a process that left the
        // session and dropped its tag. It then says so (advisory), and a
        // release never comes while it still sees a member.
        assert_ne!(tree, Enforcement::Hard);
        if alive && let Some(pid) = pid {
            kill_pid(pid);
        }
        match ended {
            Ok(proof) => assert!(proof.scope_empty),
            Err(reason) => assert!(
                reason.contains("alive") || reason.contains("tell"),
                "{reason}"
            ),
        }
    }
    if let Some(pid) = pid {
        kill_pid(pid);
    }
}

#[test]
fn a47_a_workspace_over_its_disk_reservation_goes_on_and_is_measured() {
    let mut h = Harness::new();
    h.start_connected();
    let mut spec = spec(vec![helper("fill", "write|big.bin|3000000|2")]);
    spec.envelope.peak.disk_bytes = 1_000_000;
    spec.envelope.maximum = spec.envelope.peak.clone();
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_heartbeat("the size of the workspace", |beat| {
        beat.attempts
            .iter()
            .filter_map(|report| report.usage.as_ref())
            .any(|usage| usage.disk_bytes >= 3_000_000)
    });
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    // The journal kept its reserve file for recovery records.
    let reserve = bella_journal::ReserveFile::beside(
        &h.data_dir().join(bella_worker::JOURNAL_FILE),
        bella_journal::RESERVE_BYTES,
    );
    assert!(reserve.is_present());
    h.assert_no_workspaces();
}

#[test]
fn a_second_daemon_on_the_same_data_directory_is_refused() {
    let mut h = Harness::new();
    h.start_connected();
    let config = h.config();
    let second =
        h.rt.block_on(bella_worker::run(config, std::future::pending()));
    match second {
        Err(bella_worker::WorkerError::AlreadyRunning { .. }) => {}
        other => panic!("a second daemon must be refused, got {other:?}"),
    }
    // The first one is unaffected.
    h.ctl.pump(Duration::from_millis(200));
    let offer = h.launch(spec(vec![helper("ok", "lines|1|0")]));
    h.ctl.wait_released(&offer.attempt.attempt_id);
    h.stop().unwrap();
    // Once it stopped, the directory can be used again.
    h.start_connected();
}

#[test]
fn self_test_runs_a_managed_command_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let report = bella_worker::self_test(dir.path(), None);
    assert!(report.command.ok, "{}", report.command.detail);
    assert!(!report.mechanism.is_empty());
    assert!(report.hardware.logical_cpus > 0);
    // The scratch directory is gone again.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_job_past_its_time_limit_goes_on_while_it_does_something() {
    let mut h = Harness::new();
    h.start_connected();
    // Five seconds of output, then five of silent work, in a job of one. A
    // busy machine may need seconds to start a process.
    let mut spec = spec(vec![
        helper("talks", "tick|13|400"),
        helper("works", "spin|5000"),
        helper("last", "lines|1|0"),
    ]);
    spec.timeout_secs = 1;
    spec.no_output_timeout_secs = Some(4);
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    let notes: String = ["talks", "works", "last"]
        .map(|step| h.ctl.log(&id, step, LogStream::System))
        .concat();
    assert_eq!(
        notes
            .matches("the job has passed its time limit of 1 s")
            .count(),
        1,
        "{notes}"
    );
}

#[test]
fn a_job_that_hangs_past_its_time_limit_is_timed_out() {
    let mut h = Harness::new();
    h.start_connected();
    let mut spec = spec(vec![
        helper("slow", "sleep|60"),
        helper("never", "lines|1|0").needs(&["slow"]),
    ]);
    spec.timeout_secs = 1;
    spec.no_output_timeout_secs = Some(1);
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    let proof = h.ctl.wait_released(&id);
    assert!(proof.scope_empty && proof.workspace_removed, "{proof:?}");
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::TimedOut {
            step: Some("slow".to_string())
        })
    );
    assert_eq!(
        h.ctl.step_states(&id, "slow"),
        [StepState::Running, StepState::TimedOut]
    );
    assert_eq!(h.ctl.step_states(&id, "never"), [StepState::Skipped]);
}

#[test]
fn services_become_ready_by_log_line_or_command_and_time_out_otherwise() {
    let mut h = Harness::new();
    h.start_connected();
    let (first, second) = (free_port(), free_port());
    let offer = h.launch(spec(vec![
        helper("by-log", &format!("listen|{first}"))
            .kind(StepKind::Service)
            .ready(
                ReadinessProbe::LogLine {
                    contains: "service ready".to_string(),
                },
                30,
            ),
        helper("by-command", &format!("listen|{second}"))
            .kind(StepKind::Service)
            .ready(
                ReadinessProbe::Command {
                    command: helper_command(&format!("connect|{second}")),
                },
                30,
            ),
        helper("check", &format!("connect|{first}")).needs(&["by-log", "by-command"]),
    ]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    for service in ["by-log", "by-command"] {
        assert_eq!(
            h.ctl.step_states(&id, service),
            [StepState::Running, StepState::Ready, StepState::Stopped],
            "{service}"
        );
    }

    // A service whose probe never passes times out, and its dependants skip.
    let port = free_port();
    let offer = h.launch(spec(vec![
        helper("mute", "sleep|60")
            .kind(StepKind::Service)
            .ready(ReadinessProbe::Tcp { port }, 1),
        helper("uses", "lines|1|0").needs(&["mute"]),
    ]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::TimedOut {
            step: Some("mute".to_string())
        })
    );
    assert_eq!(
        h.ctl.step_states(&id, "mute"),
        [StepState::Running, StepState::TimedOut]
    );
    assert_eq!(h.ctl.step_states(&id, "uses"), [StepState::Skipped]);
}

#[test]
fn a59_an_upload_failure_is_reported_and_leaves_the_outcome_alone() {
    let mut h = Harness::new();
    h.start_connected();
    h.refuse_uploads
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut spec = spec(vec![helper("make", "write|result.bin|1000|0")]);
    spec.outputs.artifacts = vec!["result.bin".to_string()];
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));
    assert!(
        !h.ctl
            .events_of(&id)
            .iter()
            .any(|event| matches!(event, AttemptEvent::ArtifactPublished { .. })),
        "nothing is announced that is not in the store"
    );
    let system = h.ctl.log(&id, bella_worker::SYSTEM_STEP, LogStream::System);
    assert!(
        system.contains("`result.bin` could not be uploaded"),
        "{system}"
    );
}

#[test]
fn artifacts_beyond_the_allowance_are_not_collected() {
    let mut h = Harness::new();
    h.start_connected();
    let mut spec = spec(vec![
        helper("small", "write|a-small.bin|300|0"),
        helper("large", "write|b-large.bin|1000|0"),
    ]);
    spec.outputs.artifacts = vec!["*.bin".to_string()];
    spec.outputs.max_artifact_bytes = 500;
    let offer = h.launch(spec);
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(h.ctl.outcome(&id), Some(Outcome::Succeeded));
    let published: Vec<String> = h
        .ctl
        .events_of(&id)
        .iter()
        .filter_map(|event| match event {
            AttemptEvent::ArtifactPublished { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(published, ["a-small.bin"]);
    let system = h.ctl.log(&id, bella_worker::SYSTEM_STEP, LogStream::System);
    assert!(system.contains("allowance of 500 bytes"), "{system}");
}

#[test]
fn a_silent_idle_step_is_only_warned_before_its_time_limit() {
    let mut h = Harness::new();
    h.start_connected();
    let offer = h.launch(spec(vec![helper("waits", "sleep|3").no_output_timeout(1)]));
    let id = offer.attempt.attempt_id.clone();
    h.ctl.wait_released(&id);
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    let system = h.ctl.log(&id, "waits", LogStream::System);
    assert_eq!(system.matches("has printed nothing").count(), 1, "{system}");
    assert!(system.contains("no_output_timeout"), "{system}");
    h.assert_no_workspaces();
}

#[test]
fn silent_cpu_busy_step_is_not_killed_by_no_output_timeout() {
    let mut h = Harness::new();
    h.start_connected();
    // Spins CPU silently for 5 s, past its time limit of 1 s, with a 4 s
    // no-output timeout: CPU use shows that it does not hang.
    let offer = h.launch(spec(vec![
        helper("compile", "spin|5000")
            .timeout(1)
            .no_output_timeout(4),
    ]));
    let id = offer.attempt.attempt_id.clone();
    let proof = h.ctl.wait_released(&id);
    assert!(proof.scope_empty && proof.workspace_removed, "{proof:?}");
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    assert_eq!(
        h.ctl.step_states(&id, "compile"),
        [StepState::Running, StepState::Succeeded]
    );
    h.assert_no_workspaces();
}

#[test]
fn no_output_timeout_zero_turns_off_the_warning() {
    let mut h = Harness::new();
    h.start_connected();
    let mut job = spec(vec![helper("quiet", "sleep|2")]);
    job.no_output_timeout_secs = Some(0);
    job.timeout_secs = 1;
    let offer = h.launch(job);
    let id = offer.attempt.attempt_id.clone();
    let proof = h.ctl.wait_released(&id);
    assert!(proof.scope_empty && proof.workspace_removed, "{proof:?}");
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    let system = h.ctl.log(&id, "quiet", LogStream::System);
    assert!(!system.contains("has printed nothing"), "{system}");
    h.assert_no_workspaces();
}

#[test]
fn output_resets_no_output_timeout() {
    let mut h = Harness::new();
    h.start_connected();
    // Prints 13 lines spaced 400 ms apart (~5 s total), past a time limit of
    // 1 s and under a 4 s silence timeout.
    let offer = h.launch(spec(vec![
        helper("chatty", "tick|13|400")
            .timeout(1)
            .no_output_timeout(4),
    ]));
    let id = offer.attempt.attempt_id.clone();
    let proof = h.ctl.wait_released(&id);
    assert!(proof.scope_empty && proof.workspace_removed, "{proof:?}");
    assert_eq!(
        h.ctl.outcome(&id),
        Some(Outcome::Succeeded),
        "{}",
        h.ctl.dump()
    );
    h.assert_no_workspaces();
}

#[test]
fn a_mounted_cache_is_observed_in_heartbeats_and_final_usage() {
    use bella_core::job::CacheMount;
    use bella_core::measurement::MeasurementCoverage;
    let mut h = Harness::with(Options {
        manual_clock: true,
        ..Options::default()
    });
    h.start_connected();
    for warm in [false, true] {
        let started = h.outside(if warm { "warm.started" } else { "cold.started" });
        let finish = h.outside(if warm { "warm.finish" } else { "cold.finish" });
        let mut spec = spec(vec![
            helper("populate", "write|target/out|100|0"),
            helper("wait", &format!("gate|{started}|{finish}|waiting|done")).needs(&["populate"]),
        ]);
        spec.caches.push(CacheMount {
            name: "target".into(),
            path: "target".into(),
            scope: Default::default(),
            mode: Default::default(),
            env: None,
        });
        let offer = h.launch(spec);
        let id = &offer.attempt.attempt_id;
        let heartbeat = h.ctl.wait_heartbeat("execution sample and mount", |beat| {
            beat.attempts.iter().any(|report| {
                report.attempt == offer.attempt
                    && report.usage_sampled_at.is_some()
                    && std::path::Path::new(&started).exists()
            })
        });
        let live = heartbeat
            .attempts
            .iter()
            .find(|r| r.attempt == offer.attempt)
            .unwrap()
            .usage
            .as_ref()
            .unwrap();
        assert_eq!(live.coverage, Some(MeasurementCoverage::ProcessTree));
        assert_eq!(live.execution_ms, None);
        assert_eq!(live.warm_caches == ["target"], warm);
        assert_eq!(live.cold_caches == ["target"], !warm);
        h.manual.as_ref().unwrap().advance(Duration::from_secs(12));
        std::fs::write(finish, b"go").unwrap();
        h.ctl.wait_released(id);
        let events = h.ctl.events_of(id);
        let final_usage = events
            .iter()
            .find_map(|event| match event {
                AttemptEvent::Exited {
                    outcome: Outcome::Succeeded,
                    usage,
                } => Some(usage),
                _ => None,
            })
            .unwrap();
        assert_eq!(final_usage.coverage, Some(MeasurementCoverage::ProcessTree));
        assert_eq!(final_usage.execution_ms, Some(12_000));
        assert_eq!(final_usage.warm_caches, live.warm_caches);
        assert_eq!(final_usage.cold_caches, live.cold_caches);
    }
}
