//! Named build components use a physical snapshot boundary on the worker.
//! An input includes the exact path or its descendants at component boundaries.
use crate::work::WorkError;
use bella_client::BlockingClient;
use bella_core::api::{JobView, ListJobsQuery};
use bella_core::job::{JobPhase, JobSpec};
use bella_core::snapshot::{Manifest, RootManifest};
use std::borrow::Cow;
use std::collections::HashMap;

pub(super) fn includes(root: &str, path: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Fast prefix index over declared component input paths.
///
/// Indexes exact input strings in a hash table so membership tests run in
/// `O(path depth)` with zero allocations instead of scanning inputs linearly,
/// and records every input that matched at least one entry.
pub struct InputMatcher<'a> {
    /// Maps an input string to its first original index in `inputs`.
    exact: HashMap<&'a str, usize>,
    /// Linked list of duplicate original indices sharing the same input string.
    dup_next: Vec<Option<usize>>,
    /// Byte length of the longest declared input.
    max_len: usize,
}

impl<'a> InputMatcher<'a> {
    pub fn new(inputs: &'a [String]) -> Self {
        let mut exact = HashMap::with_capacity(inputs.len());
        let mut dup_next = vec![None; inputs.len()];
        let mut max_len = 0usize;
        for (i, s) in inputs.iter().enumerate() {
            let s = s.as_str();
            max_len = max_len.max(s.len());
            if let Some(prev) = exact.insert(s, i) {
                dup_next[i] = Some(prev);
            }
        }
        Self {
            exact,
            dup_next,
            max_len,
        }
    }

    #[inline]
    fn mark(&self, mut idx: usize, matched: &mut [bool]) {
        loop {
            matched[idx] = true;
            match self.dup_next[idx] {
                Some(prev) => idx = prev,
                None => break,
            }
        }
    }

    /// Returns whether `path` is covered by at least one input, marking every
    /// matching input in `matched`.
    #[inline]
    pub fn check(&self, path: &str, matched: &mut [bool]) -> bool {
        if self.exact.is_empty() {
            return false;
        }
        let mut keep = false;
        let bytes = path.as_bytes();
        let limit = bytes.len().min(self.max_len + 1);
        for (i, &b) in bytes[..limit].iter().enumerate() {
            if b == b'/'
                && i <= self.max_len
                && let Some(&idx) = self.exact.get(&path[..i])
            {
                self.mark(idx, matched);
                keep = true;
            }
        }
        if path.len() <= self.max_len
            && let Some(&idx) = self.exact.get(path)
        {
            self.mark(idx, matched);
            keep = true;
        }
        keep
    }

    /// Returns whether `path` is covered by any input (without tracking coverage).
    #[inline]
    pub fn matches(&self, path: &str) -> bool {
        if self.exact.is_empty() {
            return false;
        }
        if path.len() <= self.max_len && self.exact.contains_key(path) {
            return true;
        }
        let bytes = path.as_bytes();
        let limit = bytes.len().min(self.max_len + 1);
        for (i, &b) in bytes[..limit].iter().enumerate() {
            if b == b'/' && i <= self.max_len && self.exact.contains_key(&path[..i]) {
                return true;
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
            // form contiguous ranges found via O(log N) binary search.
            let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(inputs.len() * 2);
            let mut slash = String::new();
            for (orig_idx, prefix) in inputs.iter().enumerate() {
                if let Ok(idx) = root.entries.binary_search_by(|e| e.path().cmp(prefix)) {
                    matched[orig_idx] = true;
                    ranges.push((idx, idx + 1));
                }
                slash.clear();
                slash.reserve(prefix.len() + 1);
                slash.push_str(prefix);
                slash.push('/');
                let start = root.entries.partition_point(|e| e.path() < slash.as_str());
                let len =
                    root.entries[start..].partition_point(|e| e.path().starts_with(slash.as_str()));
                if len > 0 {
                    matched[orig_idx] = true;
                    ranges.push((start, start + len));
                }
            }
            if !ranges.is_empty() {
                ranges.sort_unstable_by_key(|&(start, _)| start);
                let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
                let mut total = 0usize;
                for (start, end) in ranges {
                    if let Some(last) = merged.last_mut()
                        && start <= last.1
                    {
                        if end > last.1 {
                            total += end - last.1;
                            last.1 = end;
                        }
                    } else {
                        total += end - start;
                        merged.push((start, end));
                    }
                }
                entries.reserve(total);
                for (start, end) in merged {
                    entries.extend_from_slice(&root.entries[start..end]);
                }
            }
        } else {
            let matcher = non_dot_matcher.get_or_insert_with(|| InputMatcher::new(inputs));
            let mut path_buf = String::new();
            for entry in &root.entries {
                path_buf.clear();
                path_buf.push_str(&root.mount);
                path_buf.push('/');
                path_buf.push_str(entry.path());
                if matcher.check(&path_buf, &mut matched) {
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
    related_from_jobs(&jobs, spec, submitted, session)
}

pub fn related_from_jobs(
    jobs: &[JobView],
    spec: &JobSpec,
    submitted: Option<&JobView>,
    session: Option<&bella_core::api::SessionInfo>,
) -> Vec<String> {
    if spec.recipe == "(ad-hoc)" {
        return Vec::new();
    }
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
