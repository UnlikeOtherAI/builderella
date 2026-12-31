//! What is kept about failed jobs, and how later failures are compared
//! with them.

use crate::common::{Fixture, base64, exited, fixture, lost, proof, spec, vector};
use bella_core::api::{JobView, SubmitJobRequest, WarningCode};
use bella_core::ids::{JobId, MachineId};
use bella_core::job::{AD_HOC_RECIPE, CommandSpec, JobPhase, JobSpec, Outcome};
use bella_core::protocol::{AttemptEvent, AttemptRef, LogChunk, LogStream, ReleaseProof};
use bella_ledger::{LedgerError, ReleaseOutcome};

fn failed(step: &str) -> Outcome {
    Outcome::Failed {
        step: Some(step.into()),
        exit_code: Some(1),
    }
}

fn print(f: &Fixture, attempt: &AttemptRef, step: &str, stream: LogStream, text: &str) {
    let mut offset = 0;
    // Chunks end anywhere, also in the middle of a line.
    for part in text.as_bytes().chunks(97) {
        let ack = f
            .ledger
            .append_log(&LogChunk {
                attempt: attempt.clone(),
                step: step.into(),
                stream,
                offset,
                data_b64: base64(part),
                truncated: false,
            })
            .unwrap();
        offset = ack.through_offset;
    }
}

struct Run<'a> {
    f: &'a Fixture,
    spec: JobSpec,
    source: &'a str,
}

impl Run<'_> {
    fn request(&self) -> SubmitJobRequest {
        SubmitJobRequest {
            snapshot_id: self.f.snapshot("app", self.source),
            ..self.f.request("app", self.spec.clone())
        }
    }

    fn submit(&self) -> JobId {
        self.f
            .ledger
            .submit_job(&self.f.dev, None, &self.request())
            .unwrap()
            .id
    }

    /// Submit, print `output` in the step `test` and end with `outcome`.
    fn end(&self, machine: &MachineId, output: &str, outcome: Outcome) -> JobId {
        let job = self.submit();
        let attempt = self
            .f
            .try_offer(&job, machine, &vector(1000, 1))
            .unwrap()
            .attempt;
        self.f.accept(&attempt);
        self.f
            .ledger
            .commit_start(&attempt, self.f.ledger.epoch())
            .unwrap();
        print(self.f, &attempt, "test", LogStream::Stdout, output);
        self.f.finish(&attempt, outcome);
        self.f.advance_secs(60);
        job
    }

    fn fail(&self, machine: &MachineId, output: &str) -> JobId {
        let job = self.end(machine, output, failed("test"));
        assert!(self.f.ledger.index_failure(&job).unwrap());
        job
    }
}

fn run<'a>(f: &'a Fixture, source: &'a str) -> Run<'a> {
    Run {
        f,
        spec: spec(),
        source,
    }
}

fn view(f: &Fixture, job: &JobId) -> JobView {
    f.ledger.job(job).unwrap()
}

