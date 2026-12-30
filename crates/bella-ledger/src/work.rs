//! Identity is independent of who is running the work. Profiles are shared
//! within a project. Suggestions about replacing jobs additionally require
//! the same owner, and compare submissions in ledger order.
use crate::db::to_json;
use crate::{JobWarningSummary, Result};
use bella_core::api::SessionInfo;
use bella_core::job::{AD_HOC_RECIPE, JobPhase, JobSpec, is_ad_hoc_recipe};
use bella_core::{Digest, JobId, PrincipalId, ProjectId, UnixMillis};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkIdentity {
    pub(crate) project: ProjectId,
    pub(crate) key: String,
    ad_hoc: bool,
}

impl WorkIdentity {
    pub fn of(project: &ProjectId, spec: &JobSpec) -> Result<Self> {
        Ok(Self {
            project: project.clone(),
            key: Work::of(spec)?.key,
            ad_hoc: spec.is_ad_hoc(),
        })
    }

    pub fn project(&self) -> &ProjectId {
        &self.project
    }

    pub fn is_ad_hoc(&self) -> bool {
        self.ad_hoc
    }

    fn stored(job: &JobWarningSummary) -> Option<Self> {
        let key = if is_ad_hoc_recipe(&job.recipe) {
            // Never group commands on a missing signature.
            job.work_key.as_deref().filter(|key| !key.is_empty())?
        } else {
            &job.recipe
        };
        Some(Self {
            project: job.project_id.clone(),
            key: key.to_owned(),
            ad_hoc: is_ad_hoc_recipe(&job.recipe),
        })
    }
}

/// The exact encoding already stored in jobs.work_key and the failure index.
/// Placement, origin and the top-level reservation are not part of the steps.
pub(crate) struct Work {
    pub key: String,
    pub recipe: String,
}

impl Work {
    pub fn of(spec: &JobSpec) -> Result<Self> {
        if !spec.is_ad_hoc() {
            return Ok(Self {
                key: spec.recipe.clone(),
                recipe: spec.recipe.clone(),
            });
        }
        let steps = to_json(&spec.steps)?;
        Ok(Self {
            key: format!("{AD_HOC_RECIPE}:{}", Digest::of_bytes(steps.as_bytes())),
            recipe: spec.recipe.clone(),
        })
    }

    pub fn noun(&self) -> String {
        if self.command_key().is_some() {
            "this command".into()
        } else {
            format!("`{}`", self.recipe)
        }
    }

    pub fn command_key(&self) -> Option<&str> {
        is_ad_hoc_recipe(&self.recipe).then_some(&self.key)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Owner<'a> {
    Thread(&'a str),
    Session(&'a str),
    Principal(&'a PrincipalId),
}

impl<'a> Owner<'a> {
    pub fn of(session: Option<&'a SessionInfo>, principal: &'a PrincipalId) -> Self {
        if let Some(session) = session {
            if let Some(thread) = session
                .thread_ref
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Self::Thread(thread);
            }
            return Self::Session(session.id.as_str());
        }
        Self::Principal(principal)
    }
}

impl JobWarningSummary {
    pub fn order(&self) -> (u64, UnixMillis, &JobId) {
        (self.submit_seq, self.created_at, &self.id)
    }

    pub fn queued(&self) -> bool {
        self.phase == JobPhase::Queued
    }
}

/// The newest submission is the reference for the whole group, including
/// A -> B -> A. A previous A is not superseded by B in that case.
pub struct Group<'a> {
    pub work: WorkIdentity,
    pub owner: Owner<'a>,
    pub newest: &'a JobWarningSummary,
    pub earlier: Vec<&'a JobWarningSummary>,
}

impl<'a> Group<'a> {
    pub fn older_snapshots(&self) -> impl Iterator<Item = &'a JobWarningSummary> + '_ {
        self.earlier
            .iter()
            .copied()
            .filter(|r| r.snapshot_id != self.newest.snapshot_id)
    }

    pub fn queued_backlog(&self) -> Vec<&'a JobWarningSummary> {
        // A batch of a single named recipe may also have queued duplicates.
        let duplicates = self.newest.queued()
            && !self.work.is_ad_hoc()
            && self.older_snapshots().next().is_none();
        self.earlier
            .iter()
            .copied()
            .filter(|r| r.queued() && (r.snapshot_id != self.newest.snapshot_id || duplicates))
            .collect()
    }
}

pub fn group_runs<'a>(items: impl IntoIterator<Item = &'a JobWarningSummary>) -> Vec<Group<'a>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for job in items {
        if job.cancel_requested
            || job.is_environment
            || !matches!(
                job.phase,
                JobPhase::Queued | JobPhase::Offered | JobPhase::Preparing | JobPhase::Executing
            )
        {
            continue;
        }
        let Some(work) = WorkIdentity::stored(job) else {
            continue;
        };
        let owner = Owner::of(job.session.as_ref(), &job.principal_id);
        groups.entry((work, owner)).or_default().push(job);
    }
    groups
        .into_iter()
        .filter_map(|((work, owner), mut runs)| {
            runs.sort_by_key(|job| job.order());
            let newest = runs.pop()?;
            Some(Group {
                work,
                owner,
                newest,
                earlier: runs,
            })
        })
        .collect()
}
