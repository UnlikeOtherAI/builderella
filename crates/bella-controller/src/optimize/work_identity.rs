//! The ledger groups active and queued runs by the same work and owner.
//! A project-level summary is informational only. Sibling recipes do not
//! supersede one another, even if they came from different snapshots.
use bella_core::{JobId, ProjectId};
use bella_ledger::JobWarningSummary;
use bella_ledger::work::{Owner, group_runs};
use std::collections::BTreeMap;

pub(super) const PROJECT_BACKLOG_THRESHOLD: usize = 5;

pub(super) enum Scope<'a> {
    Recipe(&'a str),
    Project { recipes: usize },
}

pub(super) struct Backlog<'a> {
    pub project: &'a str,
    pub scope: Scope<'a>,
    pub total: usize,
    pub earlier: Vec<&'a JobWarningSummary>,
}

pub(super) fn backlogs<'a>(
    queued: &'a [JobWarningSummary],
    target: Option<&JobId>,
) -> Vec<Backlog<'a>> {
    let mut projects: BTreeMap<(ProjectId, Owner<'a>), Vec<&'a JobWarningSummary>> =
        BTreeMap::new();
    let mut result = Vec::new();
    for group in group_runs(queued) {
        let waiting = group
            .earlier
            .iter()
            .copied()
            .chain([group.newest])
            .filter(|job| job.queued());
        let total = waiting.clone().count();
        if total == 0 {
            continue;
        }
        if !group.work.is_ad_hoc() {
            let project = projects
                .entry((group.work.project().clone(), group.owner))
                .or_default();
            project.extend(waiting);
        }
        if target
            .is_some_and(|id| &group.newest.id != id && !group.earlier.iter().any(|r| &r.id == id))
        {
            continue;
        }
        let earlier = group.queued_backlog();
        if !earlier.is_empty() {
            result.push(Backlog {
                project: &group.newest.project_name,
                scope: Scope::Recipe(if group.work.is_ad_hoc() {
                    "ad-hoc"
                } else {
                    &group.newest.recipe
                }),
                total,
                earlier,
            });
        }
    }
    for mut runs in projects.into_values() {
        if runs.len() < PROJECT_BACKLOG_THRESHOLD
            || target.is_some_and(|id| !runs.iter().any(|r| &r.id == id))
        {
            continue;
        }
        let recipes = runs
            .iter()
            .map(|r| &r.recipe)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        if recipes < 2 {
            continue;
        }
        runs.sort_by_key(|r| r.order());
        let Some(&latest) = runs.last() else { continue };
        let total = runs.len();
        runs.retain(|run| run.snapshot_id != latest.snapshot_id);
        if !runs.is_empty() {
            result.push(Backlog {
                project: &latest.project_name,
                scope: Scope::Project { recipes },
                total,
                earlier: runs,
            });
        }
    }
    result
}