#[test]
fn an_early_error_is_located_and_can_be_read_from_its_cursor() {
    let f = fixture();
    let machine = f.machine("one");
    let mut log = String::from("start\n");
    for i in 0..800 {
        log.push_str(&format!("compiled unit {i}\n"));
    }
    log.push_str("/home/me/work/0123456789ab/src/a.ts(3,4): error TS2345: wrong type\n");
    for i in 0..800 {
        log.push_str(&format!("compiled unit {i} again\n"));
    }
    log.push_str("Command failed\n");
    let job = run(&f, "s1").end(&machine, &log, failed("test"));

    // The answer is the same before and after it is stored.
    let before = view(&f, &job);
    assert!(f.ledger.index_failure(&job).unwrap());
    assert!(!f.ledger.index_failure(&job).unwrap(), "each job once");
    let after = view(&f, &job);
    assert_eq!(before.failure_errors, after.failure_errors);
    assert_eq!(after.failure_history, None, "nothing to compare with");

    let errors = after.failure_errors.unwrap();
    assert_eq!(
        (errors.step.as_str(), errors.errors, errors.first_line),
        ("test", 1, 802)
    );
    let page = f
        .ledger
        .read_logs(
            &job,
            &bella_core::api::LogQuery {
                cursor: Some(errors.first_cursor.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        page.entries[0]
            .text
            .starts_with("/home/me/work/0123456789ab/src/a.ts(3,4): error"),
        "{}",
        &page.entries[0].text[..80]
    );

    let evidence = f.ledger.failure_evidence(&job).unwrap();
    assert_eq!(evidence.total_lines, 1603);
    assert_eq!(evidence.cursor, errors.first_cursor);
    let numbered = evidence.numbered();
    assert!(
        numbered.contains(&"802: <job>/a.ts(3,4): error TS2345: wrong type".to_string()),
        "{numbered:?}"
    );
    assert_eq!(numbered.last().unwrap(), "1603: Command failed");
    assert_eq!(evidence.lines.iter().filter(|l| l.error).count(), 1);
    assert!(evidence.lines.len() < 30);
}

#[test]
fn a_dependency_hint_is_read_from_an_early_error() {
    let f = fixture();
    let machine = f.machine("one");
    let log = format!(
        "sh: 1: pnpm: not found\n{}",
        "later output of other steps\n".repeat(2000)
    );
    let job = run(&f, "s1").fail(&machine, &log);
    let help = view(&f, &job).failure_help.unwrap();
    assert_eq!(help.capability.as_deref(), Some("pnpm"));
    assert_eq!(help.machine, "one");
}

#[test]
fn only_failures_of_the_work_itself_are_searched() {
    let f = fixture();
    let machine = f.machine("one");
    let runs = run(&f, "s1");
    let passed = runs.end(&machine, "error: handled\n", Outcome::Succeeded);
    let once = Run {
        spec: JobSpec {
            max_attempts: 1,
            ..spec()
        },
        ..run(&f, "s1")
    };
    let interrupted = once.end(&machine, "error: cut short\n", lost());
    let queued = runs.submit();
    for job in [&passed, &interrupted, &queued] {
        assert!(!f.ledger.index_failure(job).unwrap());
        assert_eq!(view(&f, job).failure_errors, None);
        assert!(matches!(
            f.ledger.failure_evidence(job),
            Err(LedgerError::InvalidState(_))
        ));
    }
    assert!(f.ledger.unindexed_failures(10).unwrap().is_empty());

    let first = runs.end(&machine, "error: one\n", failed("test"));
    let second = runs.end(&machine, "error: two\n", failed("test"));
    assert_eq!(
        f.ledger.unindexed_failures(10).unwrap(),
        [second.clone(), first.clone()]
    );
    f.ledger.index_failure(&second).unwrap();
    assert_eq!(f.ledger.unindexed_failures(10).unwrap(), [first]);
}

#[test]
fn a_failed_job_exposes_error_lines_before_cleanup_is_verified() {
    let f = fixture();
    let machine = f.machine("builder");
    let job = run(&f, "s1").submit();
    let attempt = f.start(&job, &machine);
    print(
        &f,
        &attempt,
        "test",
        LogStream::Stderr,
        "error: build failed\n",
    );
    f.events(
        &attempt,
        1,
        vec![AttemptEvent::Preparing, exited(failed("test"))],
    );
    assert_eq!(view(&f, &job).phase, JobPhase::Cleaning);
    let evidence = f.ledger.failure_evidence(&job).unwrap();
    assert_eq!(evidence.step, "test");
    assert_eq!(evidence.numbered(), ["1: error: build failed"]);

    let unverified = ReleaseProof {
        workspace_removed: false,
        ..proof()
    };
    assert_eq!(
        f.ledger.record_release(&attempt, &unverified).unwrap(),
        ReleaseOutcome::Quarantined
    );
    assert_eq!(view(&f, &job).phase, JobPhase::Quarantined);
    assert_eq!(f.ledger.failure_evidence(&job).unwrap(), evidence);
    assert!(!f.ledger.index_failure(&job).unwrap());
    assert_eq!(f.held(&machine), vector(1000, 1));
}

#[test]
fn the_same_errors_are_recognised_across_runs_and_machines() {
    let f = fixture();
    let (one, two) = (f.machine("one"), f.machine("two"));
    let first = run(&f, "s1").fail(&one, "saves (12 ms)\nerror: disk 12 is full\n");
    assert_eq!(view(&f, &first).failure_history, None);

    // Another line number and duration, other source, another machine.
    let second = run(&f, "s2").fail(&two, "x\nerror: disk 9 is full\n");
    let history = view(&f, &second).failure_history.unwrap();
    assert_eq!(history.occurrences, 2);
    assert_eq!(history.previous.as_ref(), Some(&first));
    assert_eq!(history.machines, ["two", "one"]);
    assert!(!history.same_source && !history.passed_between);
    assert!(
        history.message.starts_with(&format!(
            "2nd run of `build` that failed with the same errors (previous: {first})."
        )) && history.message.contains("probably not the cause"),
        "{}",
        history.message
    );

    // Unchanged source is worth saying.
    let third = run(&f, "s2").fail(&two, "error: disk 9 is full\n");
    let history = view(&f, &third).failure_history.unwrap();
    assert_eq!(history.occurrences, 3);
    assert_eq!(history.first.as_ref(), Some(&first));
    assert!(history.same_source);
    assert!(history.message.starts_with("3rd run"));
    assert!(history.message.contains("exactly the same"));
    assert!(!history.message.contains("disk"), "never quotes output");

    // A new error among the old one makes it another failure. One of the
    // old errors alone does not.
    let more = run(&f, "s3").fail(&one, "error: disk 9 is full\nerror: no route\n");
    assert_eq!(view(&f, &more).failure_history, None);
    let fewer = run(&f, "s4").fail(&one, "error: no route\n");
    let history = view(&f, &fewer).failure_history.unwrap();
    assert_eq!(history.previous.as_ref(), Some(&more));

    // Other work with the same error is not compared.
    let other = Run {
        spec: JobSpec {
            recipe: "lint".into(),
            ..spec()
        },
        ..run(&f, "s4")
    };
    let other = other.fail(&one, "error: no route\n");
    assert_eq!(view(&f, &other).failure_history, None);
}

#[test]
fn a_pass_in_between_or_on_another_machine_is_mentioned() {
    let f = fixture();
    let (one, two) = (f.machine("one"), f.machine("two"));
    let log = "error: flaky\n";
    run(&f, "s1").fail(&one, log);
    run(&f, "s2").end(&two, "", Outcome::Succeeded);
    let again = run(&f, "s2").fail(&one, log);
    let history = view(&f, &again).failure_history.unwrap();
    assert!(history.passed_between);
    assert_eq!(history.passed_elsewhere.as_ref().unwrap().machine, "two");
    assert!(history.message.contains("The same source passed on two in"));
    assert!(!history.message.contains("not the cause"));

    // Old failures are forgotten.
    f.advance_secs(15 * 24 * 60 * 60);
    let later = run(&f, "s3").fail(&one, log);
    assert_eq!(view(&f, &later).failure_history, None);
}

#[test]
fn stopped_runs_are_compared_by_how_they_were_stopped() {
    let f = fixture();
    let one = f.machine("one");
    let slow = || Outcome::TimedOut {
        step: Some("test".into()),
    };
    let first = run(&f, "s1").end(&one, "a 1\n", slow());
    f.ledger.index_failure(&first).unwrap();
    let second = run(&f, "s1").end(&one, "error: b\n", slow());
    let history = view(&f, &second).failure_history.unwrap();
    assert!(
        history.message.contains("hung past the time limit"),
        "{}",
        history.message
    );
    assert!(!history.message.contains("unlikely to help"));
}

#[test]
fn commands_without_a_recipe_are_compared_by_what_they_run() {
    let f = fixture();
    let one = f.machine("one");
    let bare = |program: &str| {
        let mut spec = spec();
        spec.recipe = AD_HOC_RECIPE.into();
        spec.steps.truncate(1);
        spec.steps[0].name = "test".into();
        spec.steps[0].command = CommandSpec::Argv {
            argv: vec![program.into()],
        };
        Run {
            spec,
            ..run(&f, "s1")
        }
    };
    let first = bare("a").fail(&one, "error: x\n");
    let other = bare("b").fail(&one, "error: x\n");
    assert_eq!(view(&f, &other).failure_history, None);
    bare("b").end(&one, "", Outcome::Succeeded);
    let same = bare("a").fail(&one, "error: x\n");
    let history = view(&f, &same).failure_history.unwrap();
    assert_eq!(history.previous, Some(first));
    assert!(!history.passed_between, "another command passed");
    assert!(history.message.contains("this command"));
}

#[test]
fn a_submission_hears_about_repeated_failures_of_the_same_work() {
    let f = fixture();
    let one = f.machine("one");
    let two = f.machine("two");
    let warned = |source: &str| {
        let job = run(&f, source).submit();
        f.ledger.repeated_failure(&job).unwrap()
    };
    assert_eq!(warned("s1"), None);

    let log = "error: one\n";
    let first = run(&f, "s1").fail(&one, log);
    assert_eq!(warned("s2"), None, "one failure is no pattern");
    let same = warned("s1").expect("this source failed already");
    assert_eq!(same.code, WarningCode::RepeatedFailure);
    assert!(
        same.message.contains(first.as_str()) && same.message.contains("exactly this source"),
        "{}",
        same.line()
    );

    let second = run(&f, "s2").fail(&two, log);
    let pattern = warned("s3").expect("two failures alike");
    assert_eq!(pattern.jobs, [second.clone(), first]);
    assert!(
        pattern
            .message
            .contains("the last 2 runs of `build` each failed with the same errors"),
        "{}",
        pattern.message
    );
    assert!(pattern.line().contains("--errors"));

    // Another error, or a pass, ends the pattern.
    run(&f, "s4").fail(&one, "error: two\n");
    assert_eq!(warned("s5"), None);
    run(&f, "s5").fail(&one, "error: two\n");
    assert!(warned("s6").is_some());
    run(&f, "s6").end(&one, "", Outcome::Succeeded);
    assert_eq!(warned("s7"), None);
    // A source that also passed somewhere needs no warning.
    run(&f, "s5").end(&two, "", Outcome::Succeeded);
    assert_eq!(warned("s5"), None);

    // Editing the recipe definition (new recipe_digest) on the same component
    // source snapshot is not a duplicate of the failed recipe run.
    let mut updated_spec = spec();
    updated_spec.recipe_digest = bella_core::Digest::of_bytes(b"recipe-v2");
    let updated_job = Run {
        f: &f,
        spec: updated_spec,
        source: "s1",
    }
    .submit();
    assert_eq!(
        f.ledger.repeated_failure(&updated_job).unwrap(),
        None,
        "changing the recipe definition on the same component snapshot should not warn as unchanged source"
    );
}

#[test]
fn both_streams_and_very_long_output_are_read() {
    let f = fixture();
    let machine = f.machine("one");
    let mut spec = spec();
    spec.outputs.max_log_bytes = 64 << 20;
    let job = f.submit_spec("app", spec);
    let attempt = f.start(&job, &machine);
    let send = |stream, offset: u64, bytes: &[u8]| {
        f.ledger
            .append_log(&LogChunk {
                attempt: attempt.clone(),
                step: "test".into(),
                stream,
                offset,
                data_b64: base64(bytes),
                truncated: false,
            })
            .unwrap();
    };
    send(LogStream::Stdout, 0, b"error: ear");
    send(LogStream::Stderr, 0, b"error: other stream\n");
    send(LogStream::Stdout, 10, b"ly\n");
    let block = "quiet line of output\n".repeat(50_000);
    let mut offset = 13;
    for _ in 0..20 {
        send(LogStream::Stdout, offset, block.as_bytes());
        offset += block.len() as u64;
    }
    send(LogStream::Stdout, offset, b"error: late");
    f.finish(&attempt, failed("test"));

    let evidence = f.ledger.failure_evidence(&job).unwrap();
    assert!(evidence.unsearched_bytes >= 3 * block.len() as u64);
    let errors: Vec<&str> = evidence
        .lines
        .iter()
        .filter(|line| line.error)
        .map(|line| line.text.as_str())
        .collect();
    assert_eq!(
        errors,
        ["error: other stream", "error: early", "error: late"]
    );
    assert_eq!(evidence.summary.unwrap().errors, 3);
}
