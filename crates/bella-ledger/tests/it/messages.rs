//! What the owner of the fleet is told about its machines and recipes.

use crate::common::{Fixture, base64, fixture, spec, vector};
use bella_core::SessionId;
use bella_core::api::{Audience, MessageRule, Notice, NoticeState, SessionInfo, SubmitJobRequest};
use bella_core::ids::{JobId, MachineId};
use bella_core::job::{JobSpec, Outcome};
use bella_core::protocol::{LogChunk, LogStream};

pub fn thread(name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId::derive(name.as_bytes()),
        label: None,
        agent: Some("mcp".into()),
        origin_machine: Some("mini".into()),
        thread_ref: Some(format!("t3:{name}")),
    }
}

/// Submit as thread `who`, run on `machine` and end with `error` in the log,
/// or pass. A minute goes by.
pub fn run(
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
        f.ledger.note_for_owner(&job).unwrap();
        assert_eq!(f.ledger.note_for_owner(&job).unwrap(), 0, "each once");
    }
    job
}

fn recorded(f: &Fixture, rule: MessageRule) -> Vec<Notice> {
    let notices: Vec<Notice> = f
        .ledger
        .notices(100)
        .unwrap()
        .into_iter()
        .filter(|notice| notice.rule == rule)
        .collect();
    for notice in &notices {
        assert_eq!(notice.audience, Audience::Owner);
        assert_eq!(notice.state, NoticeState::Recorded);
    }
    notices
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
fn failures_found_late_are_not_noted() {
    let f = fixture();
    let one = f.machine("one");
    let mut last = None;
    for i in 0..5 {
        let error = "z".repeat(i + 1);
        last = Some(run(&f, None, "new", "1", &one, Some(&error)));
    }
    assert_eq!(recorded(&f, MessageRule::NeverPassed).len(), 1);
    f.advance_secs(2 * 60 * 60);
    assert_eq!(f.ledger.note_for_owner(&last.unwrap()).unwrap(), 0);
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
