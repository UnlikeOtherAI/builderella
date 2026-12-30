//! Submitting and following jobs: success, failure, timeouts, what the
//! snapshot contains, idempotency and services.

use crate::support::{Fleet, Options, PATIENCE, eventually, script, sleep_script, write};
use serde_json::Value;

fn recipe(project: &str, body: &str) -> String {
    format!("[project]\nname = \"{project}\"\n\n{body}")
}

/// The happy path, end to end: login (done by the fleet), submit with
/// `--wait --follow`, the log lines arrive, the artifact downloads
/// byte-identical, the job is released and the dashboard link is printed.
#[test]
fn submit_wait_follow_downloads_the_artifact_and_releases_the_job() {
    let fleet = Fleet::start(Options::default());
    let build = script(
        "mkdir -p out && cat input.txt > out/result.txt && echo line-one && echo line-two",
        r"mkdir out & type input.txt > out\result.txt & echo line-one & echo line-two",
    );
    let repo = fleet.repo(
        "happy",
        &[
            (
                "builderella.toml",
                &recipe(
                    "happy",
                    &format!(
                        "[recipes.build]\ncpu = 1\nmemory = \"256MiB\"\nartifacts = [\"out/result.txt\"]\nrun = {build}\n"
                    ),
                ),
            ),
            ("input.txt", "payload\n"),
        ],
    );

    let run = fleet
        .bella_in(&repo, &["submit", "build", "--wait", "--follow"], None)
        .ok();
    assert!(run.stdout.contains("line-one"), "{}", run.stdout);
    assert!(run.stdout.contains("line-two"), "{}", run.stdout);
    let job_id = run
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("job "))
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the job id is printed")
        .to_string();
    assert!(
        run.stdout
            .contains(&format!("{}/#/jobs/{job_id}", fleet.url)),
        "the dashboard link is printed: {}",
        run.stdout
    );
    assert!(run.stdout.contains("succeeded"), "{}", run.stdout);

    let job = fleet.job(&job_id);
    assert_eq!(job["phase"], "finished");
    assert_eq!(job["outcome"]["type"], "succeeded");
    assert_eq!(job["cleanup"], "released");
    // The last attempt is the one that ran: a worker may reject an offer
    // first (for example while its telemetry settles), which adds an
    // attempt that never started.
    assert!(
        last_attempt(&job)["released_at"].is_number(),
        "the attempt was released: {job}"
    );

    let dest = fleet.path().join("downloads");
    fleet
        .bella(&[
            "artifacts",
            &job_id,
            "--download",
            &dest.display().to_string(),
        ])
        .ok();
    let bytes = std::fs::read(dest.join("out").join("result.txt")).expect("downloaded");
    assert_eq!(bytes, b"payload\n");

    // A second download never overwrites what is there.
    let again = fleet.bella(&[
        "artifacts",
        &job_id,
        "--download",
        &dest.display().to_string(),
    ]);
    assert_eq!(again.code, 2, "{}", again.stderr);
    assert!(again.stderr.contains("already exists"), "{}", again.stderr);
    assert_eq!(
        std::fs::read(dest.join("out").join("result.txt")).unwrap(),
        b"payload\n"
    );

    let logs = fleet.bella(&["logs", &job_id]).ok();
    assert!(logs.stdout.contains("line-two"));
}

