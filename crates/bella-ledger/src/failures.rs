//! What a failed job's output says, and which earlier runs failed alike.
//!
//! The output is searched once, when the job finishes, and the result kept
//! as positions, hashes and fixed text. Only [`Ledger::failure_evidence`]
//! returns words the build printed.

use crate::db::{
    Ctx, all_rows, count, exec, id, int, ms, opt_json, opt_row, opt_text, text, time, to_json, uint,
};
use crate::evidence::{self, Evidence, Line};
use crate::work::Work;
use crate::{Ledger, LedgerError, Result, jobs, logs};
use bella_core::api::{
    ErrorSummary, EvidenceLine, FailureEvidence, FailureHelp, FailureHistory, JobView,
    PassedElsewhere, SessionInfo, Warning, WarningCode, WarningScope,
};
use bella_core::ids::{JobId, SnapshotId};
use bella_core::job::{CommandSpec, JobPhase, Outcome};
use bella_core::protocol::LogStream;
use bella_core::{Digest, UnixMillis};
use rusqlite::params;
use std::time::Duration;

/// Runs further apart than this are not compared.
const MEMORY: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Matching earlier runs that are counted.
const MAX_MATCHES: i64 = 100;
/// The end of the output that dependency hints are read from.
const HELP_TAIL_BYTES: usize = 8 * 1024;
/// Errors before that end which are read for hints too.
const HELP_ERRORS: usize = 3;

/// Signatures of runs that were stopped. Every other one is a digest.
const TIMED_OUT: &str = "timed out:";
const EXHAUSTED: &str = "resources exhausted";

/// How runs that share `signatures` ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alike {
    Errors,
    TimedOut,
    Exhausted,
}

impl Alike {
    pub fn of(signatures: &[String]) -> Self {
        match signatures.first() {
            Some(s) if s.starts_with(TIMED_OUT) => Self::TimedOut,
            Some(s) if s == EXHAUSTED => Self::Exhausted,
            _ => Self::Errors,
        }
    }

    pub fn words(self) -> &'static str {
        match self {
            Self::Errors => "failed with the same errors",
            Self::TimedOut => "hung past the time limit in the same step",
            Self::Exhausted => "ran out of memory",
        }
    }
}

struct Searched {
    step: String,
    lines: Vec<Line>,
    unsearched: u64,
    evidence: Evidence,
}

impl Searched {
    fn summary(&self) -> Option<ErrorSummary> {
        let first = self.evidence.first?;
        Some(ErrorSummary {
            step: self.step.clone(),
            errors: u32::try_from(self.evidence.errors.len()).unwrap_or(u32::MAX),
            first_line: first as u64 + 1,
            first_cursor: self.lines[first].cursor_string(),
        })
    }
}

/// What is kept about one failed job.
pub(crate) struct Findings {
    step: Option<String>,
    errors: Option<ErrorSummary>,
    help: Option<FailureHelp>,
    pub signatures: Vec<String>,
}

/// Finished failures eligible for the history index and failure notices.
pub(crate) fn failed(job: &JobView) -> bool {
    job.phase == JobPhase::Finished && has_failed_outcome(job)
}

fn has_failed_outcome(job: &JobView) -> bool {
    matches!(
        job.outcome,
        Some(Outcome::Failed { .. } | Outcome::TimedOut { .. } | Outcome::ResourceExhausted { .. })
    )
}

fn search(c: &Ctx<'_>, job: &JobView) -> Result<Option<Searched>> {
    let Some(attempt) = job.current_attempt() else {
        return Ok(None);
    };
    let named = match &job.outcome {
        Some(Outcome::Failed { step, .. } | Outcome::TimedOut { step }) => step.clone(),
        _ => None,
    };
    let step = match named {
        Some(step) => Some(step),
        None => logs::last_step(c, &job.id, attempt.id.as_str())?,
    };
    let Some(step) = step else { return Ok(None) };
    let (lines, unsearched) = logs::step_lines(c, &job.id, attempt.id.as_str(), &step)?;
    let evidence = evidence::search(&lines);
    Ok(Some(Searched {
        step,
        lines,
        unsearched,
        evidence,
    }))
}

