//! Models that explain failures, from the failing job to the fix. The
//! models are small programs that print a prepared answer.

use crate::support::{Fleet, Options, PATIENCE, eventually, script, write};
use serde_json::{Value, json};
use std::path::Path;

fn submitted(fleet: &Fleet, repo: &Path, code: i32) -> String {
    let run = fleet.bella_in(repo, &["submit", "check", "--lan-only", "--wait"], None);
    assert_eq!(run.code, code, "{}\n{}", run.stdout, run.stderr);
    run.stdout
        .lines()
        .find_map(|line| line.strip_prefix("job "))
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the job id is printed")
        .to_string()
}

#[test]
fn a_model_explains_a_failure_and_the_fix_is_compared_with_it() {
    let fleet = Fleet::start(Options::default());
    let check = script(
        "echo starting; test -f fixed.txt || { echo 'error: cannot find fixed.txt'; exit 1; }",
        "echo starting& if not exist fixed.txt (echo error: cannot find fixed.txt& exit 1)",
    );
    let recipe = format!(
        "[project]\nname = \"advised\"\n\n[recipes.check]\ncpu = 1\nmemory = \"256MiB\"\nrun = {check}\n"
    );
    let repo = fleet.repo("advised", &[("builderella.toml", &recipe)]);
    let job = submitted(&fleet, &repo, 1);
    let errors = fleet.bella_json(&["logs", &job, "--errors"]);
    let line = errors["summary"]["first_line"].as_u64().expect("a line");

    let answer = fleet.path().join("answer.txt");
    let says = |cause: &str| {
        let answer_json = json!({
            "lines": [line], "class": "missing_file", "cause": cause, "others": 0
        });
        write(&answer, &format!("Here it is:\n{answer_json}\n"));
    };
    let program = script(
        &format!("cat > /dev/null; cat '{}'", answer.display()),
        &format!("type {}", answer.display()),
    );
    let config = fleet.path().join("advisor.toml");
    write(
        &config,
        &format!(
            "[[models]]\nname = \"near\"\nlocal = true\ncommand = {program}\n\n\
             [[models]]\nname = \"far\"\ncommand = {program}\n"
        ),
    );
    let config = config.display().to_string();
    let explain = || -> Value {
        let run = fleet.bella(&["--json", "advisor", "run", "--once", "--config", &config]);
        run.ok().json()
    };

    says("fixed.txt is absent from the job.");
    // The output is searched just after the job is released.
    let passes = eventually("the failure to be explained", PATIENCE, || {
        Some(explain()).filter(|passes| passes[0]["noted"] == 1)
    });
    assert_eq!(passes[1]["withheld"], 1, "{passes}");
    assert_eq!(passes[1]["noted"], 0, "{passes}");
    assert_eq!(explain()[0]["noted"], 0);

    let notes = fleet.bella_json(&["advisor", "report"]);
    assert_eq!(notes.as_array().map(Vec::len), Some(1), "{notes}");
    assert_eq!(notes[0]["job_id"], job.as_str());
    assert_eq!(notes[0]["class"], "missing_file");
    assert_eq!(notes[0]["cause"], "fixed.txt is absent from the job.");
    assert!(notes[0]["fix"].is_null(), "{notes}");
    assert!(!fleet.job(&job).to_string().contains("is absent from"));

    write(&repo.join("fixed.txt"), "here\n");
    let fixed = submitted(&fleet, &repo, 0);
    let fix = eventually("the fix to be compared", PATIENCE, || {
        let notes = fleet.bella_json(&["advisor", "report"]);
        Some(notes[0]["fix"].clone()).filter(|fix| !fix.is_null())
    });
    assert_eq!(
        fix,
        json!({
            "job_id": fixed, "verdict": "named_the_fix", "changed": 1, "named": ["fixed.txt"]
        })
    );
    let text = fleet.bella(&["advisor", "report"]).ok().stdout;
    assert!(
        text.contains("near: 1 failures") && text.contains("among them fixed.txt"),
        "{text}"
    );
}
