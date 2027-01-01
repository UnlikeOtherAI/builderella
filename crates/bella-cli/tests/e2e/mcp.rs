//! `bella mcp` driven over its standard streams as an agent would.

use crate::support::{Fleet, McpSession, Options, script};
use serde_json::{Value, json};

fn initialized(fleet: &Fleet, repo: &std::path::Path) -> McpSession {
    let mut session = McpSession::start(fleet, repo);

    let init = session.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "bella-e2e", "version": "1" }
        }),
    );
    assert_eq!(init["protocolVersion"], "2025-06-18");
    session.notify("notifications/initialized", json!({}));

    session
}

/// A21 and the MCP tools end to end: initialize, list the tools, plan,
/// submit, wait, read the log and download the artifact into an allowed
/// root. Standard output carries only JSON-RPC, and closing the session
/// cancels nothing.
#[test]
fn a21_mcp_plans_submits_waits_reads_logs_and_downloads_over_stdio() {
    let fleet = Fleet::start(Options::default());
    let build = script(
        "mkdir -p out && printf 'mcp-artifact' > out/a.txt && echo from-the-mcp-job",
        r"mkdir out & (echo|set /p=mcp-artifact) > out\a.txt & echo from-the-mcp-job",
    );
    let repo = fleet.repo(
        "agent",
        &[(
            "builderella.toml",
            &format!(
                "[project]\nname = \"agent\"\n\n[recipes.build]\ninputs = [\"source.txt\"]\nartifacts = [\"out/a.txt\"]\nrun = {build}\n\n[recipes.needs-tool]\nhosts = [\"any\"]\nrequires = [\"bella-test-uninstalled-tool\"]\nrun = {build}\n"
            ),
        )],
    );
    std::fs::write(repo.join("source.txt"), "first").unwrap();
    let mut session = initialized(&fleet, &repo);
    let tools = session.request("tools/list", json!({}));
    let names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for wanted in [
        "plan_job",
        "submit_job",
        "wait_job",
        "read_logs",
        "get_artifacts",
        "cancel_job",
        "list_job_reports",
    ] {
        assert!(names.contains(&wanted), "{wanted} is offered: {names:?}");
    }

    let reports = session.call("list_job_reports", json!({}));
    assert_eq!(reports["findings"], json!([]));
    // The same queued job appears in the submission receipt, CLI and MCP. Only an
    // explicit decision to cancel changes its state.
    crate::support::eventually(
        "a fresh worker to assess dependencies",
        crate::support::PATIENCE,
        || {
            let fleet = fleet.fleet_view();
            fleet["machines"]
                .as_array()?
                .iter()
                .any(|m| {
                    m["last_seen_at"].is_number()
                        && m["effective_budget"].is_object()
                        && m["connected"] == true
                })
                .then_some(())
        },
    );
    let blocked = session.call(
        "submit_job",
        json!({"cacheable": false, "recipe":"needs-tool"}),
    );
    let blocked_id = blocked["job_id"].as_str().unwrap();
    assert!(
        blocked["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning
                .as_str()
                .unwrap()
                .contains("bella-test-uninstalled-tool")),
        "{blocked}"
    );
    for report in [
        session.call("list_job_reports", json!({})),
        fleet.bella_json(&["reports"]),
    ] {
        assert!(
            report["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["job_id"] == blocked_id && f["kind"] == "missing_dependency"),
            "{report}"
        );
    }
    assert_eq!(fleet.job(blocked_id)["phase"], "queued");
    let next = session.call(
        "submit_job",
        json!({"cacheable":false,"recipe":"needs-tool"}),
    );
    let next_id = next["job_id"].as_str().unwrap();
    assert!(
        next["optimization_hints"]
            .as_array()
            .is_some_and(|hints| hints
                .iter()
                .any(|hint| hint["code"] == "project_queue_backlog"
                    && hint["related_jobs"][0] == blocked_id)),
        "{next}"
    );
    let premature = session.request(
        "tools/call",
        json!({"name":"cancel_job","arguments":{"job_id":blocked_id,"replacement_job_id":next_id}}),
    );
    assert_eq!(premature["isError"], true);
    assert!(!fleet.job(blocked_id)["cancel_requested"].as_bool().unwrap());
    let stopped = session.call(
        "cancel_job",
        json!({"job_id":blocked_id,"replacement_job_id":next_id,"confirmed_no_consumers":true}),
    );
    assert_eq!(fleet.job(next_id)["phase"], "queued");
    session.call("cancel_job", json!({"job_id":next_id}));
    assert_eq!(stopped["outcome"]["type"], "cancelled");
    assert!(
        session.call("list_job_reports", json!({}))["findings"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let plan = session.call("plan_job", json!({ "recipe": "build" }));
    assert_eq!(plan["feasible"], true, "{plan}");

    let submitted = session.call(
        "submit_job",
        json!({"cacheable": true, "cache_context":"fixture-v1", "recipe":"build"}),
    );
    let id = submitted["job_id"].as_str().expect("a job id").to_string();
    assert!(
        submitted["dashboard_url"]
            .as_str()
            .is_some_and(|link| link.ends_with(&format!("/#/jobs/{id}"))),
        "{submitted}"
    );

    let mut waited = Value::Null;
    for _ in 0..10 {
        waited = session.call("wait_job", json!({ "job_id": id, "timeout_seconds": 20 }));
        if waited["timed_out"] == false {
            break;
        }
    }
    assert_eq!(waited["timed_out"], false, "{waited}");
    assert_eq!(waited["outcome"]["type"], "succeeded", "{waited}");
    // `wait_job` returns as soon as the outcome is known (before cleanup
    // finishes), while result-cache reuse requires `phase == finished` and
    // `cleanup == released`.
    let finished = fleet.wait_for_phase(&id, &["finished"]);
    assert_eq!(finished["cleanup"], "released", "{finished}");

    std::fs::write(repo.join("other-component.txt"), "changed").unwrap();
    let reused = session.call(
        "submit_job",
        json!({"recipe":"build","cacheable":true,"cache_context":"fixture-v1"}),
    );
    assert_eq!(reused["submission"], "reused_success", "{reused}");
    assert_eq!(reused["job_id"], id);
    assert_eq!(reused["cache_status"], "result_hit", "{reused}");
    assert_eq!(reused["snapshot_id"], submitted["snapshot_id"]);
    assert_ne!(
        reused["source_snapshot_id"],
        submitted["source_snapshot_id"]
    );
    let selection = json!({"build_key":"web-and-other-001","components":[
        {"recipe":"build","cacheable":true,"cache_context":"fixture-v1"},
        {"recipe":"needs-tool","cacheable":false}
    ]});
    let selected = session.call("submit_build", selection.clone());
    assert_eq!(selected["components"][0]["job_id"], id, "{selected}");
    assert_eq!(selected["components"][0]["submission"], "reused_success");
    assert_eq!(selected["components"].as_array().unwrap().len(), 2);
    assert!(selected["error"].is_null());
    let replay = session.call("submit_build", selection.clone());
    assert_eq!(
        replay["components"][1]["job_id"],
        selected["components"][1]["job_id"]
    );
    assert_eq!(replay["components"][1]["submission"], "replayed_request");
    fleet
        .bella(&["project", "set", "agent", "--allow-urgent", "true"])
        .ok();
    let urgent = session.call(
        "submit_build",
        json!({"build_key":"urgent-component-001","priority":"urgent","components":[
            {"recipe":"needs-tool","cacheable":false}
        ]}),
    );
    let urgent_id = urgent["components"][0]["job_id"].as_str().unwrap();
    let urgent_job = fleet.job(urgent_id);
    assert_eq!(urgent_job["priority"], "urgent");
    assert_eq!(urgent_job["phase"], "queued");
    std::fs::write(repo.join("source.txt"), "new revision").unwrap();
    let failed = session.request(
        "tools/call",
        json!({"name":"submit_build","arguments":selection}),
    );
    assert_eq!(failed["isError"], true);
    let mismatch = &failed["structuredContent"];
    assert_eq!(mismatch["stopped_at"], "build");
    assert!(mismatch["components"].as_array().unwrap().is_empty());
    assert!(mismatch["error"].is_object());
    let logs = session.call("read_logs", json!({ "job_id": id }));
    let text: String = logs["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["text"].as_str())
        .collect();
    assert!(text.contains("from-the-mcp-job"), "{logs}");

    let dest = repo.join("fetched");
    std::fs::create_dir_all(&dest).unwrap();
    let artifacts = session.call(
        "get_artifacts",
        json!({ "job_id": id, "download": true, "dest": dest.display().to_string() }),
    );
    assert_eq!(artifacts["downloaded_count"], 1, "{artifacts}");
    let bytes = std::fs::read(dest.join("out").join("a.txt")).expect("downloaded");
    assert_eq!(bytes, b"mcp-artifact");

    // A download outside the allowed roots is refused.
    let outside = fleet.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let refused = session.request(
        "tools/call",
        json!({
            "name": "get_artifacts",
            "arguments": { "job_id": id, "download": true, "dest": outside.display().to_string() }
        }),
    );
    assert_eq!(refused["isError"], true, "{refused}");

    // Every line on standard output was a JSON-RPC message.
    assert!(!session.transcript.is_empty());
    for line in &session.transcript {
        let value: Value = serde_json::from_str(line).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
    }
    assert_eq!(session.close(), 0);

    // Closing the session cancelled nothing.
    let job = fleet.job(&id);
    assert_eq!(job["cancel_requested"], false);
    assert_eq!(job["outcome"]["type"], "succeeded");
}

#[test]
fn a21_compile_tasks_supply_only_released_artifacts_to_a_fresh_join() {
    let fleet = Fleet::start(Options::default());
    let repo = fleet.repo("units", &[("one.txt", "one"), ("two.txt", "two")]);
    let argv =
        |unix: &str, windows: &str| serde_json::from_str::<Value>(&script(unix, windows)).unwrap();
    let mut session = initialized(&fleet, &repo);
    let build = json!({"build_key":"join-test-1","project":"units","tasks":[
        {"name":"combine","command":argv("cat one.o two.o > result","type one.o two.o > result"),"artifacts":["result"],
          "imports":[{"from":"one","path":"one.o"},{"from":"two","path":"two.o"}],"cacheable":false,"memory":"64MiB"},
        {"name":"one","command":argv("cp one.txt one.o","copy one.txt one.o"),"inputs":["one.txt"],"artifacts":["one.o"],"cacheable":false,"memory":"64MiB"},
        {"name":"two","command":argv("cp two.txt two.o","copy two.txt two.o"),"inputs":["two.txt"],"artifacts":["two.o"],"cacheable":false,"memory":"64MiB"}
    ]});
    for agent in ["codex", "claude"] {
        let preview = fleet.bella_json(&[
            "setup-agent",
            agent,
            "-C",
            repo.to_str().unwrap(),
            "--dry-run",
        ]);
        assert_eq!(preview["program"], agent);
        assert_eq!(
            preview["args"].as_array().unwrap().last().unwrap(),
            &preview["directory"]
        );
        assert!(!preview.to_string().contains("credentials.json"));
    }
    let plan = session.call("plan_build", build.clone());
    assert_eq!(plan["tasks"].as_array().unwrap().len(), 3);
    let receipt = session.call("submit_build", build.clone());
    let jobs = receipt["components"].as_array().unwrap();
    assert_eq!(jobs.len(), 3, "{receipt}");
    let id = jobs[2]["job_id"].as_str().unwrap();
    assert_eq!(jobs[2]["recipe"], "combine");
    let joined = fleet.wait_for_phase(id, &["finished"]);
    assert_eq!(joined["outcome"]["type"], "succeeded", "{joined}");
    assert_ne!(joined["snapshot_id"], receipt["source_snapshot_id"]);
    let replay = session.call("submit_build", build);
    assert_eq!(replay["components"][2]["job_id"], id);
    let ids: Vec<_> = jobs.iter().map(|j| j["job_id"].clone()).collect();
    let status = session.call("build_status", json!({"job_ids":ids}));
    assert_eq!(status["successful"], true, "{status}");
    let listed = session.call("get_artifacts", json!({"job_id":id}));
    assert!(listed.to_string().contains("result"), "{listed}");
}

/// The C compiler is also a prerequisite of the bundled SQLite build.
#[cfg(unix)]
#[test]
fn a21_native_compile_link_and_missing_dependency_through_mcp() {
    let fleet = Fleet::start(Options {
        workers: 2,
        ..Default::default()
    });
    for worker in ["worker-0", "worker-1"] {
        fleet
            .bella(&["machine", "policy", worker, "--max-concurrent", "1"])
            .ok();
    }
    let repo = fleet.repo(
        "objects",
        &[
            (
                "main.c",
                "extern int answer(void);\nint main(void){return answer()!=42;}\n",
            ),
            ("answer.c", "int answer(void){return 42;}\n"),
        ],
    );
    let mut session = initialized(&fleet, &repo);
    let receipt=session.call("submit_build",json!({"build_key":"native-link-1","project":"objects","tasks":[
        {"name":"main","command":["cc","-c","main.c","-o","main.o"],"inputs":["main.c"],"artifacts":["main.o"],"cacheable":false,"memory":"256MiB"},
        {"name":"answer","command":["cc","-c","answer.c","-o","answer.o"],"inputs":["answer.c"],"artifacts":["answer.o"],"cacheable":false,"memory":"256MiB"},
        {"name":"link","command":["/bin/sh","-c","cc main.o answer.o -o program && ./program"],"imports":[{"from":"main","path":"main.o"},{"from":"answer","path":"answer.o"}],"artifacts":["program"],"cacheable":false,"memory":"256MiB"}
    ]}));
    let jobs = receipt["components"].as_array().unwrap();
    assert_eq!(jobs.len(), 3, "{receipt}");
    let link = fleet.wait_for_phase(jobs[2]["job_id"].as_str().unwrap(), &["finished"]);
    for j in jobs {
        let job = fleet.job(j["job_id"].as_str().unwrap());
        assert_eq!(job["outcome"]["type"], "succeeded", "{job}");
        assert_eq!(job["cleanup"], "released");
        eprintln!(
            "{} {} {}",
            j["recipe"], j["job_id"], job["attempts"][0]["machine_name"]
        );
    }
    let artifact = session.call("get_artifacts", json!({"job_id":link["id"]}));
    assert!(artifact.to_string().contains("program"), "{artifact}");
    let failure=session.call("submit_build",json!({"build_key":"native-link-2","project":"objects","tasks":[
        {"name":"generate","command":["/bin/sh","-c","PATH=/nonexistent; export PATH; pnpm --version"],"artifacts":["gen.o"],"cacheable":false,"memory":"64MiB"},
        {"name":"blocked","command":["cc","gen.o"],"imports":[{"from":"generate","path":"gen.o"}],"cacheable":false,"memory":"64MiB"}
    ]}));
    let jobs = &failure["components"];
    let blocked = fleet.wait_for_phase(jobs[1]["job_id"].as_str().unwrap(), &["finished"]);
    assert_eq!(blocked["outcome"]["type"], "rejected", "{blocked}");
    assert!(blocked["attempts"].as_array().unwrap().is_empty());
    let failed = session.call("get_job", json!({"job_id":jobs[0]["job_id"]}));
    assert_eq!(failed["failure_help"]["capability"], "pnpm", "{failed}");
    assert!(
        failed["failure_help"]["machine"]
            .as_str()
            .unwrap()
            .starts_with("worker-")
    );
    assert!(!failed["failure_help"].to_string().contains("/nonexistent"));
    assert_eq!(failed["failure_errors"]["errors"], 1, "{failed}");
    let errors = session.call(
        "read_logs",
        json!({"job_id":jobs[0]["job_id"],"errors":true}),
    );
    assert!(
        errors["entries"][0]["text"]
            .as_str()
            .unwrap()
            .contains("pnpm: "),
        "{errors}"
    );
    let printed = fleet
        .bella(&["logs", jobs[0]["job_id"].as_str().unwrap(), "--errors"])
        .ok();
    assert!(printed.stdout.contains("not found"), "{}", printed.stdout);
}
