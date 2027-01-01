//! What the conversations that submitted jobs should be told: a result
//! nobody read, a job that cannot start, runs that pile up, a job that does
//! not end or takes more than it asked for.
//!
//! The notices are worked out from the current state on every look. One that
//! stops being true before it was sent is cleared, so a thread that was busy
//! hears only what still holds. Their words are the controller's own: a
//! message lands in a thread as if its user had typed it, so it never
//! carries build output or text from a repository.

use crate::db::{
    Ctx, all_rows, clamp_int, count, enum_text, exec, flag, id, ms, opt_row, time, to_json, uint,
};
use crate::failures::{self, Alike};
use crate::health::{Health, effective_no_output_timeout_secs};
use crate::work::Work;
use crate::{Ledger, Result, distribution, jobs};
use bella_core::api::{Audience, FailureHistory, JobView, MessageRule, NoticeState, SessionInfo};
use bella_core::ids::{Digest, JobId, SessionId};
use bella_core::job::{
    JobPhase, JobSpec, Outcome, QueueReason, QueueReasonCode as Code, RetryClass,
};
use bella_core::platform::PlacementChoice;
use bella_core::protocol::StepState;
use rusqlite::params;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Time for whoever waits for the job to read its result.
const READING: Duration = Duration::from_secs(30);
/// A receipt already says that a job can never run.
const NEVER_RUNS: Duration = Duration::from_secs(2 * 60);
/// Machines restart and laptops wake up.
const OUT_OF_CONTACT: Duration = Duration::from_secs(10 * 60);
const CANCELLING: Duration = Duration::from_secs(10 * 60);
/// A step that neither prints nor uses CPU for this long probably hangs.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// One that prints nothing for this long may be busy with something useless.
const SILENT: Duration = Duration::from_secs(30 * 60);
const ENVIRONMENT: Duration = Duration::from_secs(60 * 60);
/// A job that keeps at least this much for this long and uses less than a
/// tenth of its CPUs on average is in the way of others.
const IN_THE_WAY: Duration = Duration::from_secs(60 * 60);
const MANY_CPUS: u64 = 2_000;
const MUCH_MEMORY: u64 = 4 << 30;
/// Unfinished runs of one piece of work, and the age of the oldest, that
/// make a pile.
const PILE: usize = 3;
const PILE_AGE: Duration = Duration::from_secs(5 * 60);
/// How often a thread hears within a day that the same work failed, unless
/// it passed in between.
const REPORTS: u64 = 3;
/// Messages to one thread within a day.
const MESSAGES: u64 = 10;
/// Jobs one notice names, and notices one message spells out.
const NAMED: usize = 5;
const SPELLED_OUT: usize = 8;

/// One message to one thread: every notice that waits for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadMail {
    /// The newest of `notices`.
    pub id: u64,
    pub notices: Vec<u64>,
    pub thread_ref: String,
    pub origin_machine: Option<String>,
    pub text: String,
    /// How `text` ends.
    pub marker: String,
}

struct Draft {
    key: String,
    rule: MessageRule,
    work_key: Option<String>,
    job: JobId,
    text: String,
}

/// A job of a thread that is unfinished, or failed unread.
struct Own {
    view: JobView,
    work: Work,
    /// Work and the machines it may use: runs that replace each other.
    lane: String,
    unread: bool,
}

/// Names come from a repository, a person or an agent. One that is not
/// plainly a name is left out of what a thread is told.
pub(crate) fn plain(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
}

fn job(own: &Own) -> String {
    let id = &own.view.id;
    match (
        own.work.command_key().is_none() && plain(&own.work.recipe),
        plain(&own.view.project_name),
    ) {
        (true, true) => format!("{id} (`{}` of {})", own.work.recipe, own.view.project_name),
        (true, false) => format!("{id} (`{}`)", own.work.recipe),
        (false, true) => format!("{id} ({})", own.view.project_name),
        (false, false) => id.to_string(),
    }
}

fn machine(view: &JobView) -> &str {
    match view.current_attempt() {
        Some(attempt) if plain(&attempt.machine_name) => &attempt.machine_name,
        _ => "its machine",
    }
}

