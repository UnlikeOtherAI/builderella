//! Presentation for queued work and read-only pin alternatives.
use super::work_identity::{Backlog, Scope, backlogs};
use crate::warnings;
use bella_core::api::{
    JobView, OptimizationCode, OptimizationHint, OptimizationSeverity, Warning, WarningCode,
    WarningScope,
};
use bella_core::job::JobPhase;
use bella_core::platform::PlacementChoice;
use bella_core::{JobId, UnixMillis};
use bella_ledger::{JobWarningSummary, LedgerError};
use std::sync::Arc;

const INLINE_JOB_IDS: usize = 5;

pub(crate) fn queue_backlog_items(
    queued: &[JobWarningSummary],
    now: UnixMillis,
) -> (Vec<OptimizationHint>, Vec<Warning>) {
    scoped_backlog(queued, None, now)
}

pub(crate) fn queue_backlog_for_job(
    queued: &[JobWarningSummary],
    job: &JobView,
    now: UnixMillis,
) -> Vec<OptimizationHint> {
    scoped_backlog(queued, Some(&job.id), now).0
}

pub(crate) fn scoped_backlog(
    queued: &[JobWarningSummary],
    target: Option<&JobId>,
    now: UnixMillis,
) -> (Vec<OptimizationHint>, Vec<Warning>) {
    backlogs(queued, target)
        .into_iter()
        .filter_map(|group| describe(group, now))
        .unzip()
}

fn describe(group: Backlog<'_>, now: UnixMillis) -> Option<(OptimizationHint, Warning)> {
    let since = group.earlier.iter().map(|run| run.queued_at).min()?;
    let age = warnings::duration(now.since(since));
    let (title, label) = match group.scope {
        Scope::Recipe(recipe) => (
            format!("Queue backlog: {} / {recipe}", group.project),
            if group.total == 1 {
                format!("one queued `{recipe}` job and a newer active submission")
            } else {
                format!("{} queued `{recipe}` jobs", group.total)
            },
        ),
        Scope::Project { recipes } => (
            format!("Project queue backlog: {}", group.project),
            format!("{} jobs queued across {recipes} recipes", group.total),
        ),
    };
    let jobs: Vec<JobId> = group.earlier.iter().map(|run| run.id.clone()).collect();
    let message = format!(
        "Project `{}` has {label}. The longest wait among the earlier jobs is {age}. Review {}.",
        group.project,
        format_job_list(&jobs)
    );
    let action = "Check which jobs are still needed. Use cancel_job (`bella cancel <id>`) only for obsolete work. Builderella leaves cancellation to you.".to_string();
    let hint = OptimizationHint {
        code: OptimizationCode::ProjectQueueBacklog,
        severity: OptimizationSeverity::Warning,
        title,
        message: message.clone(),
        action: Some(action.clone()),
        related_jobs: jobs.clone(),
    };
    let warning = Warning {
        scope: WarningScope::Fleet,
        code: WarningCode::ProjectQueueBacklog,
        message,
        fix: Some(action),
        jobs,
        machines: Vec::new(),
        since: Some(since),
    };
    Some((hint, warning))
}

pub(super) fn pin(job: &JobView) -> Option<OptimizationHint> {
    let machine = job
        .spec
        .as_ref()
        .and_then(|spec| match &spec.placement {
            PlacementChoice::Machine { machine } => Some(machine.as_str()),
            _ => None,
        })
        .or(job.pinned_machine.as_deref())?;
    Some(OptimizationHint {
        code: OptimizationCode::SingleHostPin,
        severity: OptimizationSeverity::Warning,
        title: "Pinned to one machine".into(),
        message: format!("Only machine `{machine}` can take this submission."),
        action: (job.phase == JobPhase::Queued).then(|| format!(
            "Run `bella explain {}` (explain_queue over MCP) to check whether removing the pin would open other workers.",
            job.id
        )),
        related_jobs: Vec::new(),
    })
}

fn format_job_list(ids: &[JobId]) -> String {
    let mut out = ids
        .iter()
        .take(INLINE_JOB_IDS)
        .map(JobId::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if ids.len() > INLINE_JOB_IDS {
        out.push_str(&format!(" and {} more", ids.len() - INLINE_JOB_IDS));
    }
    out
}

pub(crate) fn unpin_suggestion(
    ledger: &bella_ledger::Ledger,
    state: &bella_scheduler::FleetState,
    id: &JobId,
) -> Result<Option<String>, LedgerError> {
    let Some(queued) = state.queue.iter().find(|job| job.id == *id) else {
        return Ok(None);
    };
    let PlacementChoice::Machine { machine } = &queued.spec.placement else {
        return Ok(None);
    };
    let Some(placement) = ledger.default_unpinned_placement(&queued.spec)? else {
        return Ok(None);
    };
    let mut unpinned = queued.clone();
    Arc::make_mut(&mut unpinned.spec).placement = placement;
    let pinned = state
        .machines
        .iter()
        .find(|candidate| candidate.id.as_str() == machine)
        .or_else(|| {
            state
                .machines
                .iter()
                .find(|candidate| candidate.name == *machine)
        })
        .map(|candidate| &candidate.id);
    let mut temporarily_blocked = false;
    for (machine_id, verdict) in bella_scheduler::evaluate(state, &unpinned) {
        if pinned == Some(&machine_id) {
            continue;
        }
        match verdict {
            Ok(()) => {
                return Ok(Some(
                    "Another worker can fit this job. Consider removing the pin if the work can run on another host.".into(),
                ));
            }
            Err(blocker) => temporarily_blocked |= !blocker.permanent,
        }
    }
    Ok(Some(if temporarily_blocked {
        "Removing the pin would add workers that are temporarily unavailable.".into()
    } else {
        "Removing the pin would leave this job without another compatible worker.".into()
    }))
}
