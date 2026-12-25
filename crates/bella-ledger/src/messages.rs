//! Messages the controller would send about failures, recorded instead of
//! sent. The rules are deliberately few: each names something its reader
//! cannot learn from the result of their own job.

use crate::db::{Ctx, all_rows, count, enumeration, exec, id, json, ms, text, time, to_json, uint};
use crate::failures::{self, Alike, Match, Work};
use crate::{Ledger, Result, jobs};
use bella_core::api::{Audience, JobView, MessageRule, PlannedMessage, SessionInfo};
use bella_core::ids::{Digest, JobId};
use bella_core::job::Outcome;
use rusqlite::params;
use std::time::Duration;

/// A failure older than this leads to no message; it was found by the
/// indexing of an earlier controller's jobs.
const FRESH: Duration = Duration::from_secs(60 * 60);
/// A thread that hit the errors longer ago has moved on.
const CONCERNS: Duration = Duration::from_secs(24 * 60 * 60);
/// Equal failures in one thread before it is told to stop and look.
const REPEATS: usize = 3;
/// Failures on one machine of source that passes elsewhere, within
/// [`SUSPICION`].
const SUSPECT_FAILURES: usize = 3;
const SUSPICION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Failures without a single pass before a recipe is reported.
const NEVER_PASSED: u64 = 5;
/// Recorded messages that are kept.
const KEPT: i64 = 1_000;

struct Draft {
    key: String,
    rule: MessageRule,
    audience: Audience,
    text: String,
}

/// Recipe names come from the repository or from an agent. One that is not
/// plainly a name is left out of a message meant for another agent.
fn noun(work: &Work) -> String {
    let plain = work.steps.is_none()
        && work.recipe.len() <= 64
        && work
            .recipe
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'));
    if plain { work.noun() } else { "a job".into() }
}

fn thread(session: Option<&SessionInfo>) -> Option<(&SessionInfo, Audience)> {
    let session = session?;
    let thread_ref = session.thread_ref.clone()?;
    Some((
        session,
        Audience::Thread {
            thread_ref,
            origin_machine: session.origin_machine.clone(),
        },
    ))
}

/// When a session's own run of the work last succeeded, as an event
/// sequence.
fn last_pass(c: &Ctx<'_>, job: &JobView, work: &Work, session: &SessionInfo) -> Result<u64> {
    count(
        c.conn,
        "SELECT COALESCE(MAX(finished_seq), 0) FROM jobs
         WHERE project_id = ?1 AND recipe = ?2 AND phase = 'finished' AND session_id = ?3
           AND outcome = ?4 AND (?5 IS NULL OR json_extract(spec, '$.steps') = ?5)",
        params![
            job.project_id.as_str(),
            work.recipe,
            session.id.as_str(),
            to_json(&Outcome::Succeeded)?,
            work.steps
        ],
    )
}

fn repeated_in_thread(
    c: &Ctx<'_>,
    job: &JobView,
    work: &Work,
    signatures: &[String],
    earlier: &[Match],
) -> Result<Option<Draft>> {
    let Some((session, audience)) = thread(job.session.as_ref()) else {
        return Ok(None);
    };
    let since = last_pass(c, job, work, session)?;
    let own: Vec<&Match> = earlier
        .iter()
        .filter(|m| m.finished_seq > since)
        .filter(|m| m.session.as_ref().is_some_and(|s| s.id == session.id))
        .collect();
    let (Some(first), true) = (own.last(), own.len() + 1 >= REPEATS) else {
        return Ok(None);
    };
    let mut text = format!(
        "{} runs of {} in this thread each {} (first {}, newest {}).",
        own.len() + 1,
        noun(work),
        Alike::of(signatures).words(),
        first.job,
        job.id
    );
    match failures::passed_elsewhere(c, job, work)? {
        Some(passed) => text.push_str(&format!(
            " The same source passed on {} in {}, so look at the machine or at a test that \
             does not always pass.",
            passed.machine, passed.job_id
        )),
        None if Alike::of(signatures) == Alike::Errors => text.push_str(
            " Before running it again, read the errors (read_logs with errors: true) and check \
             that your change reaches the code they name.",
        ),
        None => text.push_str(" Running it once more is unlikely to end differently."),
    }
    Ok(Some(Draft {
        key: format!(
            "repeated:{}:{}:{}",
            session.id,
            work.key,
            digest(signatures)
        ),
        rule: MessageRule::RepeatedInThread,
        audience,
        text,
    }))
}