fn examine(c: &Ctx<'_>, job: &JobView) -> Result<Findings> {
    let searched = search(c, job)?;
    let step = searched.as_ref().map(|found| found.step.clone());
    let named = step.as_deref().unwrap_or("");
    // A run that was stopped did not get to say what is wrong with it.
    let signatures = match &job.outcome {
        Some(Outcome::TimedOut { .. }) => vec![format!("{TIMED_OUT}{named}")],
        Some(Outcome::ResourceExhausted { .. }) => vec![EXHAUSTED.to_string()],
        _ => searched
            .as_ref()
            .map(|found| found.evidence.signatures.clone())
            .unwrap_or_default(),
    };
    Ok(Findings {
        errors: searched.as_ref().and_then(Searched::summary),
        help: searched.as_ref().and_then(|found| help(job, found)),
        step,
        signatures,
    })
}

/// A hint about a missing dependency, from the first errors and the end of
/// the failed step's output.
fn help(job: &JobView, found: &Searched) -> Option<FailureHelp> {
    let Outcome::Failed { exit_code, .. } = job.outcome.as_ref()? else {
        return None;
    };
    let attempt = job.current_attempt()?;
    let mut room = HELP_TAIL_BYTES;
    let tail = found
        .lines
        .iter()
        .rev()
        .take_while(|line| {
            let fits = line.text.len() < room;
            room = room.saturating_sub(line.text.len() + 1);
            fits
        })
        .count();
    let tail = found.lines.len() - tail;
    let early = found.evidence.errors.iter().take(HELP_ERRORS);
    let (mut system, mut child) = (String::new(), String::new());
    for index in early
        .copied()
        .filter(|index| *index < tail)
        .chain(tail..found.lines.len())
    {
        let line = &found.lines[index];
        let text = match line.stream {
            LogStream::System => &mut system,
            LogStream::Stdout | LogStream::Stderr => &mut child,
        };
        text.push_str(&line.text);
        text.push('\n');
    }
    let command = &job
        .spec
        .as_ref()?
        .steps
        .iter()
        .find(|step| step.name == found.step)?
        .command;
    let program = match command {
        CommandSpec::Argv { argv } => argv.first().map(String::as_str),
        CommandSpec::Shell { .. } => None,
    };
    let (kind, capability, message) =
        crate::diagnosis::classify(program, *exit_code, &system, &child)?;
    Some(FailureHelp {
        machine_id: attempt.machine_id.clone(),
        machine: attempt.machine_name.clone(),
        kind: kind.into(),
        capability: capability.map(str::to_owned),
        message,
    })
}

pub(crate) fn stored(c: &Ctx<'_>, job: &JobId) -> Result<Option<Findings>> {
    let found = opt_row(
        c.conn,
        "SELECT step, errors, help FROM job_failures WHERE job_id = ?1",
        params![job.as_str()],
        |row| {
            Ok(Findings {
                step: opt_text(row, 0)?,
                errors: opt_json(row, 1)?,
                help: opt_json(row, 2)?,
                signatures: Vec::new(),
            })
        },
    )?;
    let Some(mut found) = found else {
        return Ok(None);
    };
    found.signatures = all_rows(
        c.conn,
        "SELECT signature FROM job_error_signatures WHERE job_id = ?1",
        params![job.as_str()],
        |row| text(row, 0),
    )?;
    Ok(Some(found))
}

pub(crate) struct Match {
    pub job: JobId,
    pub snapshot: String,
    pub machine: String,
    pub finished_seq: u64,
    pub finished_at: UnixMillis,
    pub session: Option<SessionInfo>,
}

/// Earlier failures of the same work with every one of `signatures`, newest
/// first.
pub(crate) fn matches(
    c: &Ctx<'_>,
    project: &str,
    work: &Work,
    signatures: &[String],
    before: u64,
    since: i64,
) -> Result<Vec<Match>> {
    if signatures.is_empty() {
        return Ok(Vec::new());
    }
    all_rows(
        c.conn,
        "SELECT f.job_id, f.snapshot_id, m.name, f.finished_seq, f.finished_at, j.session
         FROM job_failures f JOIN machines m ON m.id = f.machine_id
         JOIN jobs j ON j.id = f.job_id
         WHERE f.project_id = ?1 AND f.work_key = ?2 AND f.finished_seq < ?3
           AND f.finished_at >= ?4
           AND (SELECT COUNT(*) FROM job_error_signatures s WHERE s.job_id = f.job_id
                AND s.signature IN (SELECT value FROM json_each(?5))) = ?6
         ORDER BY f.finished_seq DESC LIMIT ?7",
        params![
            project,
            work.key,
            int(before)?,
            since,
            to_json(signatures)?,
            int(signatures.len() as u64)?,
            MAX_MATCHES
        ],
        |row| {
            Ok(Match {
                job: id(row, 0)?,
                snapshot: text(row, 1)?,
                machine: text(row, 2)?,
                finished_seq: uint(row, 3)?,
                finished_at: time(row, 4)?,
                session: opt_json(row, 5)?,
            })
        },
    )
}

