//! What whoever looks after the fleet should know about its failures, and
//! the list of everything that was noted for them or for a thread.

use crate::db::{
    Ctx, all_rows, count, enumeration, exec, id, json, ms, opt_text, opt_time, text, time, to_json,
    uint,
};
use crate::failures::{self, Work};
use crate::{Ledger, Result, jobs};
use bella_core::api::{Audience, JobView, MessageRule, Notice};
use bella_core::ids::JobId;
use bella_core::job::Outcome;
use rusqlite::params;
use std::time::Duration;

/// A failure older than this leads to no notice; it was found by the
/// indexing of an earlier controller's jobs.
const FRESH: Duration = Duration::from_secs(60 * 60);
/// Failures on one machine of source that passes elsewhere, within
/// [`SUSPICION`].
const SUSPECT_FAILURES: usize = 3;
const SUSPICION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Failures without a single pass before a recipe is reported.
const NEVER_PASSED: u64 = 5;
/// Notices that are kept.
const KEPT: i64 = 1_000;

struct Draft {
    key: String,
    rule: MessageRule,
    text: String,
}

/// Failures of machine ?1 since ?2 whose exact source had outcome ?3 on other
/// machines only. Runs after every failed job, so it has to stay on the
/// indexes of migration 0011.
const PASSED_ELSEWHERE: &str = "WITH failed AS (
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
     ORDER BY finished_seq DESC";

fn machine_suspect(c: &Ctx<'_>, job: &JobView) -> Result<Option<Draft>> {
    let Some(attempt) = job.current_attempt() else {
        return Ok(None);
    };
    let since = ms(c.now).saturating_sub(i64::try_from(SUSPICION.as_millis()).unwrap_or(i64::MAX));
    // Work that both passes and fails on this machine with one source is
    // unreliable by itself.
    let jobs: Vec<(JobId, String)> = all_rows(
        c.conn,
        PASSED_ELSEWHERE,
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
        text: format!(
            "{} of {} has failed all {failures} times it ran (newest {}). The recipe itself may \
             be wrong for this fleet.",
            work.noun(),
            job.project_name,
            job.id
        ),
    }))
}

pub(crate) fn prune(c: &Ctx<'_>) -> Result<()> {
    exec(
        c.conn,
        "DELETE FROM notices WHERE id <= (SELECT MAX(id) FROM notices) - ?1",
        params![KEPT],
    )?;
    Ok(())
}

impl Ledger {
    /// Note for the owner what a job whose failure was just indexed says
    /// about its machine or its recipe. Returns how many notices are new.
    pub fn note_for_owner(&self, job: &JobId) -> Result<u32> {
        // Comparing with earlier failures takes long enough to be in the way
        // of everything else that wants to write.
        let (project, drafts) = self.read(|c| {
            let view = jobs::view(c, job, true)?;
            let finished = view.current_attempt().and_then(|a| a.released_at);
            let mut drafts = Vec::new();
            if let Some(spec) = &view.spec
                && failures::failed(&view)
                && finished.is_some_and(|at| c.now.since(at) <= FRESH)
            {
                drafts.extend(machine_suspect(c, &view)?);
                drafts.extend(never_passed(c, &view, &Work::of(spec)?)?);
            }
            Ok((view.project_id, drafts))
        })?;
        if drafts.is_empty() {
            return Ok(0);
        }
        self.write(|c| {
            let mut recorded = 0;
            for draft in drafts {
                recorded += exec(
                    c.conn,
                    "INSERT INTO notices
                         (dedupe_key, at, rule, audience, project_id, job_id, text, state)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'recorded')
                     ON CONFLICT (dedupe_key) DO NOTHING",
                    params![
                        draft.key,
                        ms(c.now),
                        crate::db::enum_text(&draft.rule)?,
                        to_json(&Audience::Owner)?,
                        project.as_str(),
                        job.as_str(),
                        draft.text
                    ],
                )?;
            }
            prune(c)?;
            Ok(u32::try_from(recorded).unwrap_or(u32::MAX))
        })
    }

    /// Notices for threads and for the owner, newest first.
    pub fn notices(&self, limit: u32) -> Result<Vec<Notice>> {
        self.read(|c| {
            all_rows(
                c.conn,
                "SELECT n.id, n.at, n.rule, n.audience, p.name, n.job_id, n.text, n.state,
                        n.detail, n.sent_at
                 FROM notices n JOIN projects p ON p.id = n.project_id
                 ORDER BY n.id DESC LIMIT ?1",
                params![limit],
                |row| {
                    Ok(Notice {
                        id: uint(row, 0)?,
                        at: time(row, 1)?,
                        rule: enumeration(row, 2)?,
                        audience: json(row, 3)?,
                        project_name: text(row, 4)?,
                        job_id: id(row, 5)?,
                        text: text(row, 6)?,
                        state: enumeration(row, 7)?,
                        detail: opt_text(row, 8)?,
                        sent_at: opt_time(row, 9)?,
                    })
                },
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::PASSED_ELSEWHERE;
    use crate::schema::{LEDGER, MIGRATIONS, migrate};
    use rusqlite::{Connection, params};

    /// It once read every finished job of the fleet and kept the ledger busy
    /// for 20 seconds.
    #[test]
    fn looking_for_passes_elsewhere_starts_from_the_failures_of_the_machine() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn, LEDGER, MIGRATIONS).unwrap();
        let mut plan = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {PASSED_ELSEWHERE}"))
            .unwrap();
        let steps: Vec<String> = plan
            .query_map(params!["machine", 0, "\"succeeded\""], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let of = |alias: &str| {
            let found: Vec<&String> = steps
                .iter()
                .filter(|s| s.split(' ').nth(1) == Some(alias))
                .collect();
            assert!(!found.is_empty(), "{alias} in {steps:?}");
            found
        };
        for step in of("f") {
            assert!(step.contains("job_failures_by_machine"), "{steps:?}");
        }
        for step in of("j") {
            assert!(step.contains("jobs_finished_by_source"), "{steps:?}");
        }
    }
}
