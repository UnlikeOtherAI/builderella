//! Jobs across cancellation and restarts of the worker and the controller,
//! and the machine owner's offline pause.

use crate::support::{Fleet, Options, PATIENCE, eventually, script, sleep_script, toml_str};
use serde_json::Value;
use std::time::{Duration, Instant};

fn sleeper_repo(fleet: &Fleet, name: &str, secs: u32, extra: &str) -> std::path::PathBuf {
    let run = sleep_script(secs, "sleeper-started");
    fleet.repo(
        name,
        &[(
            "builderella.toml",
            &format!("[project]\nname = \"{name}\"\n\n[recipes.sleep]\n{extra}run = {run}\n"),
        )],
    )
}

fn submit(fleet: &Fleet, repo: &std::path::Path) -> String {
    let document = fleet
        .bella_in(repo, &["--json", "submit"], None)
        .ok()
        .json();
    document["job"]["id"].as_str().unwrap().to_string()
}

/// Wait until the job's current attempt has started its step.
fn wait_until_running(fleet: &Fleet, id: &str) -> Value {
    eventually(&format!("job {id} to run its step"), PATIENCE, || {
        let job = fleet.job(id);
        let attempt = job["attempts"].as_array()?.last()?.clone();
        let running = attempt["steps"]
            .as_array()?
            .iter()
            .any(|step| step["state"] == "running");
        running.then_some(job)
    })
}