/// Whether the work succeeded between two finished jobs.
fn passed(c: &Ctx<'_>, project: &str, work: &Work, after: u64, before: u64) -> Result<bool> {
    let adhoc_key = work.command_key();
    Ok(count(
        c.conn,
        "SELECT COUNT(*) FROM jobs
         WHERE project_id = ?1 AND recipe = ?2 AND phase = 'finished'
           AND finished_seq > ?3 AND finished_seq < ?4 AND outcome = ?5
           AND (?6 IS NULL OR work_key = ?6)",
        params![
            project,
            work.recipe,
            int(after)?,
            int(before)?,
            to_json(&Outcome::Succeeded)?,
            adhoc_key
        ],
    )? > 0)
}

/// A run of exactly this job's source that succeeded, on another machine
/// than the job's own if it had one.
pub(crate) fn passed_elsewhere(
    c: &Ctx<'_>,
    job: &JobView,
    work: &Work,
) -> Result<Option<PassedElsewhere>> {
    let adhoc_key = work.command_key();
    let recipe_digest = job.spec.as_ref().map(|spec| &spec.recipe_digest);
    let rows = all_rows(
        c.conn,
        "SELECT j.id, m.name, j.spec, js.spec FROM jobs j
         JOIN attempts a ON a.job_id = j.id AND a.generation = j.generation
         JOIN machines m ON m.id = a.machine_id
         LEFT JOIN job_specs js ON js.digest = j.spec_digest
         WHERE j.project_id = ?1 AND j.recipe = ?2 AND j.phase = 'finished'
           AND j.snapshot_id = ?3 AND j.outcome = ?4
           AND (?5 IS NULL OR a.machine_id <> ?5)
           AND (?6 IS NULL OR j.work_key = ?6)
         ORDER BY j.finished_seq DESC LIMIT 32",
        params![
            job.project_id.as_str(),
            work.recipe,
            job.snapshot_id.digest().as_str(),
            to_json(&Outcome::Succeeded)?,
            job.current_attempt().map(|a| a.machine_id.as_str()),
            adhoc_key
        ],
        |row| {
            let raw = row.get_ref(2)?.as_str().ok();
            let blob = row.get_ref(3)?.as_blob().ok();
            Ok((
                id::<JobId, _>(row, 0)?,
                text(row, 1)?,
                jobs::decode_spec_blob(raw, blob)?,
            ))
        },
    )?;
    Ok(rows
        .into_iter()
        .find(|(_, _, spec)| recipe_digest.is_none_or(|d| &spec.recipe_digest == d))
        .map(|(job_id, machine, _)| PassedElsewhere { job_id, machine }))
}

pub(crate) fn finished_seq(c: &Ctx<'_>, job: &JobId) -> Result<Option<u64>> {
    Ok(opt_row(
        c.conn,
        "SELECT finished_seq FROM jobs WHERE id = ?1",
        params![job.as_str()],
        |row| crate::db::opt_uint(row, 0),
    )?
    .flatten())
}

pub(crate) fn oldest_compared(c: &Ctx<'_>) -> i64 {
    ms(c.now).saturating_sub(i64::try_from(MEMORY.as_millis()).unwrap_or(i64::MAX))
}

fn history(
    c: &Ctx<'_>,
    job: &JobView,
    work: &Work,
    found: &Findings,
) -> Result<Option<FailureHistory>> {
    let Some(this) = finished_seq(c, &job.id)? else {
        return Ok(None);
    };
    let project = job.project_id.as_str();
    let earlier = matches(
        c,
        project,
        work,
        &found.signatures,
        this,
        oldest_compared(c),
    )?;
    let passed_elsewhere = passed_elsewhere(c, job, work)?;
    if earlier.is_empty() && passed_elsewhere.is_none() {
        return Ok(None);
    }
    let mut machines: Vec<String> = Vec::new();
    let own = job.current_attempt().map(|a| a.machine_name.clone());
    for name in own.iter().chain(earlier.iter().map(|m| &m.machine)) {
        if !machines.contains(name) {
            machines.push(name.clone());
        }
    }
    let previous = earlier.first();
    let mut history = FailureHistory {
        occurrences: u32::try_from(earlier.len() + 1).unwrap_or(u32::MAX),
        previous: previous.map(|m| m.job.clone()),
        first: earlier.last().map(|m| m.job.clone()),
        machines,
        same_source: previous.is_some_and(|m| m.snapshot == job.snapshot_id.digest().as_str()),
        passed_between: match previous {
            Some(previous) => passed(c, project, work, previous.finished_seq, this)?,
            None => false,
        },
        passed_elsewhere,
        other_session: earlier
            .iter()
            .find(|m| is_other_session(m.session.as_ref(), job.session.as_ref()))
            .map(|m| m.job.clone()),
        message: String::new(),
    };
    history.message = describe(Alike::of(&found.signatures), work, &history);
    Ok(Some(history))
}