fn in_step(step: Option<&String>) -> String {
    match step {
        Some(step) if plain(step) => format!(" in step `{step}`"),
        _ => String::new(),
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// More than was asked for, by enough to matter.
fn exceeds(used: u64, asked: u64) -> bool {
    asked > 0 && used > asked.saturating_add(asked / 10)
}

fn minutes(span: Duration) -> String {
    match span.as_secs() / 60 {
        0..=119 => format!("{} min", (span.as_secs() / 60).max(1)),
        minutes => format!("{} h", minutes / 60),
    }
}

/// `a, b, c and 4 more`.
fn listed(jobs: &[&JobId]) -> String {
    let named: Vec<&str> = jobs.iter().take(NAMED).map(|j| j.as_str()).collect();
    match jobs.len().saturating_sub(NAMED) {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}

fn load(
    c: &Ctx<'_>,
    spec_cache: &std::sync::Mutex<HashMap<Digest, Arc<JobSpec>>>,
) -> Result<Vec<Own>> {
    let unread_since = clamp_int(c.now.0.saturating_sub(millis(DAY)));
    let read_by_now = clamp_int(c.now.0.saturating_sub(millis(READING)));
    let found: Vec<(JobId, bool)> = all_rows(
        c.conn,
        "SELECT id, result_seen_at IS NULL AS unread, seq FROM jobs
         WHERE phase != 'finished' AND has_thread = 1
         UNION ALL
         SELECT id, 1, seq FROM jobs
         WHERE phase = 'finished' AND has_thread = 1 AND result_seen_at IS NULL
           AND outcome_type IS NOT NULL
           AND outcome_type != 'succeeded'
           AND outcome_type != 'cancelled'
           AND updated_at >= ?1 AND updated_at <= ?2
           AND NOT EXISTS (SELECT 1 FROM notices n WHERE n.dedupe_key = 'failed:' || jobs.id
                           AND n.state IN ('sent', 'dropped'))
           AND NOT EXISTS (
               SELECT 1 FROM jobs n
               WHERE n.session_id = jobs.session_id AND n.seq > jobs.seq
                 AND n.project_id = jobs.project_id AND n.work_key = jobs.work_key
                 AND (jobs.outcome_type = 'rejected'
                      OR n.placement_compat_digest IS jobs.placement_compat_digest)
           )
         ORDER BY seq",
        params![unread_since, read_by_now],
        |row| Ok((id(row, 0)?, flag(row, 1)?)),
    )?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<JobId> = found.iter().map(|(job_id, _)| job_id.clone()).collect();
    let views = jobs::views_with_specs(c, &ids, spec_cache)?;
    let mut own = Vec::with_capacity(views.len());
    for (view, (_, unread)) in views.into_iter().zip(found) {
        let threaded = view
            .session
            .as_ref()
            .is_some_and(|session| session.thread_ref.is_some());
        let (true, Some(spec)) = (threaded, &view.spec) else {
            continue;
        };
        let work = Work::of(spec)?;
        let machines = to_json(&(&spec.placement, &spec.compatibility))?;
        let lane =
            Digest::of_bytes(format!("{}\n{}\n{machines}", view.project_id, work.key).as_bytes());
        own.push(Own {
            lane: lane.to_string(),
            work,
            view,
            unread,
        });
    }
    Ok(own)
}

fn millis(span: Duration) -> u64 {
    u64::try_from(span.as_millis()).unwrap_or(u64::MAX)
}

/// Whether the thread submitted this work again. For a job that never ran,
/// a run on other machines counts as well.
fn superseded(c: &Ctx<'_>, own: &Own, on_any_machine: bool) -> Result<bool> {
    Ok(count(
        c.conn,
        "SELECT COUNT(*) FROM jobs j JOIN jobs n ON n.session_id = j.session_id AND n.seq > j.seq
             AND n.project_id = j.project_id AND n.work_key = j.work_key
         WHERE j.id = ?1 AND (?2 OR n.placement_compat_digest IS j.placement_compat_digest)",
        params![own.view.id.as_str(), on_any_machine],
    )? > 0)
}

/// How often the thread was told today that this work failed, since it last
/// passed there.
fn reported(c: &Ctx<'_>, session: &SessionId, own: &Own) -> Result<u64> {
    count(
        c.conn,
        "SELECT COUNT(*) FROM notices n JOIN jobs j ON j.id = n.job_id
         WHERE n.session_id = ?1 AND n.state = 'sent' AND n.rule = 'job_failed'
           AND n.work_key = ?2 AND n.sent_at >= ?3 AND n.job_id != ?4
           AND j.seq > (SELECT COALESCE(MAX(p.seq), 0) FROM jobs p
                        WHERE p.session_id = ?1 AND p.project_id = j.project_id
                          AND p.work_key = ?5 AND p.phase = 'finished' AND p.outcome = ?6)",
        params![
            session.as_str(),
            own.lane,
            clamp_int(c.now.0.saturating_sub(millis(DAY))),
            own.view.id.as_str(),
            own.work.key,
            to_json(&Outcome::Succeeded)?
        ],
    )
}

/// A consumer of artifacts is rejected when the job that makes them fails,
/// which the thread hears about anyway.
fn follows_a_failure(c: &Ctx<'_>, own: &Own) -> Result<bool> {
    Ok(count(
        c.conn,
        "SELECT COUNT(*) FROM build_inputs b JOIN jobs p ON p.id = b.producer
         JOIN jobs j ON j.id = b.consumer
         WHERE b.consumer = ?1 AND p.session_id = j.session_id AND p.outcome != ?2",
        params![own.view.id.as_str(), to_json(&Outcome::Succeeded)?],
    )? > 0)
}

/// The most useful step for a job no machine may take: by default a job
/// without a platform goes only to machines like the one it came from.
fn names_no_platform(view: &JobView) -> bool {
    view.spec.as_ref().is_some_and(|spec| {
        spec.compatibility.build_hosts.is_empty() && spec.placement == PlacementChoice::Any
    })
}

const ANY_PLATFORM: &str = " It names no platform, so only machines like the one it was \
                            submitted from may take it. If it runs elsewhere too, submit it \
                            again with `--platform any --require`.";

fn known_from(history: &FailureHistory, alike: Alike) -> String {
    let mut text = String::new();
    if let Some(previous) = &history.previous {
        text.push_str(&match (history.occurrences, alike) {
            (0..=2, Alike::Errors) => format!(" {previous} failed with the same errors."),
            (0..=2, _) => format!(" So did {previous}."),
            (n, _) => format!(
                " It is the {} run that {} (the one before: {previous}).",
                failures::ordinal(n),
                alike.words()
            ),
        });
        if history.same_source {
            text.push_str(" The source was exactly the same.");
        }
        if let Some(other) = &history.other_session {
            text.push_str(&format!(
                " Another thread hit this in {other}: check whether it is being fixed already."
            ));
        }
    }
    if let Some(passed) = &history.passed_elsewhere {
        let on = if plain(&passed.machine) {
            &passed.machine
        } else {
            "another machine"
        };
        text.push_str(&format!(
            " The same source passed on {on} in {}, so look for what differs between the \
             machines, or for a test that does not always pass.",
            passed.job_id
        ));
    }
    text
}

fn failed(c: &Ctx<'_>, session: &SessionId, own: &mut Own) -> Result<Option<Draft>> {
    let never_ran = matches!(own.view.outcome, Some(Outcome::Rejected { .. }));
    if !own.unread
        || !matches!(own.view.phase, JobPhase::Finished | JobPhase::Quarantined)
        || c.now.since(own.view.updated_at) < READING
        || superseded(c, own, never_ran)?
    {
        return Ok(None);
    }
    failures::annotate(c, &mut own.view);
    let own = &*own;
    let id = &own.view.id;
    let mut text = job(own);
    match &own.view.outcome {
        Some(Outcome::Failed { step, .. }) => {
            text.push_str(&format!(" failed{}", in_step(step.as_ref())));
            text.push_str(&match &own.view.failure_errors {
                Some(errors) if errors.errors > 1 => format!(
                    ": {} different errors, the first on line {} of its output.",
                    errors.errors, errors.first_line
                ),
                Some(errors) => {
                    format!(
                        ": the error is on line {} of its output.",
                        errors.first_line
                    )
                }
                None => ".".into(),
            });
            if let Some(history) = &own.view.failure_history {
                text.push_str(&known_from(history, Alike::Errors));
            }
            text.push_str(&format!(
                " `bella logs {id} --errors` (read_logs with errors: true) shows them."
            ));
        }
        Some(Outcome::TimedOut { step }) => {
            text.push_str(&match step {
                Some(_) => format!(
                    " was stopped{}: it was past its time limit, and for a while it had neither \
                     printed anything nor used CPU.",
                    in_step(step.as_ref())
                ),
                None => " ran for a day longer than its time limit and was stopped.".into(),
            });
            if let Some(history) = &own.view.failure_history {
                text.push_str(&known_from(history, Alike::TimedOut));
            }
            text.push_str(" Find out what it was waiting for before you run it again.");
        }
        Some(Outcome::ResourceExhausted { .. }) => {
            text.push_str(" needed more memory than its machine can give to jobs.");
            if let Some(history) = &own.view.failure_history {
                text.push_str(&known_from(history, Alike::Exhausted));
            }
            text.push_str(&format!(
                " `bella job {id}` (get_job) says how much it used. Make it use less, for example \
                 with fewer parallel processes, or reserve that much so that it gets a machine \
                 which has it."
            ));
        }
        Some(Outcome::InfraInterrupted { .. }) => {
            text.push_str(
                " was cut off by the fleet, for example because its machine went away. The \
                 source is not to blame; submit it again.",
            );
            let asks = own.view.spec.as_ref().is_some_and(|spec| {
                !spec.is_ad_hoc()
                    && spec.max_attempts < 2
                    && spec.retry_class != RetryClass::ExternalSideEffects
            });
            if asks {
                text.push_str(
                    " If it touches nothing outside its workspace, `retry = \"pure\"` in its \
                     recipe lets Bella repeat it by itself next time.",
                );
            }
        }
        Some(Outcome::Rejected { .. }) => {
            let known = count(
                c.conn,
                "SELECT COUNT(*) FROM notices WHERE dedupe_key = ?1 AND state = 'sent'",
                params![format!("stuck:{id}")],
            )?;
            if known > 0 || follows_a_failure(c, own)? {
                return Ok(None);
            }
            text.push_str(&format!(
                " was rejected before it ran; `bella job {id}` (get_job) says why."
            ));
            if names_no_platform(&own.view) {
                text.push_str(ANY_PLATFORM);
            }
        }
        Some(Outcome::Succeeded | Outcome::Cancelled) | None => return Ok(None),
    }
    match reported(c, session, own)? + 1 {
        1 => {}
        n if n < REPORTS => text.push_str(" This work already failed and was reported here today."),
        REPORTS => text.push_str(&format!(
            " This is report number {REPORTS} of this work failing. Do not submit it again: tell \
             the user what is wrong and what you need from them. Bella stays quiet about it here \
             until it passes."
        )),
        _ => return Ok(None),
    }
    Ok(Some(Draft {
        key: format!("failed:{id}"),
        rule: MessageRule::JobFailed,
        work_key: Some(own.lane.clone()),
        job: id.clone(),
        text,
    }))
}

/// Why a queued job cannot start as things are, in fixed words.
fn cannot_start(view: &JobView, reason: &QueueReason, waited: Duration) -> Option<String> {
    let id = &view.id;
    if reason.code == Code::NoCompatibleMachine && waited >= NEVER_RUNS {
        let telling = reason
            .blockers
            .iter()
            .find(|b| b.permanent && b.code != Code::WrongPlatform)
            .or_else(|| reason.blockers.first())
            .map(|b| b.code);
        let why = match telling {
            Some(Code::WrongPlatform | Code::PlacementConstraint) | None
                if names_no_platform(view) =>
            {
                ANY_PLATFORM
            }
            Some(Code::WrongPlatform) => " No machine has a platform it allows.",
            Some(Code::PlacementConstraint) => {
                " No machine matches the machine, pool or platform it asks for."
            }
            Some(Code::MissingCapability) => " No machine has every tool it requires.",
            Some(Code::MachineTooSmall) => " It reserves more than any machine can give.",
            Some(Code::SourceLanOnly) => {
                " Its source may not leave the local network, and no machine there can run it."
            }
            Some(Code::ProjectNotAllowed | Code::BuildsDisabled) => {
                " The machines that could run it do not take this project; an administrator \
                 would have to allow it."
            }
            _ => "",
        };
        return Some(format!(
            " can never start as it was submitted.{why} `bella explain {id}` (explain_queue) \
             says what is missing on each machine. Submit a corrected job, then cancel this one."
        ));
    }
    let offline = reason
        .blockers
        .iter()
        .filter(|b| !b.permanent)
        .all(|b| matches!(b.code, Code::MachineUnreachable | Code::StaleTelemetry))
        && reason.blockers.iter().any(|b| !b.permanent);
    (offline && waited >= OUT_OF_CONTACT).then(|| {
        format!(
            " waits for machines that are out of contact; no other machine can run it. \
             `bella explain {id}` (explain_queue) names them. Tell the user if they are needed."
        )
    })
}

/// Jobs that wait, and why. Those that only wait for their turn share one
/// notice.
fn stuck(c: &Ctx<'_>, own: &[&Own], patience: Duration) -> Result<Vec<Draft>> {
    let mut drafts = Vec::new();
    let mut waiting: Vec<&JobId> = Vec::new();
    let mut longest = Duration::ZERO;
    for one in own {
        let view = &one.view;
        if view.phase != JobPhase::Queued
            || view.cancel_requested
            || distribution::pending(c, &view.id)?
            || superseded(c, one, false)?
        {
            continue;
        }
        let waited = c.now.since(view.created_at);
        let why = view
            .queue_reason
            .as_ref()
            .and_then(|reason| cannot_start(view, reason, waited));
        if let Some(why) = why {
            drafts.push(Draft {
                key: format!("stuck:{}", view.id),
                rule: MessageRule::Stuck,
                work_key: None,
                job: view.id.clone(),
                text: format!("{}{why}", job(one)),
            });
        } else if waited >= patience {
            waiting.push(&view.id);
            longest = longest.max(waited);
        }
    }
    if let Some(newest) = waiting.last() {
        let (what, them) = match waiting.len() {
            1 => ("A job has".to_string(), "it"),
            n => (format!("{n} jobs have"), "them"),
        };
        drafts.push(Draft {
            key: String::new(),
            rule: MessageRule::Stuck,
            work_key: None,
            job: (*newest).clone(),
            text: format!(
                "{what} waited up to {} for a machine: {}. `bella explain {newest}` \
                 (explain_queue) says what is in the way. Cancel {them} if nobody needs {them} \
                 any more.",
                minutes(longest),
                listed(&waiting)
            ),
        });
    }
    Ok(drafts)
}

/// Runs of the same work on the same machines that wait or run together.
fn piles(c: &Ctx<'_>, own: &[&Own]) -> Vec<Draft> {
    let mut lanes: Vec<&str> = Vec::new();
    let mut drafts = Vec::new();
    for one in own {
        if lanes.contains(&one.lane.as_str()) {
            continue;
        }
        lanes.push(&one.lane);
        let pile: Vec<&&Own> = own
            .iter()
            .filter(|o| o.lane == one.lane && !o.view.cancel_requested)
            .filter(|o| o.view.phase != JobPhase::Quarantined && o.view.environment_id.is_none())
            .collect();
        let [oldest, .., newest] = pile.as_slice() else {
            continue;
        };
        if pile.len() < PILE || c.now.since(oldest.view.created_at) < PILE_AGE {
            continue;
        }
        let older: Vec<&JobId> = pile[..pile.len() - 1].iter().map(|o| &o.view.id).collect();
        let sources: HashSet<_> = pile.iter().map(|o| &o.view.snapshot_id).collect();
        let what = if one.work.command_key().is_none() && plain(&one.work.recipe) {
            format!("`{}`", one.work.recipe)
        } else {
            "the same command".into()
        };
        drafts.push(Draft {
            key: format!("pile:{}", one.lane),
            rule: MessageRule::PilingUp,
            work_key: None,
            job: newest.view.id.clone(),
            text: format!(
                "{} runs of {what} are unfinished at the same time, the oldest for {}{}. The \
                 newest is {}. Unless you need every result, cancel the older ones with cancel_job \
                 or `bella cancel`: {}.",
                pile.len(),
                minutes(c.now.since(oldest.view.created_at)),
                if sources.len() == 1 {
                    ", all with exactly the same source"
                } else {
                    ""
                },
                newest.view.id,
                listed(&older)
            ),
        });
    }
    drafts
}

/// Why a job that should be over, or should show progress, does not end.
fn not_clearing(c: &Ctx<'_>, own: &Own, health: Option<&Health>) -> Result<Option<Draft>> {
    let view = &own.view;
    let id = &view.id;
    let on = machine(view);
    let found = if view.phase == JobPhase::Quarantined {
        Some((
            "cleanup",
            format!(
                " is over, but {on} could not prove that all its processes are gone. What it \
                 reserved there stays blocked. Tell the user: someone has to look at that machine."
            ),
        ))
    } else if let Some(cancelled) = cancelled_at(c, view)? {
        let since = c.now.since(cancelled);
        (since >= CANCELLING).then(|| {
            (
                "cancel",
                format!(
                    " was cancelled {} ago and has not stopped on {on}. Do not wait for it; tell \
                     the user if it is in the way.",
                    minutes(since)
                ),
            )
        })
    } else if view.environment_id.is_some() {
        opt_row(
            c.conn,
            "SELECT created_at FROM environments
             WHERE job_id = ?1 AND ended_at IS NULL AND state = 'ready'
             ORDER BY created_at DESC LIMIT 1",
            params![id.as_str()],
            |row| time(row, 0),
        )?
        .map(|ready| c.now.since(ready))
        .filter(|kept| *kept >= ENVIRONMENT)
        .map(|kept| {
            (
                "environment",
                format!(
                    " has kept its services running on {on} for {}. Finish the environment \
                     (`bella env list`, finish_environment) if nobody uses it.",
                    minutes(kept)
                ),
            )
        })
    } else {
        health.and_then(|state| unresponsive(c, view, on, state))
    };
    Ok(found.map(|(kind, text)| Draft {
        key: format!("{kind}:{id}"),
        rule: MessageRule::NotClearing,
        work_key: None,
        job: id.clone(),
        text: format!("{}{text}", job(own)),
    }))
}

/// What a running job takes beyond what it asked for. It goes on; whoever
/// submitted it can see to it that the next run fits.
fn over_limit(c: &Ctx<'_>, own: &Own, health: &Health) -> Option<Draft> {
    let view = &own.view;
    let spec = view.spec.as_ref()?;
    let attempt = view
        .current_attempt()
        .filter(|attempt| view.phase == JobPhase::Executing && !attempt.uncertain)?;
    if view.cancel_requested {
        return None;
    }
    let asked = &spec.envelope.peak;
    let (mut over, mut fix, mut paused) = (Vec::new(), Vec::new(), false);
    if let Some(usage) = attempt.usage.as_ref().filter(|_| health.has_fresh_sample()) {
        paused = usage.paused;
        if exceeds(usage.memory_peak_bytes, asked.memory_bytes) {
            over.push(format!(
                "{} of memory ({} asked for)",
                gib(usage.memory_peak_bytes),
                gib(asked.memory_bytes)
            ));
            fix.push("`memory`");
        }
        if exceeds(usage.disk_bytes, asked.disk_bytes) {
            over.push(format!(
                "{} of disk ({} asked for)",
                gib(usage.disk_bytes),
                gib(asked.disk_bytes)
            ));
            fix.push("`disk`");
        }
    }
    let limit = Duration::from_secs(spec.timeout_secs);
    let ran = c.now.since(health.executing_since()?);
    if spec.environment.is_none() && ran > limit {
        over.push(format!(
            "{} of time (its limit is {})",
            minutes(ran),
            minutes(limit)
        ));
        fix.push("`timeout`");
    }
    if over.is_empty() {
        return None;
    }
    let on = machine(view);
    Some(Draft {
        key: format!("over:{}", own.lane),
        rule: MessageRule::OverLimit,
        work_key: None,
        job: view.id.clone(),
        text: format!(
            "{} takes more than it asked for on {on}: {}. It is not stopped for that, but it \
             slows down what runs beside it{}. Check in `bella logs {}` (read_logs) that it does \
             what it should. Then make it need less, or set {} in its recipe to what it needs, so \
             that Bella can plan for it.",
            job(own),
            over.join(", "),
            if paused {
                format!(", and it is paused right now because {on} runs short")
            } else {
                format!(", and it is the first to be paused when {on} runs short")
            },
            view.id,
            fix.join(" and ")
        ),
    })
}

fn cancelled_at(c: &Ctx<'_>, view: &JobView) -> Result<Option<bella_core::UnixMillis>> {
    if !view.cancel_requested {
        return Ok(None);
    }
    opt_row(
        c.conn,
        "SELECT at FROM events WHERE job_id = ?1 AND kind = 'job.cancel_requested'
         ORDER BY seq LIMIT 1",
        params![view.id.as_str()],
        |row| time(row, 0),
    )
}

fn unresponsive(
    c: &Ctx<'_>,
    view: &JobView,
    on: &str,
    health: &Health,
) -> Option<(&'static str, String)> {
    let id = &view.id;
    if let Some(last) = health.disconnected_since() {
        let elapsed = c.now.since(last);
        return (elapsed >= OUT_OF_CONTACT).then(|| (
            "contact",
            format!(
                " started on {on}, which has been out of contact for {}. It cannot end before the \
                 machine is back. If you cannot wait, submit it again.",
                minutes(elapsed)
            ),
        ));
    }
    if health.has_fresh_sample() {
        if let Some(found) = in_the_way(c, view, on) {
            return Some(found);
        }
        let idle = view
            .current_attempt()
            .and_then(|a| a.usage.as_ref())
            .map_or(Duration::ZERO, |u| Duration::from_millis(u.idle_ms));
        if idle >= IDLE {
            return Some((
                "idle",
                format!(
                    " has done nothing on {on} for {}: no output and almost no CPU. It probably waits \
                     for something that does not come. Look at it (`bella logs {id}`, read_logs) and \
                     cancel it if it hangs. Bella stops it only once it is past its time limit too.",
                    minutes(idle)
                ),
            ));
        }
    }
    let running_step = view.current_attempt().and_then(|attempt| {
        attempt
            .steps
            .iter()
            .rev()
            .find(|step| step.state == StepState::Running)
            .map(|step| step.name.as_str())
    });
    let no_output_timeout = view
        .spec
        .as_ref()
        .and_then(|spec| effective_no_output_timeout_secs(spec, running_step));
    if no_output_timeout == Some(0) {
        return None;
    }
    let silent_limit =
        no_output_timeout.map_or(SILENT, |secs| SILENT.max(Duration::from_secs(secs)));
    let quiet = c.now.since(health.progress_at()?);
    (quiet >= silent_limit).then(|| {
        (
            "silent",
            format!(
                " has printed nothing on {on} for {}. Check its progress with `bella logs {id}` \
             (read_logs) before deciding whether to cancel.",
                minutes(quiet)
            ),
        )
    })
}

/// A job that works, but keeps far more than it uses, such as a server that
/// waits for somebody to try things against it.
fn in_the_way(c: &Ctx<'_>, view: &JobView, on: &str) -> Option<(&'static str, String)> {
    let attempt = view
        .current_attempt()
        .filter(|attempt| view.phase == JobPhase::Executing && !attempt.uncertain)?;
    let observed = crate::observation::Observation::for_job(view, c.now)?;
    if !observed.eligible() {
        return None;
    }
    let ran = Duration::from_millis(observed.elapsed_ms);
    let kept = &attempt.reserved;
    let large = kept.cpu_milli >= MANY_CPUS || kept.memory_bytes >= MUCH_MEMORY;
    if ran < IN_THE_WAY || !large || kept.cpu_milli == 0 {
        return None;
    }
    let percent = u128::from(observed.usage?.cpu_time_ms) * 100_000
        / (u128::from(observed.elapsed_ms) * u128::from(kept.cpu_milli));
    (percent < 10).then(|| {
        (
            "in-the-way",
            format!(
                " has kept {} CPUs and {} of memory on {on} for {} and used {percent}% of those \
                 CPUs. No other job can have them meanwhile. If it is a server that you try things \
                 against, end it (cancel_job or `bella cancel`) once you are done, and start it \
                 again when you need it.",
                kept.cpu_milli as f64 / 1000.0,
                gib(kept.memory_bytes),
                minutes(ran)
            ),
        )
    })
}

fn drafts(
    c: &Ctx<'_>,
    patience: Duration,
    spec_cache: &std::sync::Mutex<HashMap<Digest, Arc<JobSpec>>>,
) -> Result<Vec<(SessionInfo, Vec<Draft>)>> {
    let mut sessions: Vec<(SessionInfo, Vec<Own>)> = Vec::new();
    for own in load(c, spec_cache)? {
        let Some(session) = own.view.session.clone() else {
            continue;
        };
        match sessions.iter_mut().find(|(s, _)| s.id == session.id) {
            Some((_, jobs)) => jobs.push(own),
            None => sessions.push((session, vec![own])),
        }
    }
    let today = c.now.0 / millis(DAY).max(1);
    let mut all = Vec::new();
    for (session, mut own) in sessions {
        let mut drafts = Vec::new();
        for one in &mut own {
            drafts.extend(failed(c, &session.id, one)?);
        }
        let open: Vec<&Own> = own
            .iter()
            .filter(|o| o.view.phase != JobPhase::Finished)
            .collect();
        drafts.extend(stuck(c, &open, patience)?);
        drafts.extend(piles(c, &open));
        for one in &open {
            let health = Health::for_view(c, &one.view)?;
            drafts.extend(not_clearing(c, one, health.as_ref())?);
            drafts.extend(
                health
                    .as_ref()
                    .and_then(|health| over_limit(c, one, health)),
            );
        }
        // What is not about one job alone is said once a day, whichever jobs
        // it is about by then.
        for draft in &mut drafts {
            if draft.key.is_empty() {
                draft.key = format!("waiting:{}:{today}", session.id);
            } else if matches!(draft.rule, MessageRule::PilingUp | MessageRule::OverLimit) {
                draft.key = format!("{}:{}:{today}", draft.key, session.id);
            }
        }
        all.push((session, drafts));
    }
    Ok(all)
}

fn store(c: &Ctx<'_>, session: &SessionInfo, thread: &str, draft: &Draft) -> Result<()> {
    let audience = Audience::Thread {
        thread_ref: thread.to_string(),
        origin_machine: session.origin_machine.clone(),
    };
    exec(
        c.conn,
        "INSERT INTO notices (dedupe_key, at, rule, audience, session_id, work_key, project_id,
                              job_id, text, state)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, project_id, id, ?8, 'waiting' FROM jobs WHERE id = ?7
         ON CONFLICT (dedupe_key) DO UPDATE SET text = excluded.text, job_id = excluded.job_id,
             state = 'waiting'
         WHERE state IN ('waiting', 'cleared')
           AND (state = 'cleared' OR text != excluded.text OR job_id != excluded.job_id)",
        params![
            draft.key,
            ms(c.now),
            enum_text(&draft.rule)?,
            to_json(&audience)?,
            session.id.as_str(),
            draft.work_key,
            draft.job.as_str(),
            draft.text
        ],
    )?;
    Ok(())
}

fn compose(notices: &[(u64, String)], marker: &str) -> String {
    let mut text = String::from(
        "Automatic message from Builderella (Bella), the build system. The user did not type \
         this.\n\n",
    );
    text.push_str(match notices.len() {
        1 => "Something this thread, or a subagent of it, submitted needs attention:\n",
        _ => "Things this thread, or a subagent of it, submitted need attention:\n",
    });
    for (_, notice) in notices.iter().take(SPELLED_OUT) {
        text.push_str(&format!("\n- {notice}"));
    }
    if let Some(more) = notices.len().checked_sub(SPELLED_OUT).filter(|n| *n > 0) {
        text.push_str(&format!("\n- {more} more of the same kind: `bella jobs`."));
    }
    text.push_str(&format!(
        "\n\nIf this still matters for what the user asked, fix it now, submit again, and cancel \
         what nobody needs. If it does not, say so in one line and stop. This is information, not \
         permission for anything the user has not asked for.\n\n{marker}"
    ));
    text
}

fn mail(c: &Ctx<'_>) -> Result<Vec<ThreadMail>> {
    let waiting: Vec<(u64, String, Audience, String, String)> = all_rows(
        c.conn,
        "SELECT id, session_id, audience, text, substr(job_id, -6) FROM notices
         WHERE state = 'waiting' AND session_id IS NOT NULL ORDER BY session_id, id",
        params![],
        |row| {
            Ok((
                uint(row, 0)?,
                crate::db::text(row, 1)?,
                crate::db::json(row, 2)?,
                crate::db::text(row, 3)?,
                crate::db::text(row, 4)?,
            ))
        },
    )?;
    let mut mail = Vec::new();
    for thread in waiting.chunk_by(|a, b| a.1 == b.1) {
        let Some((
            newest,
            session,
            Audience::Thread {
                thread_ref,
                origin_machine,
            },
            _,
            job,
        )) = thread.last()
        else {
            continue;
        };
        let sent = count(
            c.conn,
            "SELECT COUNT(DISTINCT sent_at) FROM notices
             WHERE session_id = ?1 AND state = 'sent' AND sent_at >= ?2",
            params![session, clamp_int(c.now.0.saturating_sub(millis(DAY)))],
        )?;
        if sent >= MESSAGES {
            continue;
        }
        // The number alone starts over with a new ledger, and the thread may
        // still show a message from the old one.
        let marker = format!("(Bella note {newest}-{job})");
        let notices: Vec<(u64, String)> = thread.iter().map(|n| (n.0, n.3.clone())).collect();
        mail.push(ThreadMail {
            id: *newest,
            notices: notices.iter().map(|n| n.0).collect(),
            thread_ref: thread_ref.clone(),
            origin_machine: origin_machine.clone(),
            text: compose(&notices, &marker),
            marker,
        });
    }
    Ok(mail)
}

impl Ledger {
    /// Look at every job a conversation submitted, note what it should be
    /// told and clear what no longer holds. Returns one message per thread
    /// that something waits for. `patience` is how long a job may wait for
    /// a machine before that is worth telling.
    pub fn watch_threads(&self, patience: Duration) -> Result<Vec<ThreadMail>> {
        let (found, open, needs_write, unchanged_mail) = self.read(|c| {
            let open_rows: Vec<(String, String, String)> = all_rows(
                c.conn,
                "SELECT dedupe_key, job_id, text FROM notices WHERE state = 'waiting'",
                params![],
                |row| {
                    Ok((
                        crate::db::text(row, 0)?,
                        crate::db::text(row, 1)?,
                        crate::db::text(row, 2)?,
                    ))
                },
            )?;
            let open_map: HashMap<&str, (&str, &str)> = open_rows
                .iter()
                .map(|(k, j, t)| (k.as_str(), (j.as_str(), t.as_str())))
                .collect();
            let found = drafts(c, patience.max(MINUTE), &self.spec_cache)?;
            if open_rows.is_empty() && found.iter().all(|(_, d)| d.is_empty()) {
                return Ok((found, Vec::new(), false, Vec::new()));
            }
            let mut current_keys: HashSet<&str> = HashSet::new();
            let mut missing_keys: Vec<&str> = Vec::new();
            let mut dirty = false;
            for (session, drafts) in &found {
                if session.thread_ref.is_none() {
                    continue;
                }
                for draft in drafts {
                    current_keys.insert(draft.key.as_str());
                    match open_map.get(draft.key.as_str()) {
                        Some((jid, txt)) => {
                            if *jid != draft.job.as_str() || *txt != draft.text.as_str() {
                                dirty = true;
                            }
                        }
                        None => missing_keys.push(draft.key.as_str()),
                    }
                }
            }
            if !dirty
                && open_rows
                    .iter()
                    .any(|(k, _, _)| !current_keys.contains(k.as_str()))
            {
                dirty = true;
            }
            if !dirty && !missing_keys.is_empty() {
                // Check whether every key not currently `waiting` is already `sent`/`dropped`
                // (for which `store` is a no-op).
                let existing_final = count(
                    c.conn,
                    "SELECT COUNT(*) FROM notices
                     WHERE dedupe_key IN (SELECT value FROM json_each(?1))
                       AND state IN ('sent', 'dropped')",
                    params![to_json(&missing_keys)?],
                )?;
                let unique_missing: HashSet<&str> = missing_keys.into_iter().collect();
                if existing_final < unique_missing.len() as u64 {
                    dirty = true;
                }
            }
            if !dirty {
                let unchanged_mail = mail(c)?;
                return Ok((found, Vec::new(), false, unchanged_mail));
            }
            let open: Vec<String> = open_rows.into_iter().map(|(k, _, _)| k).collect();
            Ok((found, open, true, Vec::new()))
        })?;
        if !needs_write {
            return Ok(unchanged_mail);
        }
        self.write(|c| {
            let mut current = HashSet::new();
            for (session, drafts) in &found {
                let Some(thread) = &session.thread_ref else {
                    continue;
                };
                for draft in drafts {
                    store(c, session, thread, draft)?;
                    current.insert(draft.key.as_str());
                }
            }
            for key in open.iter().filter(|key| !current.contains(key.as_str())) {
                exec(
                    c.conn,
                    "UPDATE notices SET state = 'cleared', detail = NULL
                     WHERE dedupe_key = ?1 AND state = 'waiting'",
                    params![key],
                )?;
            }
            crate::messages::prune(c)?;
            mail(c)
        })
    }

    /// Record what became of a message: sent, still waiting, or dropped,
    /// with the reason.
    pub fn mail_result(
        &self,
        notices: &[u64],
        state: NoticeState,
        detail: Option<&str>,
    ) -> Result<()> {
        self.write(|c| {
            let sent_at = (state == NoticeState::Sent).then(|| ms(c.now));
            // One that was cleared while the message was on its way was
            // still said; it does not start waiting again.
            exec(
                c.conn,
                "UPDATE notices SET state = ?1, detail = ?2, sent_at = ?3
                 WHERE id IN (SELECT value FROM json_each(?4))
                   AND (state = 'waiting' OR ?3 IS NOT NULL)",
                params![enum_text(&state)?, detail, sent_at, to_json(notices)?],
            )?;
            Ok(())
        })
    }

    /// The session that submitted `job` read how it ended. Does nothing for
    /// any other session and before the result is known.
    pub fn result_seen(&self, job: &JobId, session: &SessionId) -> Result<()> {
        const UNREAD: &str = "id = ?1 AND session_id = ?2 AND outcome IS NOT NULL
                              AND result_seen_at IS NULL";
        let unread = self.read_single(|c| {
            count(
                c.conn,
                &format!("SELECT COUNT(*) FROM jobs WHERE {UNREAD}"),
                params![job.as_str(), session.as_str()],
            )
        })?;
        if unread == 0 {
            return Ok(());
        }
        self.write_relaxed(|c| {
            exec(
                c.conn,
                &format!("UPDATE jobs SET result_seen_at = ?3 WHERE {UNREAD}"),
                params![job.as_str(), session.as_str(), ms(c.now)],
            )?;
            Ok(())
        })
    }
}