/// The first child signals that it started, then waits for the test to
/// release it or for the worker to stop it. A retry uses the same marker
/// in the private fixture directory and can finish immediately.
fn start_gated_job(
    fleet: &Fleet,
    project: &str,
    max_attempts: u32,
) -> (String, std::path::PathBuf) {
    let started = fleet.path().join("child-started");
    let finish = fleet.path().join("child-finish");
    let run = script(
        r#"if test -f "$START_MARKER"; then exit 0; fi
echo ready > "$START_MARKER" || exit 1
while ! test -f "$FINISH_MARKER"; do sleep 1; done"#,
        "gate.cmd",
    );
    let batch = concat!(
        "@echo off\r\n",
        "if exist \"%START_MARKER%\" exit /b 0\r\n",
        ">\"%START_MARKER%\" echo ready\r\n",
        "if errorlevel 1 exit /b 1\r\n",
        ":wait\r\n",
        "if exist \"%FINISH_MARKER%\" exit /b 0\r\n",
        "ping -n 2 127.0.0.1 >nul\r\n",
        "goto wait\r\n",
    );
    let recipe = format!(
        "[project]\nname = \"{project}\"\n\n[recipes.gate]\nmax_attempts = {max_attempts}\ncpu = 1\nmemory = \"128MiB\"\ntimeout = \"5m\"\nrun = {run}\nenv = {{ START_MARKER = {}, FINISH_MARKER = {} }}\n",
        toml_str(started.to_str().unwrap()),
        toml_str(finish.to_str().unwrap())
    );
    let repo = fleet.repo(
        project,
        &[("builderella.toml", &recipe), ("gate.cmd", batch)],
    );
    let id = submit(fleet, &repo);
    let waiting = Instant::now();
    loop {
        let job = fleet.job(&id);
        assert_ne!(
            job["phase"], "finished",
            "fixture exited before the test action: {}",
            job["outcome"]["type"]
        );
        let attempt = job["attempts"].as_array().and_then(|all| all.last());
        let marker = started.is_file();
        if marker && attempt.is_some_and(|a| a["started_at"].is_number()) {
            break;
        }
        assert!(
            waiting.elapsed() < PATIENCE,
            "fixture child did not start: job={id}, phase={}, queue_reason={}, attempt_phase={}, marker={marker}",
            job["phase"],
            job["queue_reason"]["code"],
            attempt.map_or(&Value::Null, |a| &a["phase"])
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    (id, finish)
}

/// A11/A13-style cancellation end to end: cancelling a running job is a
/// request; the worker stops the step and cleans up, and only then is the
/// job cancelled and its resources released.
#[test]
fn a11_cancel_of_a_running_job_ends_after_the_workers_cleanup() {
    let fleet = Fleet::start(Options::default());
    let repo = sleeper_repo(&fleet, "cancel", 120, "");
    let id = submit(&fleet, &repo);
    wait_until_running(&fleet, &id);

    assert!(fleet.bella_json(&["reports"])["findings"].is_array());
    assert_eq!(fleet.job(&id)["cancel_requested"], false);
    let cancelled = fleet.bella_json(&["cancel", &id]);
    assert_eq!(cancelled["cancel_requested"], true);

    let started = Instant::now();
    let waited = fleet.bella(&["--json", "wait", &id, "--timeout", "1m"]);
    assert_eq!(
        waited.code, 1,
        "a cancelled job is not a success: {}",
        waited.stderr
    );
    assert!(started.elapsed() < Duration::from_secs(60));
    let job = waited.json()["job"].clone();
    assert_eq!(job["phase"], "finished");
    assert_eq!(job["outcome"]["type"], "cancelled");
    assert_eq!(job["cleanup"], "released");
    // The newest attempt is the one that ran; an earlier one may be an
    // offer the worker rejected.
    let attempt = job["attempts"].as_array().unwrap().last().unwrap();
    assert_eq!(attempt["cleanup"], "released");
    assert!(attempt["released_at"].is_number());

    // The machine holds nothing any more.
    let fleet_view = fleet.fleet_view();
    let machine = &fleet_view["machines"][0];
    assert_eq!(machine["reserved"]["cpu_milli"], 0, "{machine}");
    assert!(machine["attempts"].as_array().unwrap().is_empty());
}

/// A16/A17-style worker crash + restart end to end: a worker killed mid-job
/// leaves its attempt held, not released; once it starts again it re-adopts the
/// running step shim seamlessly without losing the work, finishes attempt 1
/// with `succeeded`, and only then releases its reservation.
#[test]
fn a16_a_worker_killed_mid_job_releases_the_attempt_only_after_its_restart() {
    let mut fleet = Fleet::start(Options::default());
    let (id, finish) = start_gated_job(&fleet, "restart", 2);

    fleet.kill_worker(0);
    // Without the worker, nothing can prove the process is gone: the
    // attempt stays held.
    std::thread::sleep(Duration::from_secs(3));
    let job = fleet.job(&id);
    assert_ne!(job["phase"], "finished", "{job}");
    // A busy machine may reject an offer before one is accepted; such an
    // attempt never started. Exactly one attempt started, and it is held.
    let attempts = started_attempts(&job);
    assert_eq!(attempts.len(), 1, "{job}");
    assert!(attempts[0]["released_at"].is_null(), "{job}");
    let machine = fleet.fleet_view()["machines"][0].clone();
    assert_eq!(machine["reserved"], job["envelope"]["peak"], "{machine}");
    assert_eq!(machine["attempts"][0]["job_id"], id.as_str(), "{machine}");

    fleet.start_worker(0);
    fleet.wait_for_connected(1);
    std::fs::write(&finish, b"finish").unwrap();

    let waited = fleet.bella(&["--json", "wait", &id, "--timeout", "2m"]);
    assert_eq!(waited.code, 0, "{}\n{}", waited.stderr, fleet.daemon_logs());
    let job = waited.json()["job"].clone();
    let attempts = started_attempts(&job);
    assert_eq!(
        attempts.len(),
        1,
        "resumed attempt completed without retry: {job}"
    );
    assert_eq!(attempts[0]["outcome"]["type"], "succeeded", "{job}");
    assert!(attempts[0]["released_at"].is_u64(), "{job}");
    assert_eq!(job["outcome"]["type"], "succeeded");
    assert_eq!(job["cleanup"], "released");
}

/// Zero-interruption worker upgrade end to end: gracefully stopping and
/// restarting `bella worker run` while a multi-step job is executing leaves
/// step 1 alive under its detached shim, captures output produced before and
/// during the restart without loss or duplication, advances to step 2 on
/// restart, and finishes attempt 1 with `succeeded`.
#[test]
fn worker_graceful_restart_preserves_running_job_and_all_output() {
    let mut fleet = Fleet::start(Options::default());
    let started = fleet.path().join("upgrade-started");
    let finish = fleet.path().join("upgrade-finish");
    let step1_cmd = script(
        r#"echo before-upgrade-line
echo ready > "$START_MARKER" || exit 1
while ! test -f "$FINISH_MARKER"; do sleep 1; done
echo during-upgrade-line"#,
        "upgrade1.cmd",
    );
    let step2_cmd = script(r#"echo after-upgrade-line"#, "upgrade2.cmd");
    let batch1 = concat!(
        "@echo off\r\n",
        "echo before-upgrade-line\r\n",
        ">\"%START_MARKER%\" echo ready\r\n",
        "if errorlevel 1 exit /b 1\r\n",
        ":wait\r\n",
        "if exist \"%FINISH_MARKER%\" goto done\r\n",
        "ping -n 2 127.0.0.1 >nul\r\n",
        "goto wait\r\n",
        ":done\r\n",
        "echo during-upgrade-line\r\n",
    );
    let batch2 = "@echo off\r\necho after-upgrade-line\r\n";
    let recipe = format!(
        r#"[project]
name = "live-upgrade"

[recipes.upgrade]
description = "multi-step job surviving worker restart"
cpu = 1
memory = "256MiB"
timeout = "2m"
env = {{ START_MARKER = {start}, FINISH_MARKER = {fin} }}

[[recipes.upgrade.steps]]
name = "first"
kind = "task"
run = {step1_cmd}

[[recipes.upgrade.steps]]
name = "second"
kind = "task"
needs = ["first"]
run = {step2_cmd}
"#,
        start = toml_str(started.to_str().unwrap()),
        fin = toml_str(finish.to_str().unwrap()),
    );
    let repo = fleet.repo(
        "live-upgrade",
        &[
            ("builderella.toml", &recipe),
            ("upgrade1.cmd", batch1),
            ("upgrade2.cmd", batch2),
        ],
    );
    let id = submit(&fleet, &repo);
    eventually(
        "step 1 to start and emit before-upgrade-line",
        PATIENCE,
        || {
            if !started.exists() {
                return None;
            }
            let logs = fleet.bella(&["logs", &id]);
            logs.stdout.contains("before-upgrade-line").then_some(())
        },
    );

    // Stop the worker cleanly (simulating a service upgrade), let step 1
    // print and exit while the worker is down, then start the worker again.
    fleet.stop_worker(0);
    std::fs::write(&finish, b"go").unwrap();
    std::thread::sleep(Duration::from_secs(2));
    fleet.start_worker(0);
    fleet.wait_for_connected(1);

    let waited = fleet.bella(&["--json", "wait", &id, "--timeout", "2m"]);
    assert_eq!(waited.code, 0, "{}\n{}", waited.stderr, fleet.daemon_logs());
    let job = waited.json()["job"].clone();
    let attempts = started_attempts(&job);
    assert_eq!(
        attempts.len(),
        1,
        "worker restart must not create a second attempt: {job}"
    );
    assert_eq!(job["outcome"]["type"], "succeeded", "{job}");
    assert_eq!(job["cleanup"], "released", "{job}");

    let logs = fleet.bella(&["logs", &id]);
    assert_eq!(logs.code, 0, "{}", logs.stderr);
    assert_eq!(
        logs.stdout.matches("before-upgrade-line").count(),
        1,
        "logs={}",
        logs.stdout
    );
    assert_eq!(
        logs.stdout.matches("during-upgrade-line").count(),
        1,
        "logs={}",
        logs.stdout
    );
    assert_eq!(
        logs.stdout.matches("after-upgrade-line").count(),
        1,
        "logs={}",
        logs.stdout
    );
}

/// A60 end to end: the controller restarts while a worker is connected and
/// a job is running. The new epoch reconciles the worker before offering it
/// anything: the running attempt continues under the same generation, no
/// second attempt is created, and new work runs afterwards.
#[test]
fn a60_a_restarted_controller_reconciles_before_any_new_offer() {
    let mut fleet = Fleet::start(Options::default());
    let (id, finish) = start_gated_job(&fleet, "reconcile", 1);
    let before = fleet.job(&id);
    let offers_before = before["attempts"].as_array().unwrap().len();
    let running = started_attempts(&before);
    assert_eq!(running.len(), 1);
    let epoch_before = fleet.fleet_view()["controller_epoch"].as_u64().unwrap();

    fleet.restart_controller();
    let view = fleet.fleet_view();
    assert_eq!(view["controller_epoch"].as_u64().unwrap(), epoch_before + 1);
    fleet.wait_for_connected(1);
    std::fs::write(finish, b"finish").unwrap();

    let waited = fleet.bella(&["--json", "wait", &id, "--timeout", "2m"]);
    assert_eq!(waited.code, 0, "{}\n{}", waited.stderr, fleet.daemon_logs());
    let job = waited.json()["job"].clone();
    let attempts = job["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), offers_before, "restart created a new offer");
    let completed = started_attempts(&job);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0]["id"], running[0]["id"]);
    assert_eq!(completed[0]["generation"], running[0]["generation"]);
    assert_eq!(job["outcome"]["type"], "succeeded");

    // New work is offered once the worker has reconciled.
    let quick = sleeper_repo(&fleet, "after-restart", 0, "");
    let run = fleet.bella_in(&quick, &["submit", "--wait"], None);
    assert_eq!(run.code, 0, "{}", run.stderr);
}

/// `bella worker pause` works with the daemon stopped; once the worker is
/// back, it is offered nothing until it is resumed.
#[test]
fn a_pause_made_offline_stops_new_offers_after_the_worker_reconnects() {
    let mut fleet = Fleet::start(Options::default());
    fleet.stop_worker(0);
    let dir = fleet.worker_dir(0);
    let paused = fleet.bella_json(&["worker", "pause", "--data-dir", &dir]);
    assert_eq!(paused["paused"], true);
    fleet.start_worker(0);
    fleet.wait_for_connected(1);

    let repo = sleeper_repo(&fleet, "paused", 0, "");
    let id = submit(&fleet, &repo);
    let machine = eventually("the pause to reach the controller", PATIENCE, || {
        let view = fleet.fleet_view();
        let machine = view["machines"][0].clone();
        (machine["local_control"]["paused"] == true).then_some(machine)
    });
    assert_eq!(machine["connected"], true);
    std::thread::sleep(Duration::from_secs(3));
    let job = fleet.job(&id);
    assert_eq!(
        job["phase"], "queued",
        "nothing is offered to a paused worker: {job}"
    );
    assert!(job["attempts"].as_array().unwrap().is_empty());
    let explained = fleet.bella_json(&["explain", &id]);
    let text = explained.to_string();
    assert!(
        text.contains("machine_paused") || text.contains("paused"),
        "{text}"
    );

    fleet.bella_json(&["worker", "resume", "--data-dir", &dir]);
    let waited = fleet.bella(&["--json", "wait", &id, "--timeout", "1m"]);
    assert_eq!(waited.code, 0, "{}", waited.stderr);
    let status = fleet.bella_json(&["worker", "status", "--data-dir", &dir]);
    assert_eq!(status["local_control"]["paused"], false);
}

/// Ctrl-C during `bella wait` stops waiting only: exit 130, the job id and
/// the cancel command are printed, and the job keeps running to its end.
/// Unix only: a console Ctrl-C cannot be sent to one child process on
/// Windows from a test.
#[cfg(unix)]
#[test]
fn a21_ctrl_c_during_a_wait_stops_waiting_and_cancels_nothing() {
    let fleet = Fleet::start(Options::default());
    let (id, finish) = start_gated_job(&fleet, "interrupt", 1);

    let mut waiting = fleet.spawn("wait", &["wait", &id]);
    std::thread::sleep(Duration::from_secs(1));
    waiting.interrupt();
    let code = waiting.wait_exit(Duration::from_secs(20));
    let output = waiting.output();
    assert_eq!(code, Some(130), "{output}");
    assert!(output.contains(&format!("bella cancel {id}")), "{output}");
    assert!(output.contains("keeps running"), "{output}");

    let job = fleet.job(&id);
    assert_eq!(job["cancel_requested"], false, "{job}");
    std::fs::write(finish, b"finish").unwrap();
    let waited = fleet.bella(&["--json", "wait", &id, "--timeout", "1m"]);
    assert_eq!(waited.code, 0, "{}", waited.stderr);
    assert_eq!(waited.json()["job"]["outcome"]["type"], "succeeded");
}

/// The attempts of a job view that were started, oldest first. Offers a
/// worker rejected also appear as attempts, but never start.
fn started_attempts(job: &Value) -> Vec<Value> {
    job["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attempt| attempt["start_committed"] == true)
        .cloned()
        .collect()
}