/// Both are known and differ.
pub(crate) fn is_other_session(a: Option<&SessionInfo>, b: Option<&SessionInfo>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.id != b.id)
}

pub(crate) fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// `a`, `a and b`, `a, b and 3 more`.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        [one, two, rest @ ..] => format!("{one}, {two} and {} more", rest.len()),
    }
}

fn describe(alike: Alike, work: &Work, history: &FailureHistory) -> String {
    let mut parts = Vec::new();
    if let (Some(previous), Some(first)) = (&history.previous, &history.first) {
        let since = if history.occurrences > 2 {
            format!(", since {first}")
        } else {
            String::new()
        };
        parts.push(format!(
            "{} run of {} that {} (previous: {previous}{since}).",
            ordinal(history.occurrences),
            work.noun(),
            alike.words()
        ));
        if history.same_source && alike == Alike::Errors {
            parts.push(
                "The source is exactly the same as in the previous run, so submitting it \
                 again is unlikely to help."
                    .into(),
            );
        }
        if history.passed_between {
            parts.push("It passed in between, possibly with other source.".into());
        }
        if let Some(other) = &history.other_session {
            parts.push(format!("Another session hit it too, in {other}."));
        }
    }
    match &history.passed_elsewhere {
        Some(passed) => parts.push(format!(
            "The same source passed on {} in {}: look for what differs on {}, or for a test \
             that does not always pass.",
            passed.machine,
            passed.job_id,
            listed(&history.machines)
        )),
        None if history.machines.len() > 1 => parts.push(format!(
            "It happened on {}, so the machine is probably not the cause.",
            listed(&history.machines)
        )),
        None => {}
    }
    parts.join(" ")
}

/// Add what is known about a failure to a job's view. Never makes the job
/// itself unreadable.
pub(crate) fn annotate(c: &Ctx<'_>, job: &mut JobView) {
    if !failed(job) {
        return;
    }
    let known = (|| {
        let Some(spec) = &job.spec else {
            return Ok(None);
        };
        let work = Work::of(spec)?;
        let found = match stored(c, &job.id)? {
            Some(found) => found,
            None => examine(c, job)?,
        };
        let history = history(c, job, &work, &found)?;
        Ok::<_, LedgerError>(Some((found, history)))
    })();
    match known {
        Ok(Some((found, history))) => {
            job.failure_help = found.help;
            job.failure_errors = found.errors;
            job.failure_history = history;
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, job_id = %job.id, "failure not examined"),
    }
}