/// Tell every other thread that is still failing with these errors.
fn shared_failure(
    c: &Ctx<'_>,
    job: &JobView,
    work: &Work,
    signatures: &[String],
    earlier: &[Match],
) -> Result<Vec<Draft>> {
    // Threads that all wait for the same slow step have nothing to share.
    if Alike::of(signatures) != Alike::Errors {
        return Ok(Vec::new());
    }
    let mut drafts: Vec<Draft> = Vec::new();
    let mut seen = Vec::new();
    for other in earlier {
        if !failures::is_other_session(other.session.as_ref(), job.session.as_ref())
            || c.now.since(other.finished_at) > CONCERNS
        {
            continue;
        }
        let Some((session, audience)) = thread(other.session.as_ref()) else {
            continue;
        };
        if seen.contains(&session.id) {
            continue;
        }
        seen.push(session.id.clone());
        if last_pass(c, job, work, session)? > other.finished_seq {
            continue;
        }
        drafts.push(Draft {
            key: format!("shared:{}:{}:{}", session.id, work.key, digest(signatures)),
            rule: MessageRule::SharedFailure,
            audience,
            text: format!(
                "Another thread's run of {} just failed with the same errors as yours ({}; \
                 yours was {}). The cause may be something you share, such as the base branch \
                 or a service. Check whether it is already being fixed before you fix it.",
                noun(work),
                job.id,
                other.job
            ),
        });
    }
    Ok(drafts)
}

fn machine_suspect(c: &Ctx<'_>, job: &JobView) -> Result<Option<Draft>> {
    let Some(attempt) = job.current_attempt() else {
        return Ok(None);
    };
    let since = ms(c.now).saturating_sub(i64::try_from(SUSPICION.as_millis()).unwrap_or(i64::MAX));
    // Work that both passes and fails on this machine with one source is
    // unreliable by itself.
    let jobs: Vec<(JobId, String)> = all_rows(
        c.conn,
        "WITH failed AS (
             SELECT f.job_id, f.project_id, f.work_key, f.snapshot_id, f.machine_id,
                    f.finished_seq, o.recipe,
                    CASE WHEN f.work_key = o.recipe THEN NULL
                         ELSE json_extract(o.spec, '$.steps') END AS steps
             FROM job_failures f JOIN jobs o ON o.id = f.job_id
             WHERE f.machine_id = ?1 AND f.finished_at >= ?2),
         passes AS (
             SELECT f.job_id, a.machine_id = f.machine_id AS here
             FROM failed f JOIN jobs j ON j.project_id = f.project_id AND j.recipe = f.recipe
                  AND j.phase = 'finished' AND j.snapshot_id = f.snapshot_id AND j.outcome = ?3
                  AND (f.steps IS NULL OR json_extract(j.spec, '$.steps') = f.steps)
             JOIN attempts a ON a.job_id = j.id AND a.generation = j.generation)
         SELECT job_id, work_key || ':' || snapshot_id FROM failed
         WHERE job_id IN (SELECT job_id FROM passes GROUP BY job_id HAVING MAX(here) = 0)
         ORDER BY finished_seq DESC",
        params![
            attempt.machine_id.as_str(),
            since,
            to_json(&Outcome::Succeeded)?
        ],
        |row| Ok((id(row, 0)?, text(row, 1)?)),
    )?;
    let mut works = Vec::new();
    let mut named = Vec::new();
    for (failed, work) in jobs {
        if !works.contains(&work) {
            works.push(work);
            named.push(failed.to_string());
        }
    }
    if named.len() < SUSPECT_FAILURES {
        return Ok(None);
    }
    let total = named.len();
    named.truncate(5);
    Ok(Some(Draft {
        key: format!(
            "machine:{}:{}",
            attempt.machine_id,
            c.now.0 / u64::try_from(SUSPICION.as_millis()).unwrap_or(u64::MAX)
        ),
        rule: MessageRule::MachineSuspect,
        audience: Audience::Owner,
        text: format!(
            "{} failed {total} jobs in the last 7 days whose exact source passed on another \
             machine: {}. Its tools or settings probably differ.",
            attempt.machine_name,
            named.join(", ")
        ),
    }))
}

