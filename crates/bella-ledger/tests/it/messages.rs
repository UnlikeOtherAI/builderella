//! Messages that would be sent about failures: who, when and how often.

use crate::common::{Fixture, base64, fixture, spec, vector};
use bella_core::SessionId;
use bella_core::api::{Audience, MessageRule, PlannedMessage, SessionInfo, SubmitJobRequest};
use bella_core::ids::{JobId, MachineId};
use bella_core::job::{JobSpec, Outcome};
use bella_core::protocol::{LogChunk, LogStream};

fn thread(name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId::derive(name.as_bytes()),
        label: None,
        agent: Some("mcp".into()),
        origin_machine: Some("mini".into()),
        thread_ref: Some(format!("t3:{name}")),
    }
}

fn run(
    f: &Fixture,
    who: Option<&str>,
    recipe: &str,
    source: &str,
    machine: &MachineId,
    error: Option<&str>,
) -> JobId {
    let request = SubmitJobRequest {
        snapshot_id: f.snapshot("app", source),
        session: who.map(thread),
        ..f.request(
            "app",
            JobSpec {
                recipe: recipe.into(),
                ..spec()
            },
        )
    };
    let job = f.ledger.submit_job(&f.dev, None, &request).unwrap().id;
    let attempt = f
        .try_offer(&job, machine, &vector(1000, 1))
        .unwrap()
        .attempt;
    f.accept(&attempt);
    f.ledger.commit_start(&attempt, f.ledger.epoch()).unwrap();
    let outcome = match error {
        None => Outcome::Succeeded,
        Some(error) => {
            f.ledger
                .append_log(&LogChunk {
                    attempt: attempt.clone(),
                    step: "test".into(),
                    stream: LogStream::Stdout,
                    offset: 0,
                    data_b64: base64(format!("error: {error}\n").as_bytes()),
                    truncated: false,
                })
                .unwrap();
            Outcome::Failed {
                step: Some("test".into()),
                exit_code: Some(1),
            }
        }
    };
    f.finish(&attempt, outcome);
    f.advance_secs(60);
    if error.is_some() {
        assert!(f.ledger.index_failure(&job).unwrap());
        f.ledger.plan_messages(&job).unwrap();
        assert_eq!(f.ledger.plan_messages(&job).unwrap(), 0, "each once");
    }
    job
}

fn recorded(f: &Fixture, rule: MessageRule) -> Vec<PlannedMessage> {
    f.ledger
        .planned_messages(100)
        .unwrap()
        .into_iter()
        .filter(|message| message.rule == rule)
        .collect()
}

fn reader(message: &PlannedMessage) -> &str {
    match &message.audience {
        Audience::Thread { thread_ref, .. } => thread_ref,
        Audience::Owner => "owner",
    }
}

#[test]
fn a_thread_hears_once_after_its_third_equal_failure() {
    let f = fixture();
    let one = f.machine("one");
    let fail = |source: &str| run(&f, Some("a"), "check", source, &one, Some("x is missing"));
    fail("1");
    fail("2");
    assert!(recorded(&f, MessageRule::RepeatedInThread).is_empty());
    let third = fail("3");
    fail("4");
    let messages = recorded(&f, MessageRule::RepeatedInThread);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].job_id, third);
    assert_eq!(reader(&messages[0]), "t3:a");
    assert!(
        messages[0]
            .text
            .starts_with("3 runs of `check` in this thread")
            && !messages[0].text.contains("missing"),
        "{}",
        messages[0].text
    );
}

#[test]
fn a_pass_or_an_unnamed_session_starts_no_message() {
    let f = fixture();
    let one = f.machine("one");
    run(&f, Some("a"), "check", "1", &one, Some("x"));
    run(&f, Some("a"), "check", "2", &one, Some("x"));
    run(&f, Some("a"), "check", "3", &one, None);
    run(&f, Some("a"), "check", "4", &one, Some("x"));
    for source in ["1", "2", "3", "4"] {
        run(&f, None, "lint", source, &one, Some("y"));
    }
    assert!(f.ledger.planned_messages(100).unwrap().is_empty());
}

