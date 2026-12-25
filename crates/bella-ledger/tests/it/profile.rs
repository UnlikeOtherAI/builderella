//! What earlier runs of the same work show, and how long that is remembered.

use crate::common::*;
use bella_core::job::Outcome;

#[test]
fn a_remembered_profile_is_replaced_when_another_run_ends() {
    let f = fixture();
    let machine = f.enroll("box", 8, 32);
    f.snapshot("app", "app");
    let project = f.ledger.project_by_name("app").unwrap().id;
    let profile = || {
        f.ledger
            .execution_profile(&project, &spec(), platform())
            .unwrap()
    };
    let run = |outcome: Outcome| {
        let job = f.submit("app");
        let attempt = f.start(&job, &machine);
        f.finish(&attempt, outcome);
    };
    assert!(profile().timed_out_on.is_empty());

    run(Outcome::TimedOut { step: None });
    assert_eq!(profile().timed_out_on.get(&machine), Some(&1));
    assert_eq!(profile().timed_out_on.get(&machine), Some(&1));

    run(Outcome::Succeeded);
    assert!(profile().timed_out_on.is_empty());
    assert!(profile().passed_on.contains(&machine));

    // A timeout counts for three days, also if nothing runs meanwhile.
    run(Outcome::TimedOut { step: None });
    assert_eq!(profile().timed_out_on.get(&machine), Some(&1));
    f.advance_secs(4 * 24 * 60 * 60);
    assert!(profile().timed_out_on.is_empty());
}
