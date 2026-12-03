//! Named build components use a physical snapshot boundary on the worker.
//! An input includes the exact path or its descendants at component boundaries.
use crate::work::WorkError;
use bella_client::BlockingClient;
use bella_core::api::{JobView, ListJobsQuery};
use bella_core::job::{JobPhase, JobSpec};
use bella_core::snapshot::Manifest;

pub(super) fn includes(root: &str, path: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub fn shared_inputs(
    inputs: &[String],
    recipes: &bella_recipe::RecipeFile,
    selected: &str,
) -> Vec<String> {
    let mut shared = std::collections::BTreeSet::new();
    for other in recipes.recipes.values().filter(|r| r.name != selected) {
        for a in inputs {
            for b in &other.inputs {
                let overlap = if includes(a, b) {
                    b
                } else if includes(b, a) {
                    a
                } else {
                    continue;
                };
                shared.insert(format!("{overlap} ({})", other.name));
            }
        }
    }
    shared.into_iter().collect()
}

pub fn scope(manifest: &mut Manifest, inputs: &[String]) -> Result<(), WorkError> {
    let mut matched = vec![false; inputs.len()];
    for root in &mut manifest.roots {
        root.entries.retain(|entry| {
            let path = if root.mount == "." {
                entry.path().to_owned()
            } else {
                format!("{}/{}", root.mount, entry.path())
            };
            let mut keep = false;
            for (input, seen) in inputs.iter().zip(&mut matched) {
                if includes(input, &path) {
                    *seen = true;
                    keep = true;
                }
            }
            keep
        });
    }
    if let Some(index) = matched.iter().position(|seen| !seen) {
        return Err(WorkError::Local(format!(
            "component input {} matched no captured entry",
            inputs[index]
        )));
    }
    manifest
        .roots
        .retain(|root| root.mount == "." || !root.entries.is_empty());
    manifest
        .validate()
        .map_err(|e| WorkError::Local(format!("invalid component snapshot: {e}")))
}

pub fn cache_context(cacheable: bool, context: Option<&str>) -> Result<Option<String>, String> {
    match (cacheable, context) {
        (false, None) => Ok(None),
        (true, Some(value)) if !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control) => Ok(Some(value.to_owned())),
        (true, _) => Err("cacheable work requires a pinned cache_context of 1 to 256 bytes; use false for changing or unknown external inputs".into()),
        (false, Some(_)) => Err("cache_context requires cacheable=true".into()),
    }
}

// History is advisory. An unavailable read must never turn a successful submission into a retry.
pub fn related(
    client: &BlockingClient,
    project: &str,
    spec: &JobSpec,
    submitted: Option<&JobView>,
    session: Option<&bella_core::api::SessionInfo>,
) -> Vec<String> {
    if spec.recipe == "(ad-hoc)" {
        return Vec::new();
    }
    let jobs = client.jobs(&ListJobsQuery {
        project: Some(project.to_owned()),
        active: Some(true),
        recipe: Some(spec.recipe.clone()),
        limit: Some(50),
        ..Default::default()
    });
    let Ok(jobs) = jobs else {
        return vec!["Active job comparison unavailable.".into()];
    };
    let mut notes = Vec::new();
    for job in jobs
        .iter()
        .filter(|j| {
            j.recipe == spec.recipe
                && j.environment_id.is_none()
                && !j.cancel_requested
                && matches!(
                    j.phase,
                    JobPhase::Queued
                        | JobPhase::Offered
                        | JobPhase::Preparing
                        | JobPhase::Executing
                )
                && submitted.is_none_or(|s| s.id != j.id && j.created_at <= s.created_at)
        })
        .take(3)
    {
        let relation = match submitted {
            Some(new) if new.snapshot_id == job.snapshot_id => "same component snapshot",
            Some(_) => "different component snapshot",
            None => "snapshot comparison pending capture",
        };
        let own = submitted.is_some_and(|s| {
            s.principal_id == job.principal_id
                && s.submission == Some(bella_core::api::SubmissionKind::Created)
        }) && session
            .is_some_and(|s| job.session.as_ref().is_some_and(|other| other.id == s.id));
        let action = if own {
            "Same submitting session. If this revision is obsolete and its consumers have been checked, use cancel_job with its replacement job ID and confirmed_no_consumers=true."
        } else {
            "Ownership or replacement relationship unconfirmed. Inspect or follow this job."
        };
        notes.push(format!("{} ({relation}), snapshot {}, phase {:?}, submitted {}, session {}, worker {}. {action}",job.id,job.snapshot_id,job.phase,crate::output::utc(job.created_at),job.session.as_ref().map(|s|s.id.as_str()).unwrap_or("unknown"),job.current_attempt().map(|a|a.machine_id.as_str()).unwrap_or("unassigned")));
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::Digest;
    use bella_core::snapshot::{Entry, RootManifest};

    fn tree(paths: &[(&str, &str)]) -> Manifest {
        Manifest::new(vec![RootManifest {
            mount: ".".into(),
            entries: paths
                .iter()
                .map(|(p, v)| Entry::File {
                    path: p.to_string(),
                    digest: Digest::of_bytes(v.as_bytes()),
                    size: v.len() as u64,
                    executable: false,
                })
                .collect(),
        }])
    }
    #[test]
    fn scoped_snapshot_ignores_siblings_and_changes_on_shared_content() {
        let inputs = vec!["web".into(), "shared/lock".into()];
        let id = |sibling: &str, lock: &str| {
            let mut m = tree(&[
                ("web/page", "a"),
                ("web-extra/page", sibling),
                ("shared/lock", lock),
            ]);
            scope(&mut m, &inputs).unwrap();
            assert_eq!(m.file_count(), 2);
            m.id()
        };
        assert_eq!(id("a", "1"), id("b", "1"));
        assert_ne!(id("a", "1"), id("a", "2"));
        assert!(scope(&mut tree(&[("web-extra/page", "a")]), &inputs).is_err());
    }
}
