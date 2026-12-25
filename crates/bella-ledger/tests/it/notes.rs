//! Which failures a model is asked about, and how its notes are kept and
//! compared.

use crate::common::{Fixture, base64, fixture, spec, vector};
use bella_core::SessionId;
use bella_core::api::{
    FailureClass, FailureNote, NoteRequest, NoteVerdict, SessionInfo, SubmitJobRequest,
};
use bella_core::ids::{JobId, MachineId};
use bella_core::job::{JobSpec, Outcome};
use bella_core::protocol::{LogChunk, LogStream};
use bella_ledger::LedgerError;

fn run(
    f: &Fixture,
    who: Option<&str>,
    source: &str,
    machine: &MachineId,
    printed: &str,
    outcome: Outcome,
) -> JobId {
    let request = SubmitJobRequest {
        snapshot_id: f.snapshot("app", source),
        session: who.map(|name| SessionInfo {
            id: SessionId::derive(name.as_bytes()),
            label: None,
            agent: None,
            origin_machine: None,
            thread_ref: None,
        }),
        ..f.request(
            "app",
            JobSpec {
                recipe: "check".into(),
                source_lan_only: true,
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
    if !printed.is_empty() {
        f.ledger
            .append_log(&LogChunk {
                attempt: attempt.clone(),
                step: "test".into(),
                stream: LogStream::Stdout,
                offset: 0,
                data_b64: base64(printed.as_bytes()),
                truncated: false,
            })
            .unwrap();
    }
    f.finish(&attempt, outcome);
    f.advance_secs(60);
    f.ledger.index_failure(&job).unwrap();
    job
}

fn failed() -> Outcome {
    Outcome::Failed {
        step: Some("test".into()),
        exit_code: Some(1),
    }
}

fn note(model: &str, cause: &str) -> NoteRequest {
    NoteRequest {
        model: model.into(),
        class: FailureClass::Test,
        cause: cause.into(),
        lines: vec![1],
        others: 0,
        elapsed_ms: Some(1500),
    }
}

fn wanted(f: &Fixture, model: &str) -> Vec<JobId> {
    f.ledger
        .wanted_notes(model)
        .unwrap()
        .into_iter()
        .map(|wanted| wanted.job_id)
        .collect()
}

fn only(f: &Fixture) -> FailureNote {
    let mut notes = f.ledger.notes(10).unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    notes.remove(0)
}

#[test]
fn each_failure_is_asked_about_once_per_model() {
    let f = fixture();
    let one = f.machine("one");
    let first = run(&f, None, "1", &one, "error: a.ts broke\n", failed());
    // The same errors again, a run that was stopped, and one that passed.
    run(&f, None, "2", &one, "error: a.ts broke\n", failed());
    run(
        &f,
        None,
        "3",
        &one,
        "error: b.ts broke\n",
        Outcome::TimedOut {
            step: Some("test".into()),
        },
    );
    run(
        &f,
        None,
        "4",
        &one,
        "error: c.ts broke\n",
        Outcome::Succeeded,
    );
    let other = run(&f, None, "5", &one, "error: d.ts broke\n", failed());

    assert_eq!(wanted(&f, "small"), [other.clone(), first.clone()]);
    assert!(f.ledger.wanted_notes("small").unwrap()[0].lan_only);
    f.ledger
        .add_note(&f.dev, &first, &note("small", "a.ts broke"))
        .unwrap();
    f.ledger
        .add_note(&f.dev, &first, &note("small", "a.ts broke, said twice"))
        .unwrap();
    assert_eq!(only(&f).cause, "a.ts broke");
    assert_eq!(wanted(&f, "large"), [other.clone(), first]);
    let left = [other];
    assert_eq!(wanted(&f, "small"), left);

    // Later repeats of an explained failure are explained too.
    run(&f, None, "6", &one, "error: a.ts broke\n", failed());
    assert_eq!(wanted(&f, "small"), left);
    f.advance_secs(25 * 60 * 60);
    assert!(wanted(&f, "large").is_empty());
}

/// A model leaves alone what it may not read, so that must not fill its list.
#[test]
fn many_open_failures_do_not_hide_an_older_one() {
    let f = fixture();
    let one = f.machine("one");
    let mut failures: Vec<JobId> = ('a'..='l')
        .map(|name| {
            let printed = format!("error: {name}.ts broke\n");
            run(&f, None, &printed, &one, &printed, failed())
        })
        .collect();
    failures.reverse();
    assert_eq!(wanted(&f, "small"), failures);
}

#[test]
fn a_note_the_output_does_not_support_is_refused() {
    let f = fixture();
    let one = f.machine("one");
    let job = run(&f, None, "1", &one, "error: a.ts broke\n", failed());
    let passed = run(&f, None, "2", &one, "", Outcome::Succeeded);
    let refused = f
        .ledger
        .add_note(&f.dev, &job, &note("small", "b.ts broke"))
        .unwrap_err();
    assert!(matches!(&refused, LedgerError::Invalid(why) if why.contains("`b.ts`")));
    let refused = f
        .ledger
        .add_note(&f.dev, &passed, &note("small", "a.ts broke"))
        .unwrap_err();
    assert!(matches!(refused, LedgerError::InvalidState(_)));
    assert!(f.ledger.notes(10).unwrap().is_empty());

    let silent = NoteRequest {
        class: FailureClass::NoAnswer,
        lines: vec![99],
        ..note("small", "ignored https://example.com")
    };
    f.ledger.add_note(&f.dev, &job, &silent).unwrap();
    let kept = only(&f);
    assert_eq!((kept.cause.as_str(), kept.lines.len()), ("", 0));
    assert!(wanted(&f, "small").is_empty());
    // No job says anything about it.
    let view = serde_json::to_string(&f.ledger.job(&job).unwrap()).unwrap();
    assert!(!view.contains("no_answer"), "{view}");
}

#[test]
fn the_closest_pass_of_the_same_thread_is_the_fix() {
    let f = fixture();
    let one = f.machine("one");
    let error = "error: a.ts broke\n";
    let job = run(&f, Some("mine"), "1", &one, error, failed());
    f.ledger
        .add_note(&f.dev, &job, &note("small", "a.ts broke"))
        .unwrap();
    assert!(f.ledger.notes_to_compare().unwrap().is_empty());
    assert_eq!(f.ledger.live_digests().unwrap().compared_manifests.len(), 1);

    run(&f, Some("other"), "2", &one, "", Outcome::Succeeded);
    let far = run(&f, Some("mine"), "3", &one, "", Outcome::Succeeded);
    let near = run(&f, None, "4", &one, "", Outcome::Succeeded);
    let due = f.ledger.notes_to_compare().unwrap();
    assert_eq!(due.len(), 2);
    assert_eq!(due[0].names, ["a.ts"]);
    let named = vec!["a.ts".to_string()];
    let result = (NoteVerdict::NamedOtherFiles, 9, Vec::new());
    f.ledger.record_comparison(&due[0], Some(result)).unwrap();
    assert_eq!(only(&f).fix.unwrap().job_id, far);
    let result = (NoteVerdict::NamedTheFix, 2, named.clone());
    f.ledger.record_comparison(&due[1], Some(result)).unwrap();
    assert!(f.ledger.notes_to_compare().unwrap().is_empty());

    // A pass further away changes nothing, nor does one that cannot be read.
    run(&f, Some("mine"), "5", &one, "", Outcome::Succeeded);
    run(&f, Some("mine"), "6", &one, "", Outcome::Succeeded);
    let due = f.ledger.notes_to_compare().unwrap();
    let result = (NoteVerdict::NamedOtherFiles, 3, Vec::new());
    f.ledger.record_comparison(&due[0], Some(result)).unwrap();
    f.ledger.record_comparison(&due[1], None).unwrap();
    let fix = only(&f).fix.unwrap();
    assert_eq!((fix.job_id, fix.changed, fix.named), (near, 2, named));

    f.advance_secs(3 * 24 * 60 * 60);
    run(&f, Some("mine"), "7", &one, "", Outcome::Succeeded);
    assert!(f.ledger.notes_to_compare().unwrap().is_empty());
    let kept = f.ledger.live_digests().unwrap().compared_manifests;
    assert!(kept.is_empty());
}
