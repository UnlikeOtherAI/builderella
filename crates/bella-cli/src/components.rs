//! Named build components use a physical snapshot boundary on the worker.
//! An input includes the exact path or its descendants at component boundaries.
use crate::work::WorkError;
use bella_client::BlockingClient;
use bella_core::api::{JobView, ListJobsQuery};
use bella_core::job::{JobPhase, JobSpec};
use bella_core::snapshot::{Manifest, RootManifest};
use std::borrow::Cow;

pub(super) fn includes(root: &str, path: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Fast prefix index over declared component input paths.
///
/// Sorts inputs once so membership tests run in `O(log I)` via binary search
/// instead of scanning every input linearly, and records which inputs matched
/// at least one entry.
pub struct InputMatcher<'a> {
    /// `(input_str, original_index)` sorted lexicographically.
    sorted: Vec<(&'a str, usize)>,
}

impl<'a> InputMatcher<'a> {
    pub fn new(inputs: &'a [String]) -> Self {
        let mut sorted: Vec<(&'a str, usize)> = inputs
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
        Self { sorted }
    }

    /// Returns whether `path` is covered by at least one input, marking every
    /// matching input in `matched`.
    #[inline]
    pub fn check(&self, path: &str, matched: &mut [bool]) -> bool {
        // Binary search for the first input strictly greater than `path`.
        // Any prefix of `path` must appear before `pos` in lexicographic order.
        let pos = self.sorted.partition_point(|(inp, _)| *inp <= path);
        let mut keep = false;
        // Walk backwards only while the input could still be a prefix of `path`.
        // Because inputs can nest (e.g. `a` and `a/b`), keep checking matching
        // ancestors, stopping as soon as the first path segment differs.
        let mut i = pos;
        while i > 0 {
            i -= 1;
            let (inp, orig_idx) = self.sorted[i];
            if includes(inp, path) {
                matched[orig_idx] = true;
                keep = true;
            } else {
                // If `inp` shares no common prefix with `path` at the first byte
                // where they differ, an earlier lexicographic string can only be
                // a prefix of `path` if `inp` itself started with a shorter prefix
                // of `path` (e.g., `a/b/c` vs `a/b-other` when `a` is earlier).
                // Stop once `inp` does not start with the first byte of `path`.
                let first_diff = inp
                    .as_bytes()
                    .iter()
                    .zip(path.as_bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                if first_diff == 0 {
                    break;
                }
            }
        }
        keep
    }

    /// Returns whether `path` is covered by any input (without tracking coverage).
    #[inline]
    pub fn matches(&self, path: &str) -> bool {
        let pos = self.sorted.partition_point(|(inp, _)| *inp <= path);
        let mut i = pos;
        while i > 0 {
            i -= 1;
            let (inp, _) = self.sorted[i];
            if includes(inp, path) {
                return true;
            }
            if inp.as_bytes().first() != path.as_bytes().first() {
                break;
            }
        }
        false
    }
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
    let matcher = InputMatcher::new(inputs);
    let mut matched = vec![false; inputs.len()];
    for root in &mut manifest.roots {
        let is_dot = root.mount == ".";
        root.entries.retain(|entry| {
            let path: Cow<'_, str> = if is_dot {
                Cow::Borrowed(entry.path())
            } else {
                Cow::Owned(format!("{}/{}", root.mount, entry.path()))
            };
            matcher.check(&path, &mut matched)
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

/// Build a scoped manifest directly from `&Manifest` without scanning or
/// cloning non-matching entries.
pub fn scope_from(source: &Manifest, inputs: &[String]) -> Result<Manifest, WorkError> {
    let mut matched = vec![false; inputs.len()];
    let mut roots = Vec::with_capacity(source.roots.len());
    let mut non_dot_matcher: Option<InputMatcher<'_>> = None;

    for root in &source.roots {
        let is_dot = root.mount == ".";
        let mut entries = Vec::new();
        if is_dot {
            // `root.entries` is sorted lexicographically by `entry.path()`, so
            // for each input `p` both exact match `p` and descendants `p/...`
            // form contiguous slices found via O(log N) binary search.
            let mut indices: Vec<usize> = Vec::new();
            let mut sorted = true;
            let mut last = 0usize;
            for (orig_idx, prefix) in inputs.iter().enumerate() {
                if let Ok(idx) = root.entries.binary_search_by(|e| e.path().cmp(prefix)) {
                    matched[orig_idx] = true;
                    if !indices.is_empty() && idx <= last {
                        sorted = false;
                    }
                    last = idx;
                    indices.push(idx);
                }
                let mut slash = String::with_capacity(prefix.len() + 1);
                slash.push_str(prefix);
                slash.push('/');
                let start = root.entries.partition_point(|e| e.path() < slash.as_str());
                let mut i = start;
                while i < root.entries.len() && root.entries[i].path().starts_with(slash.as_str()) {
                    matched[orig_idx] = true;
                    if !indices.is_empty() && i <= last {
                        sorted = false;
                    }
                    last = i;
                    indices.push(i);
                    i += 1;
                }
            }
            if !sorted {
                indices.sort_unstable();
                indices.dedup();
            }
            entries.reserve(indices.len());
            for idx in indices {
                entries.push(root.entries[idx].clone());
            }
        } else {
            let matcher = non_dot_matcher.get_or_insert_with(|| InputMatcher::new(inputs));
            for entry in &root.entries {
                let path = format!("{}/{}", root.mount, entry.path());
                if matcher.check(&path, &mut matched) {
                    entries.push(entry.clone());
                }
            }
        }
        if is_dot || !entries.is_empty() {
            roots.push(RootManifest {
                mount: root.mount.clone(),
                entries,
            });
        }
    }
    if let Some(index) = matched.iter().position(|seen| !seen) {
        return Err(WorkError::Local(format!(
            "component input {} matched no captured entry",
            inputs[index]
        )));
    }
    let manifest = Manifest {
        version: source.version,
        roots,
    };
    manifest
        .validate()
        .map_err(|e| WorkError::Local(format!("invalid component snapshot: {e}")))?;
    Ok(manifest)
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