impl Ledger {
    /// Search a finished job's output and keep what is needed to recognise
    /// the same failure again. Returns whether there was anything new to
    /// keep: only jobs whose own work failed are, and each once.
    pub fn index_failure(&self, job: &JobId) -> Result<bool> {
        let examined = self.read(|c| {
            let view = jobs::view(c, job, true)?;
            if !failed(&view) || stored(c, job)?.is_some() {
                return Ok(None);
            }
            // Output that cannot be read now will not be readable later:
            // keep an empty record instead of trying for ever.
            let found = examine(c, &view).unwrap_or_else(|error| {
                tracing::warn!(%error, job_id = %job, "the output of a failed job cannot be read");
                Findings {
                    step: None,
                    errors: None,
                    help: None,
                    signatures: Vec::new(),
                }
            });
            Ok(Some((view, found)))
        })?;
        let Some((view, found)) = examined else {
            return Ok(false);
        };
        let (Some(spec), Some(attempt)) = (&view.spec, view.current_attempt()) else {
            return Ok(false);
        };
        let work = Work::of(spec)?;
        let finished_at = attempt
            .released_at
            .or(attempt.exited_at)
            .unwrap_or(view.updated_at);
        self.write(|c| {
            // An operator may have changed the job since it was read.
            let Some(seq) = finished_seq(c, job)? else {
                return Ok(false);
            };
            let new = exec(
                c.conn,
                "INSERT INTO job_failures
                     (job_id, project_id, work_key, snapshot_id, machine_id, finished_seq,
                      finished_at, step, errors, help)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (job_id) DO NOTHING",
                params![
                    job.as_str(),
                    view.project_id.as_str(),
                    work.key,
                    view.snapshot_id.digest().as_str(),
                    attempt.machine_id.as_str(),
                    int(seq)?,
                    ms(finished_at),
                    found.step,
                    found.errors.as_ref().map(to_json).transpose()?,
                    found.help.as_ref().map(to_json).transpose()?
                ],
            )? > 0;
            if new {
                for signature in &found.signatures {
                    exec(
                        c.conn,
                        "INSERT INTO job_error_signatures (job_id, signature) VALUES (?1, ?2)
                         ON CONFLICT DO NOTHING",
                        params![job.as_str(), signature],
                    )?;
                }
            }
            exec(
                c.conn,
                "UPDATE jobs SET needs_failure_index = 0 WHERE id = ?1 AND needs_failure_index = 1",
                params![job.as_str()],
            )?;
            Ok(new)
        })
    }

    /// Failed jobs of the last two weeks that were never searched, newest
    /// first: those that finished under an earlier version, or while the
    /// controller was stopping.
    pub fn unindexed_failures(&self, limit: u32) -> Result<Vec<JobId>> {
        self.read_single(|c| {
            all_rows(
                c.conn,
                "SELECT j.id FROM jobs j
                 WHERE j.needs_failure_index = 1 AND j.updated_at >= ?1
                 ORDER BY j.seq DESC LIMIT ?2",
                params![oldest_compared(c), limit],
                |row| id(row, 0),
            )
        })
    }

    /// The lines of a failed job's output that look like errors, with their
    /// context and the end of the output. Available once the job has a failed
    /// outcome, even while cleanup is pending or quarantined. Fails with
    /// [`LedgerError::InvalidState`] for a job that has not failed.
    pub fn failure_evidence(&self, job: &JobId) -> Result<FailureEvidence> {
        self.read(|c| {
            let view = jobs::view(c, job, false)?;
            if !has_failed_outcome(&view) {
                return Err(LedgerError::InvalidState(format!(
                    "job {job} has not failed, so there are no errors to look for"
                )));
            }
            let found = search(c, &view)?.ok_or_else(|| {
                LedgerError::InvalidState(format!("job {job} failed without printing anything"))
            })?;
            let mut errors = found.evidence.errors.clone();
            errors.sort_unstable();
            Ok(FailureEvidence {
                job_id: job.clone(),
                machine: view
                    .current_attempt()
                    .map(|a| a.machine_name.clone())
                    .unwrap_or_default(),
                total_lines: found.lines.len() as u64,
                unsearched_bytes: found.unsearched,
                cursor: found
                    .evidence
                    .first
                    .or(found.evidence.quoted.first().copied())
                    .map(|index| found.lines[index].cursor_string())
                    .unwrap_or_default(),
                summary: found.summary(),
                lines: found
                    .evidence
                    .quoted
                    .iter()
                    .map(|index| EvidenceLine {
                        number: *index as u64 + 1,
                        error: errors.binary_search(index).is_ok(),
                        text: found.lines[*index].text.clone(),
                    })
                    .collect(),
                step: found.step,
            })
        })
    }