#[test]
fn threads_that_still_fail_alike_hear_of_each_other() {
    let f = fixture();
    let one = f.machine("one");
    let first = run(&f, Some("a"), "check", "1", &one, Some("base is broken"));
    // This one has fixed it for itself.
    run(&f, Some("b"), "check", "2", &one, Some("base is broken"));
    run(&f, Some("b"), "check", "3", &one, None);
    let messages = recorded(&f, MessageRule::SharedFailure);
    assert_eq!(messages.len(), 1);
    assert_eq!(reader(&messages[0]), "t3:a");
    assert!(messages[0].text.contains(first.as_str()));

    let last = run(&f, Some("c"), "check", "4", &one, Some("base is broken"));
    assert_eq!(
        recorded(&f, MessageRule::SharedFailure).len(),
        1,
        "a was told, b passed"
    );
    let view = f.ledger.job(&last).unwrap();
    assert!(view.failure_history.unwrap().other_session.is_some());

    // After a day nobody is still working on it.
    f.advance_secs(25 * 60 * 60);
    run(&f, Some("d"), "check", "5", &one, Some("base is broken"));
    assert_eq!(recorded(&f, MessageRule::SharedFailure).len(), 1);
}

#[test]
fn the_owner_hears_about_a_machine_that_alone_fails_work() {
    let f = fixture();
    let (odd, good) = (f.machine("odd"), f.machine("good"));
    for (recipe, source) in [("a", "1"), ("b", "1"), ("c", "2")] {
        run(&f, None, recipe, source, &good, None);
        run(&f, None, recipe, source, &odd, Some("no such tool"));
        // Fails here too, so it says nothing about the machine.
        run(&f, None, "flaky", source, &odd, None);
        run(&f, None, "flaky", source, &good, None);
        run(&f, None, "flaky", source, &odd, Some("sometimes"));
    }
    let messages = recorded(&f, MessageRule::MachineSuspect);
    assert_eq!(messages.len(), 1);
    assert_eq!(reader(&messages[0]), "owner");
    assert!(
        messages[0].text.starts_with("odd failed 3 jobs"),
        "{}",
        messages[0].text
    );
}

#[test]
fn the_owner_hears_about_a_recipe_that_never_passed() {
    let f = fixture();
    let one = f.machine("one");
    run(&f, None, "good", "0", &one, None);
    for i in 0..7 {
        let source = i.to_string();
        run(
            &f,
            None,
            "new",
            &source,
            &one,
            Some(&format!("{}!", "z".repeat(i + 1))),
        );
        run(
            &f,
            None,
            "good",
            &source,
            &one,
            Some(&format!("{}?", "z".repeat(i + 1))),
        );
    }
    let messages = recorded(&f, MessageRule::NeverPassed);
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0]
            .text
            .starts_with("`new` of app has failed all 5 times"),
        "{}",
        messages[0].text
    );
}

#[test]
fn failures_found_late_lead_to_no_message() {
    let f = fixture();
    let one = f.machine("one");
    let job = run(&f, Some("a"), "check", "1", &one, Some("x"));
    f.advance_secs(2 * 60 * 60);
    assert_eq!(f.ledger.plan_messages(&job).unwrap(), 0);
}

#[test]
fn a_retried_submission_finds_its_job_from_a_restarted_session() {
    let f = fixture();
    let request = |who: &str| SubmitJobRequest {
        session: Some(thread(who)),
        ..f.request("app", spec())
    };
    let first = f
        .ledger
        .submit_job(&f.dev, Some("key-1"), &request("a"))
        .unwrap();
    let again = f
        .ledger
        .submit_job(&f.dev, Some("key-1"), &request("b"))
        .unwrap();
    assert_eq!(first.id, again.id);
    assert_eq!(again.session, Some(thread("a")));
}