/// A failing step: exit 1, and the step's last lines on standard error.
#[test]
fn a_failing_step_exits_1_with_its_last_lines() {
    let fleet = Fleet::start(Options::default());
    let fail = script(
        "echo about-to-fail; echo the-reason-is-here; exit 3",
        "echo about-to-fail & echo the-reason-is-here & exit /b 3",
    );
    let repo = fleet.repo(
        "failing",
        &[(
            "builderella.toml",
            &recipe("failing", &format!("[recipes.check]\nrun = {fail}\n")),
        )],
    );
    let run = fleet.bella_in(&repo, &["submit", "--wait"], None);
    assert_eq!(
        run.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    assert!(run.stderr.contains("the-reason-is-here"), "{}", run.stderr);
    assert!(
        run.stdout.contains("failed in step main (exit 3)"),
        "{}",
        run.stdout
    );

    // `--json` gives one document with the outcome.
    let run = fleet.bella_in(&repo, &["--json", "submit", "--wait"], None);
    assert_eq!(run.code, 1);
    let document = run.json();
    assert_eq!(document["job"]["outcome"]["type"], "failed");
    assert_eq!(document["job"]["outcome"]["exit_code"], 3);
}

/// Submission checks: a machine named in another case runs there, a name no
/// machine answers to is refused with the closest one, and a capability no
/// machine reports is explained as such instead of as a missing install.
#[test]
fn a_machine_pin_and_a_capability_name_are_checked_at_submission() {
    let fleet = Fleet::start(Options::default());
    let hello = script("echo pinned-run", "echo pinned-run");
    let repo = fleet.repo(
        "pins",
        &[(
            "builderella.toml",
            &recipe(
                "pins",
                &format!(
                    "[recipes.build]\ncpu = 1\nmemory = \"256MiB\"\nrun = {hello}\n\n\
                     [recipes.typo]\ncpu = 1\nmemory = \"256MiB\"\nrequires = [\"gti\"]\n\
                     run = {hello}\n"
                ),
            ),
        )],
    );

    let run = fleet
        .bella_in(
            &repo,
            &[
                "--json",
                "submit",
                "build",
                "--machine",
                "WORKER-0",
                "--wait",
            ],
            None,
        )
        .ok();
    let document = run.json();
    assert_eq!(
        document["job"]["outcome"]["type"], "succeeded",
        "{document}"
    );
    let job = fleet.job(document["job"]["id"].as_str().expect("a job id"));
    assert_eq!(last_attempt(&job)["machine_name"], "worker-0", "{job}");

    let refused = fleet.bella_in(
        &repo,
        &["--json", "submit", "build", "--machine", "worker-9"],
        None,
    );
    assert_eq!(refused.code, 4, "{}", refused.stderr);
    let error = &refused.json()["error"];
    assert_eq!(error["code"], "bad_request", "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("did you mean `worker-0`?")),
        "{error}"
    );

    let typo = fleet
        .bella_in(&repo, &["--json", "submit", "typo"], None)
        .ok();
    let id = typo.json()["job"]["id"]
        .as_str()
        .expect("a job id")
        .to_string();
    let explain = fleet.bella(&["explain", &id]).ok();
    assert!(
        explain.stdout.contains(
            "no machine in this fleet reports a capability named `gti`; did you mean `git`?"
        ),
        "{}",
        explain.stdout
    );
    fleet.bella(&["cancel", &id]).ok();
}

/// Warnings: a job no machine can run says so, with a fix, in its receipt,
/// in `bella jobs` and in `bella fleet`; a stopped worker is reported as
/// out of contact once the threshold passes.
#[test]
fn warnings_name_a_job_no_machine_can_run_and_a_silent_machine() {
    let mut fleet = Fleet::start(Options {
        controller_args: &["--warn-queued-after", "1s", "--warn-offline-after", "1s"],
        ..Options::default()
    });
    let hello = script("echo hi", "echo hi");
    let repo = fleet.repo(
        "warn",
        &[(
            "builderella.toml",
            &recipe(
                "warn",
                &format!(
                    "[recipes.typo]\ncpu = 1\nmemory = \"256MiB\"\nrequires = [\"gti\"]\nrun = {hello}\n"
                ),
            ),
        )],
    );

    let receipt = fleet
        .bella_in(&repo, &["--json", "submit", "typo"], None)
        .ok()
        .json();
    let id = receipt["job"]["id"].as_str().expect("a job id").to_string();
    let warning = &receipt["job"]["warnings"][0];
    assert_eq!(warning["code"], "never_runnable", "{receipt}");
    assert_eq!(warning["scope"], "job", "{receipt}");
    assert!(
        warning["fix"]
            .as_str()
            .is_some_and(|fix| fix.starts_with("correct the requirement's name")),
        "{receipt}"
    );
    assert!(
        receipt["warnings"].as_array().is_some_and(|lines| lines
            .iter()
            .filter_map(Value::as_str)
            .any(|line| line.starts_with("no machine can ever run this job as submitted"))),
        "{receipt}"
    );

    // The list tells what the last scheduling pass found, so the warning is
    // there once the job has been through one.
    eventually("the listed job to carry the warning", PATIENCE, || {
        let jobs = fleet.bella_json(&["jobs", "--state", "queued"]);
        let listed = jobs
            .as_array()?
            .iter()
            .find(|job| job["id"] == id.as_str())
            .expect("the job is listed");
        (listed["warnings"][0]["code"] == "never_runnable").then_some(())
    });

    fleet.stop_worker(0);
    let warnings = eventually("the stopped worker to be reported", PATIENCE, || {
        let overview = fleet.bella_json(&["fleet"]);
        let warnings = overview["warnings"].as_array()?.clone();
        warnings
            .iter()
            .any(|warning| warning["code"] == "machine_offline")
            .then_some(warnings)
    });
    let offline = warnings
        .iter()
        .find(|warning| warning["code"] == "machine_offline")
        .expect("an offline warning");
    assert_eq!(offline["scope"], "fleet");
    assert_eq!(offline["machines"][0], "worker-0", "{offline}");
    assert!(
        warnings
            .iter()
            .any(|warning| warning["code"] == "never_runnable" && warning["jobs"][0] == id.as_str()),
        "{warnings:?}"
    );
    let text = fleet.bella(&["fleet"]).ok();
    assert!(
        text.stdout
            .contains("warning: 1 machine has been out of contact for over 1 s: worker-0"),
        "{}",
        text.stdout
    );
    fleet.bella(&["cancel", &id]).ok();
}

/// A21 end to end: a wait that times out exits 3 and cancels nothing; the
/// job still runs to completion.
#[test]
fn a21_a_wait_timeout_exits_3_and_the_job_still_finishes() {
    let fleet = Fleet::start(Options::default());
    let slow = sleep_script(4, "started");
    let repo = fleet.repo(
        "slow",
        &[(
            "builderella.toml",
            &recipe("slow", &format!("[recipes.slow]\nrun = {slow}\n")),
        )],
    );
    let run = fleet.bella_in(
        &repo,
        &["--json", "submit", "--wait", "--wait-timeout", "1s"],
        None,
    );
    assert_eq!(
        run.code, 3,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    let document = run.json();
    assert_eq!(document["timed_out"], true);
    let id = document["job"]["id"].as_str().unwrap().to_string();
    assert!(!document["job"]["cancel_requested"].as_bool().unwrap());

    let waited = fleet.bella(&["--json", "wait", &id, "--timeout", "1m"]);
    assert_eq!(waited.code, 0, "{}", waited.stderr);
    let job = waited.json()["job"].clone();
    assert_eq!(job["outcome"]["type"], "succeeded");
    assert_eq!(job["cancel_requested"], false);
}

/// A33-style, end to end: an uncommitted edit and an untracked file reach
/// the worker; an ignored file and a secret-looking file do not, and the
/// secret is reported.
#[test]
fn a33_the_dirty_worktree_reaches_the_worker_without_ignored_files_or_secrets() {
    let fleet = Fleet::start(Options::default());
    let check = script(
        "cat edited.txt; [ -f untracked.txt ] && echo has-untracked; [ -e ignored.txt ] || echo no-ignored; [ -e .env ] || echo no-secret",
        "type edited.txt & (if exist untracked.txt echo has-untracked) & (if not exist ignored.txt echo no-ignored) & (if not exist .env echo no-secret)",
    );
    let repo = fleet.repo(
        "dirty",
        &[
            (
                "builderella.toml",
                &recipe("dirty", &format!("[recipes.tree]\nrun = {check}\n")),
            ),
            ("edited.txt", "committed-content\n"),
            (".gitignore", "ignored.txt\n"),
        ],
    );
    write(&repo.join("edited.txt"), "uncommitted-edit\n");
    write(&repo.join("untracked.txt"), "new\n");
    write(&repo.join("ignored.txt"), "ignored\n");
    write(&repo.join(".env"), "TOKEN=do-not-upload\n");

    let run = fleet.bella_in(&repo, &["--json", "submit", "--wait", "--follow"], None);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let document = run.json();
    let secrets: Vec<&str> = document["excluded_secrets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(secrets, [".env"], "the secret is reported");
    // With --json the followed log goes to standard error.
    for marker in [
        "uncommitted-edit",
        "has-untracked",
        "no-ignored",
        "no-secret",
    ] {
        assert!(
            run.stderr.contains(marker),
            "missing {marker}:\n{}",
            run.stderr
        );
    }
    assert!(!run.stderr.contains("committed-content"));
    assert!(!run.stdout.contains("do-not-upload"));
}

/// The same idempotency key returns the same job.
#[test]
fn resubmitting_with_the_same_key_returns_the_same_job() {
    let fleet = Fleet::start(Options::default());
    let quick = script("echo quick", "echo quick");
    let repo = fleet.repo(
        "idempotent",
        &[(
            "builderella.toml",
            &recipe("idempotent", &format!("[recipes.quick]\nrun = {quick}\n")),
        )],
    );
    let first = fleet
        .bella_in(&repo, &["--json", "submit"], None)
        .ok()
        .json();
    let key = first["idempotency_key"].as_str().unwrap().to_string();
    let again = fleet
        .bella_in(
            &repo,
            &["--json", "submit", "--idempotency-key", &key],
            None,
        )
        .ok()
        .json();
    assert_eq!(first["job"]["id"], again["job"]["id"]);
    let other = fleet
        .bella_in(&repo, &["--json", "submit"], None)
        .ok()
        .json();
    assert_ne!(first["job"]["id"], other["job"]["id"]);
}

/// A19 end to end: a service and the test that runs against it reserve
/// their combined peak, the test waits for the service's readiness, and the
/// job succeeds.
#[test]
fn a19_a_service_and_its_test_run_together_under_their_combined_reservation() {
    let fleet = Fleet::start(Options::default());
    let service = sleep_script(30, "service-ready");
    let test = script("echo tests-ran", "echo tests-ran");
    let body = format!(
        "[recipes.e2e]\n\n[[recipes.e2e.steps]]\nname = \"svc\"\nkind = \"service\"\ncpu = 0.25\nmemory = \"64MiB\"\nrun = {service}\nready = {{ log = \"service-ready\", timeout = \"30s\" }}\n\n[[recipes.e2e.steps]]\nname = \"tests\"\nkind = \"test\"\nneeds = [\"svc\"]\ncpu = 0.5\nmemory = \"128MiB\"\nrun = {test}\n"
    );
    let repo = fleet.repo(
        "service",
        &[("builderella.toml", &recipe("service", &body))],
    );

    let plan = fleet
        .bella_in(&repo, &["--json", "plan", "e2e"], None)
        .ok()
        .json();
    assert_eq!(plan["envelope"]["peak"]["cpu_milli"], 750);
    assert_eq!(plan["envelope"]["peak"]["memory_bytes"], 192u64 << 20);
    assert_eq!(plan["plan"]["feasible"], true);

    let run = fleet.bella_in(
        &repo,
        &["--json", "submit", "e2e", "--wait", "--follow"],
        None,
    );
    assert_eq!(run.code, 0, "{}", run.stderr);
    let job = run.json()["job"].clone();
    assert_eq!(job["envelope"]["peak"]["cpu_milli"], 750);
    assert!(run.stderr.contains("service-ready"), "{}", run.stderr);
    assert!(run.stderr.contains("tests-ran"), "{}", run.stderr);
    let steps = last_attempt(&job)["steps"].as_array().unwrap();
    let state = |name: &str| {
        steps
            .iter()
            .find(|step| step["name"] == name)
            .map(|step| step["state"].clone())
            .unwrap_or_default()
    };
    assert_eq!(state("tests"), "succeeded", "{job}");
    assert_ne!(state("svc"), "failed", "{job}");
}

/// Administrators can declare countable tokens on a machine via
/// `bella machine policy --token NAME=COUNT` (and clear them with
/// `--clear-tokens`), enabling recipes with `tokens = { gpu = 1 }` to match
/// and serialize cleanly on that machine.
#[test]
fn machine_policy_tokens_cli_sets_displays_schedules_and_clears() {
    let fleet = Fleet::start(Options::default());
    let body = format!(
        "[recipes.render]\ncpu = 1\nmemory = \"128MiB\"\ntokens = {{ gpu = 1 }}\nrun = {}\n",
        script("echo rendered-ok", "echo rendered-ok")
    );
    let repo = fleet.repo(
        "gpu-project",
        &[("builderella.toml", &recipe("gpu-project", &body))],
    );

    // Before declaring `gpu=1`, the recipe is not feasible on worker-0.
    let before = fleet
        .bella_in(&repo, &["--json", "plan", "render"], None)
        .ok()
        .json();
    assert_eq!(before["plan"]["feasible"], false, "{before}");

    // Bad inputs are rejected locally before contacting the controller.
    for bad in ["gpu", "GPU=1", "gpu=0", "gpu=abc"] {
        let res = fleet.bella(&["machine", "policy", "worker-0", "--token", bad]);
        assert_ne!(res.code, 0, "--token {bad} must fail");
    }
    let dup = fleet.bella(&[
        "machine", "policy", "worker-0", "--token", "gpu=1", "--token", "gpu=2",
    ]);
    assert_ne!(dup.code, 0, "duplicate --token must fail");

    // Declare `gpu=1` and `device:cam-0=2` on worker-0.
    let set = fleet
        .bella(&[
            "machine",
            "policy",
            "worker-0",
            "--token",
            "gpu=1",
            "--token",
            "device:cam-0=2",
        ])
        .ok();
    assert!(
        set.stdout.contains("tokens: device:cam-0=2, gpu=1"),
        "{}",
        set.stdout
    );

    // Now the recipe plans feasible and executes to success.
    let after = fleet
        .bella_in(&repo, &["--json", "plan", "render"], None)
        .ok()
        .json();
    assert_eq!(after["plan"]["feasible"], true, "{after}");
    let run = fleet
        .bella_in(&repo, &["submit", "render", "--wait", "--follow"], None)
        .ok();
    assert!(run.stdout.contains("rendered-ok"), "{}", run.stdout);

    // Clearing tokens removes them from policy and budget.
    let cleared = fleet
        .bella(&["machine", "policy", "worker-0", "--clear-tokens"])
        .ok();
    assert!(!cleared.stdout.contains("tokens:"), "{}", cleared.stdout);
    let after_clear = fleet
        .bella_in(&repo, &["--json", "plan", "render"], None)
        .ok()
        .json();
    assert_eq!(after_clear["plan"]["feasible"], false, "{after_clear}");
}

/// The newest attempt of a job view; earlier ones may be offers the worker
/// rejected before anything started.
fn last_attempt(job: &Value) -> &Value {
    job["attempts"]
        .as_array()
        .and_then(|attempts| attempts.last())
        .expect("the job has an attempt")
}

/// Exercise the frozen recipe, real worker, wire protocol and CLI, including
/// a queued daemon client that has no installed tool and will never execute.
#[test]
fn job_and_explain_distinguish_observed_mounts_from_a_delegated_command() {
    let fleet = Fleet::start(Options::default());
    let build = script("echo docker > derived/item", r"echo docker > derived\item");
    let daemon = script("docker --version", "docker --version");
    let repo = fleet.repo(
        "observations",
        &[(
            "builderella.toml",
            &recipe(
                "observations",
                &format!(
                    r#"
[recipes.cached]
hosts = ["any"]
cpu = 1
memory = "256MiB"
caches = [{{ name = "derived", path = "derived", scope = "project" }}]
run = {build}

[recipes.delegated]
hosts = ["any"]
requires = ["bella-test-uninstalled-tool"]
run = {daemon}
"#
                ),
            ),
        )],
    );

    for (status, field) in [("cold_cache", "cold_caches"), ("warm_cache", "warm_caches")] {
        let submitted = fleet
            .bella_in(&repo, &["--json", "submit", "cached", "--wait"], None)
            .ok()
            .json();
        let id = submitted["job"]["id"].as_str().unwrap();
        let job = fleet.wait_for_phase(id, &["finished"]);
        assert_eq!(job["cache_status"], status, "{job}");
        let attempt = last_attempt(&job);
        assert!(attempt["observation_started_at"].is_number(), "{attempt}");
        assert_eq!(attempt["usage"]["coverage"], "process_tree", "{attempt}");
        assert!(attempt["usage"]["execution_ms"].is_number(), "{attempt}");
        assert_eq!(attempt["usage"][field][0], "derived", "{attempt}");
        assert_ne!(job["delegates_to_daemon"], true);
        assert!(
            !job["optimization_hints"]
                .to_string()
                .contains("uncached_build")
        );
    }

    let delegated = fleet
        .bella_in(
            &repo,
            &["--json", "submit", "delegated", "--machine", "worker-0"],
            None,
        )
        .ok()
        .json();
    let id = delegated["job"]["id"].as_str().unwrap();
    let job = fleet.job(id);
    assert_eq!(job["delegates_to_daemon"], true, "{job}");
    assert_eq!(job["auto_size"], false);
    let hints = job["optimization_hints"].to_string();
    assert!(
        hints.contains("single_host_pin") && !hints.contains("uncached_build"),
        "{hints}"
    );
    let explanation = fleet.bella_json(&["explain", id]);
    assert!(
        explanation["suggestions"]
            .to_string()
            .contains("without another compatible worker"),
        "{explanation}"
    );
    assert_eq!(fleet.job(id)["phase"], "queued");
    fleet.bella(&["cancel", id]).ok();
}