    /// What a submitter should know before this work runs once more: this
    /// exact source already failed, or the last runs all failed alike.
    pub fn repeated_failure(&self, job: &JobId) -> Result<Option<Warning>> {
        self.read(|c| {
            let view = jobs::view(c, job, true)?;
            let Some(spec) = &view.spec else {
                return Ok(None);
            };
            let work = Work::of(spec)?;
            let project = view.project_id.as_str();
            let newest = opt_row(
                c.conn,
                "SELECT job_id, finished_seq FROM job_failures
                 WHERE project_id = ?1 AND work_key = ?2 AND finished_at >= ?3
                 ORDER BY finished_seq DESC LIMIT 1",
                params![project, work.key, oldest_compared(c)],
                |row| Ok((id::<JobId, _>(row, 0)?, uint(row, 1)?)),
            )?;
            let Some((newest, newest_seq)) = newest else {
                return Ok(None);
            };
            let unchanged = same_source_failed(
                c,
                project,
                &work,
                &view.snapshot_id,
                &spec.recipe_digest,
            )?;
            if let Some((failed, machine)) = unchanged
                && passed_elsewhere(c, &view, &work)?.is_none()
            {
                return Ok(Some(warning(
                    format!(
                        "{failed} already ran {} on exactly this source and failed on {machine}",
                        work.noun()
                    ),
                    format!(
                        "read what it printed with `bella logs {failed} --errors` (read_logs \
                         with errors: true) and cancel this job unless you expect another \
                         result"
                    ),
                    vec![failed],
                )));
            }
            if passed(c, project, &work, newest_seq, i64::MAX as u64)? {
                return Ok(None);
            }
            let signatures = stored(c, &newest)?
                .map(|f| f.signatures)
                .unwrap_or_default();
            let since = oldest_compared(c);
            let mut last = newest_seq;
            let mut run = vec![newest.clone()];
            for earlier in matches(c, project, &work, &signatures, newest_seq, since)? {
                if passed(c, project, &work, earlier.finished_seq, last)? {
                    break;
                }
                last = earlier.finished_seq;
                run.push(earlier.job);
            }
            if run.len() < 2 {
                return Ok(None);
            }
            let alike = Alike::of(&signatures);
            Ok(Some(warning(
                format!(
                    "the last {} runs of {} each {}, and it has not passed since; the newest \
                     is {newest}",
                    run.len(),
                    work.noun(),
                    alike.words()
                ),
                match alike {
                    Alike::Errors => format!(
                        "check that this source fixes what `bella logs {newest} --errors` \
                         (read_logs with errors: true) shows"
                    ),
                    Alike::TimedOut => format!(
                        "read with `bella logs {newest}` what the step was waiting for when it \
                         stopped printing and using CPU"
                    ),
                    Alike::Exhausted => {
                        format!("`bella job {newest}` says what ran out; make it use less, or reserve as much as it needs so that it gets a machine which has it")
                    }
                },
                run,
            )))
        })
    }
}

fn warning(message: String, fix: String, jobs: Vec<JobId>) -> Warning {
    Warning {
        scope: WarningScope::Job,
        code: WarningCode::RepeatedFailure,
        message,
        fix: Some(fix),
        jobs,
        machines: Vec::new(),
        since: None,
    }
}

/// The newest failure of the same work and recipe definition on exactly this
/// source. A run that was stopped at a limit, or whose recipe definition
/// changed (e.g. edited commands, env, cwd, or reservations in builderella.toml),
/// may well do better on retry.
fn same_source_failed(
    c: &Ctx<'_>,
    project: &str,
    work: &Work,
    snapshot: &SnapshotId,
    recipe_digest: &Digest,
) -> Result<Option<(JobId, String)>> {
    let rows = all_rows(
        c.conn,
        "SELECT f.job_id, m.name, j.spec, js.spec FROM job_failures f
         JOIN machines m ON m.id = f.machine_id
         JOIN jobs j ON j.id = f.job_id
         LEFT JOIN job_specs js ON js.digest = j.spec_digest
         WHERE f.project_id = ?1 AND f.work_key = ?2 AND f.snapshot_id = ?3
           AND f.finished_at >= ?4 AND j.outcome_type = 'failed'
         ORDER BY f.finished_seq DESC LIMIT 32",
        params![
            project,
            work.key,
            snapshot.digest().as_str(),
            oldest_compared(c)
        ],
        |row| {
            let raw = row.get_ref(2)?.as_str().ok();
            let blob = row.get_ref(3)?.as_blob().ok();
            Ok((
                id::<JobId, _>(row, 0)?,
                text(row, 1)?,
                jobs::decode_spec_blob(raw, blob)?,
            ))
        },
    )?;
    Ok(rows
        .into_iter()
        .find(|(_, _, spec)| &spec.recipe_digest == recipe_digest)
        .map(|(job_id, machine, _)| (job_id, machine)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wording_of_counts_and_names() {
        let words: Vec<String> = [2, 3, 4, 11, 12, 13, 21, 22, 101, 111]
            .into_iter()
            .map(ordinal)
            .collect();
        assert_eq!(
            words,
            [
                "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "101st", "111th"
            ]
        );
        let names: Vec<String> = ["a", "b", "c", "d"].map(String::from).into();
        assert_eq!(listed(&names[..1]), "a");
        assert_eq!(listed(&names[..2]), "a and b");
        assert_eq!(listed(&names), "a, b and 2 more");
    }
}