fn never_passed(c: &Ctx<'_>, job: &JobView, work: &Work) -> Result<Option<Draft>> {
    if work.steps.is_some() {
        return Ok(None);
    }
    let failures = count(
        c.conn,
        "SELECT COUNT(*) FROM job_failures WHERE project_id = ?1 AND work_key = ?2",
        params![job.project_id.as_str(), work.key],
    )?;
    if failures < NEVER_PASSED {
        return Ok(None);
    }
    let passes = count(
        c.conn,
        "SELECT COUNT(*) FROM jobs WHERE project_id = ?1 AND recipe = ?2
         AND phase = 'finished' AND outcome = ?3",
        params![
            job.project_id.as_str(),
            work.recipe,
            to_json(&Outcome::Succeeded)?
        ],
    )?;
    if passes > 0 {
        return Ok(None);
    }
    Ok(Some(Draft {
        key: format!("never:{}:{}", job.project_id, work.key),
        rule: MessageRule::NeverPassed,
        audience: Audience::Owner,
        text: format!(
            "{} of {} has failed all {failures} times it ran (newest {}). The recipe itself may \
             be wrong for this fleet.",
            work.noun(),
            job.project_name,
            job.id
        ),
    }))
}

fn digest(signatures: &[String]) -> Digest {
    let mut sorted: Vec<&str> = signatures.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    Digest::of_bytes(sorted.join("\n").as_bytes())
}

impl Ledger {
    /// Record what the controller would tell other threads and the owner
    /// about a job whose failure was just indexed. Returns how many
    /// messages are new.
    pub fn plan_messages(&self, job: &JobId) -> Result<u32> {
        self.write(|c| {
            let view = jobs::view(c, job, true)?;
            let (Some(spec), Some(found)) = (&view.spec, failures::stored(c, job)?) else {
                return Ok(0);
            };
            let finished = view.current_attempt().and_then(|a| a.released_at);
            if !failures::failed(&view) || finished.is_none_or(|at| c.now.since(at) > FRESH) {
                return Ok(0);
            }
            let Some(this) = failures::finished_seq(c, job)? else {
                return Ok(0);
            };
            let work = Work::of(spec)?;
            let earlier = failures::matches(
                c,
                view.project_id.as_str(),
                &work,
                &found.signatures,
                this,
                failures::oldest_compared(c),
            )?;
            let mut drafts = shared_failure(c, &view, &work, &found.signatures, &earlier)?;
            drafts.extend(repeated_in_thread(
                c,
                &view,
                &work,
                &found.signatures,
                &earlier,
            )?);
            drafts.extend(machine_suspect(c, &view)?);
            drafts.extend(never_passed(c, &view, &work)?);
            let mut recorded = 0;
            for draft in drafts {
                recorded += exec(
                    c.conn,
                    "INSERT INTO planned_messages
                         (dedupe_key, at, rule, audience, project_id, job_id, text)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (dedupe_key) DO NOTHING",
                    params![
                        draft.key,
                        ms(c.now),
                        crate::db::enum_text(&draft.rule)?,
                        to_json(&draft.audience)?,
                        view.project_id.as_str(),
                        job.as_str(),
                        draft.text
                    ],
                )?;
            }
            if recorded > 0 {
                exec(
                    c.conn,
                    "DELETE FROM planned_messages WHERE id <=
                         (SELECT MAX(id) FROM planned_messages) - ?1",
                    params![KEPT],
                )?;
            }
            Ok(u32::try_from(recorded).unwrap_or(u32::MAX))
        })
    }

    /// Recorded messages, newest first.
    pub fn planned_messages(&self, limit: u32) -> Result<Vec<PlannedMessage>> {
        self.read(|c| {
            all_rows(
                c.conn,
                "SELECT m.id, m.at, m.rule, m.audience, p.name, m.job_id, m.text
                 FROM planned_messages m JOIN projects p ON p.id = m.project_id
                 ORDER BY m.id DESC LIMIT ?1",
                params![limit],
                |row| {
                    Ok(PlannedMessage {
                        id: uint(row, 0)?,
                        at: time(row, 1)?,
                        rule: enumeration(row, 2)?,
                        audience: json(row, 3)?,
                        project_name: text(row, 4)?,
                        job_id: id(row, 5)?,
                        text: text(row, 6)?,
                    })
                },
            )
        })
    }
}
