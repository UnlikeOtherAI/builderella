//! Persistent per-worker build caches:
//! * Shared concurrency-safe tool caches (`<work_root>/_caches/tool`) and per-project
//!   shared cache directories (`<work_root>/_caches/project/<project_id>`).
//! * Exclusive per-slot workspace cache pools (`<work_root>/_caches/slots/<project>/<scope>/<name>/slot-N`)
//!   atomically moved into `<workspace>/src/<path>` before steps execute and moved back
//!   after the attempt's containment scope is verified empty, before workspace removal.

use bella_core::job::{CacheMount, CacheScope};
use bella_core::snapshot::validate_rel_path;
use bella_core::{AttemptId, ProjectId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

const CACHES_ROOT: &str = "_caches";
const TOOL_DIR: &str = "tool";
const PROJECT_DIR: &str = "project";
const SLOTS_DIR: &str = "slots";
const LAST_USED_MARKER: &str = ".bella-last-used";

/// Serializable cache slot lease persisted across worker daemon restarts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SavedCacheLease {
    pub name: String,
    pub warm: bool,
    pub workspace_path: PathBuf,
    pub slot_path: PathBuf,
}

#[derive(Clone, Debug)]
struct LeasedMount {
    name: String,
    warm: bool,
    /// Target path inside the attempt's materialized workspace (`<src>/<mount.path>`).
    workspace_path: PathBuf,
    /// Pool slot directory under `<work_root>/_caches/slots/.../slot-N`.
    slot_path: PathBuf,
}

/// Outcome of acquiring declared workspace caches for one attempt.
#[derive(Clone, Debug, Default)]
pub(crate) struct AcquiredCaches {
    /// Cache names whose slot already contained data before steps ran.
    pub warm: Vec<String>,
    /// Cache names whose slot started empty (cold priming run).
    pub cold: Vec<String>,
    /// Absolute paths inside `<src>` currently backed by mounted persistent caches
    /// (excluded from scratch-disk exhaustion checks).
    pub mounted_paths: Vec<PathBuf>,
    /// Non-fatal notes to write to the attempt's system log.
    pub notes: Vec<String>,
}

/// Coordinates persistent cache directories and exclusive slot leases for one worker daemon.
pub(crate) struct WorkspaceCachePool {
    root: PathBuf,
    state: Mutex<PoolState>,
}

#[derive(Default)]
struct PoolState {
    /// Active slot paths leased by running attempts (`slot_path -> attempt_id`).
    leased_slots: HashMap<PathBuf, AttemptId>,
    /// Mounted caches owned by each active attempt.
    by_attempt: BTreeMap<AttemptId, Vec<LeasedMount>>,
}

impl WorkspaceCachePool {
    pub(crate) fn new(work_root: &Path) -> Self {
        Self {
            root: work_root.join(CACHES_ROOT),
            state: Mutex::new(PoolState::default()),
        }
    }

    /// Ensure and return `(shared_tool_cache_dir, shared_project_cache_dir)` for an attempt.
    pub(crate) fn ensure_shared_dirs(&self, project_id: &ProjectId) -> Option<(PathBuf, PathBuf)> {
        let tool = self.root.join(TOOL_DIR);
        let project = self
            .root
            .join(PROJECT_DIR)
            .join(sanitize_key(project_id.as_str()));
        fs::create_dir_all(&tool).ok()?;
        fs::create_dir_all(&project).ok()?;
        Some((tool, project))
    }

    /// Acquire and mount every declared workspace cache for `attempt_id`.
    /// Never fails the attempt: if a mount cannot be placed safely (for example,
    /// tracked source files already exist at that path), logs a note and skips it.
    pub(crate) fn acquire(
        &self,
        attempt_id: &AttemptId,
        project_id: &ProjectId,
        recipe: &str,
        src: &Path,
        mounts: &[CacheMount],
    ) -> AcquiredCaches {
        let mut acquired = AcquiredCaches::default();
        if mounts.is_empty() {
            return acquired;
        }
        let mut leased = Vec::new();
        for mount in mounts {
            let rel = mount.path.strip_suffix('/').unwrap_or(&mount.path);
            if rel.is_empty()
                || rel.contains('\\')
                || rel.contains(':')
                || validate_rel_path(rel).is_err()
            {
                acquired.notes.push(format!(
                    "skipped cache `{}`: invalid relative path `{}`",
                    mount.name, mount.path
                ));
                continue;
            }
            let mut target = src.to_path_buf();
            for component in rel.split('/') {
                target.push(component);
            }
            // Refuse to overwrite tracked source files materialized from the snapshot.
            if let Ok(meta) = fs::symlink_metadata(&target) {
                if !meta.is_dir() || dir_has_entries(&target) {
                    acquired.notes.push(format!(
                        "skipped cache `{}` at `{}`: path already contains files from the snapshot",
                        mount.name, mount.path
                    ));
                    continue;
                }
                let _ = fs::remove_dir(&target);
            }
            if let Some(parent) = target.parent()
                && let Err(error) = fs::create_dir_all(parent)
            {
                acquired.notes.push(format!(
                    "skipped cache `{}`: could not create parent directory: {error}",
                    mount.name
                ));
                continue;
            }

            let scope_dir = match mount.scope {
                CacheScope::Project => "project".to_string(),
                CacheScope::Recipe => format!("recipe-{}", sanitize_key(recipe)),
            };
            let pool_dir = self
                .root
                .join(SLOTS_DIR)
                .join(sanitize_key(project_id.as_str()))
                .join(scope_dir)
                .join(sanitize_key(&mount.name));
            if let Err(error) = fs::create_dir_all(&pool_dir) {
                acquired.notes.push(format!(
                    "skipped cache `{}`: could not create cache pool: {error}",
                    mount.name
                ));
                continue;
            }

            let Some((slot_path, warm)) = self.lease_slot(attempt_id, &pool_dir) else {
                acquired.notes.push(format!(
                    "skipped cache `{}`: could not allocate a cache slot",
                    mount.name
                ));
                continue;
            };

            if let Err(error) = fs::rename(&slot_path, &target) {
                self.unlease_slot(&slot_path);
                acquired.notes.push(format!(
                    "skipped cache `{}`: could not move slot into workspace: {error}",
                    mount.name
                ));
                continue;
            }

            if warm {
                acquired.warm.push(mount.name.clone());
            } else {
                acquired.cold.push(mount.name.clone());
            }
            acquired.mounted_paths.push(target.clone());
            leased.push(LeasedMount {
                name: mount.name.clone(),
                warm,
                workspace_path: target,
                slot_path,
            });
        }

        if !leased.is_empty() {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .by_attempt
                .entry(attempt_id.clone())
                .or_default()
                .extend(leased);
        }
        acquired
    }

    /// Snapshot the active cache slot leases held by `attempt_id` so a
    /// restarted worker can restore them before admitting new work.
    pub(crate) fn saved_leases(&self, attempt_id: &AttemptId) -> Vec<SavedCacheLease> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .by_attempt
            .get(attempt_id)
            .map(|mounts| {
                mounts
                    .iter()
                    .map(|m| SavedCacheLease {
                        name: m.name.clone(),
                        warm: m.warm,
                        workspace_path: m.workspace_path.clone(),
                        slot_path: m.slot_path.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Re-register cache slot leases owned by a resumed attempt after worker
    /// restart so no other attempt steals the slots and cleanup returns them.
    pub(crate) fn restore(
        &self,
        attempt_id: &AttemptId,
        leases: &[SavedCacheLease],
    ) -> AcquiredCaches {
        let mut acquired = AcquiredCaches::default();
        if leases.is_empty() {
            return acquired;
        }
        let mut restored = Vec::with_capacity(leases.len());
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for lease in leases {
            state
                .leased_slots
                .insert(lease.slot_path.clone(), attempt_id.clone());
            if lease.warm {
                acquired.warm.push(lease.name.clone());
            } else {
                acquired.cold.push(lease.name.clone());
            }
            acquired.mounted_paths.push(lease.workspace_path.clone());
            restored.push(LeasedMount {
                name: lease.name.clone(),
                warm: lease.warm,
                workspace_path: lease.workspace_path.clone(),
                slot_path: lease.slot_path.clone(),
            });
        }
        state.by_attempt.insert(attempt_id.clone(), restored);
        acquired
    }

    /// Return mounted workspace caches to their pool slots (when `preserve` is true)
    /// and release all slot leases held by `attempt_id`.
    /// Must run after the attempt's scope is verified empty and before `remove_tree(&workspace)`.
    pub(crate) fn release(&self, attempt_id: &AttemptId, preserve: bool) {
        let mounts = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.by_attempt.remove(attempt_id).unwrap_or_default()
        };
        for mount in mounts {
            if preserve && mount.workspace_path.is_dir() {
                if let Some(parent) = mount.slot_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if mount.slot_path.exists() {
                    let _ = bella_materialize::remove_tree(&mount.slot_path);
                }
                if let Err(error) = fs::rename(&mount.workspace_path, &mount.slot_path) {
                    tracing::warn!(
                        attempt = %attempt_id,
                        from = %mount.workspace_path.display(),
                        to = %mount.slot_path.display(),
                        %error,
                        "could not return workspace cache slot; leaving it for workspace cleanup"
                    );
                } else {
                    let _ = fs::write(mount.slot_path.join(LAST_USED_MARKER), b"");
                }
            }
            self.unlease_slot(&mount.slot_path);
        }
    }

    /// Remove idle cache slots untouched for longer than `retention`.
    pub(crate) fn gc(&self, retention: Duration) {
        let slots_root = self.root.join(SLOTS_DIR);
        if !slots_root.is_dir() {
            return;
        }
        let now = SystemTime::now();
        let mut stack = vec![slots_root];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let is_slot = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("slot-"));
                if !is_slot {
                    stack.push(path);
                    continue;
                }
                let leased = self
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .leased_slots
                    .contains_key(&path);
                if leased {
                    continue;
                }
                let last_used = fs::metadata(path.join(LAST_USED_MARKER))
                    .or_else(|_| fs::metadata(&path))
                    .and_then(|m| m.modified())
                    .ok();
                if let Some(at) = last_used
                    && now.duration_since(at).unwrap_or(Duration::ZERO) >= retention
                {
                    let _ = bella_materialize::remove_tree(&path);
                }
            }
        }
    }

    fn lease_slot(&self, attempt_id: &AttemptId, pool_dir: &Path) -> Option<(PathBuf, bool)> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut existing: Vec<(u32, PathBuf, bool)> = Vec::new();
        if let Ok(entries) = fs::read_dir(pool_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(num) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("slot-"))
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                if state.leased_slots.contains_key(&path) {
                    continue;
                }
                let warm = slot_is_warm(&path);
                existing.push((num, path, warm));
            }
        }
        // Prefer an existing warm slot (lowest index) to maximize cache hits.
        existing.sort_by_key(|(num, _, warm)| (!warm, *num));
        if let Some((_, path, warm)) = existing.into_iter().next() {
            state.leased_slots.insert(path.clone(), attempt_id.clone());
            return Some((path, warm));
        }

        // All existing slots are in use (or none exist yet): allocate the lowest free index.
        let mut idx = 0u32;
        loop {
            let candidate = pool_dir.join(format!("slot-{idx}"));
            if !state.leased_slots.contains_key(&candidate) && !candidate.exists() {
                fs::create_dir_all(&candidate).ok()?;
                state
                    .leased_slots
                    .insert(candidate.clone(), attempt_id.clone());
                return Some((candidate, false));
            }
            idx = idx.checked_add(1)?;
        }
    }

    fn unlease_slot(&self, slot_path: &Path) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.leased_slots.remove(slot_path);
    }
}

fn sanitize_key(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "_default".to_string()
    } else {
        clean
    }
}

fn dir_has_entries(dir: &Path) -> bool {
    fs::read_dir(dir)
        .ok()
        .and_then(|mut it| it.next())
        .is_some()
}

fn slot_is_warm(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry.file_name() != LAST_USED_MARKER {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_then_warm_reuse_and_concurrent_slot_isolation() {
        let work = tempfile::tempdir().unwrap();
        let pool = WorkspaceCachePool::new(work.path());
        let project = ProjectId::derive(b"nessie");
        let mounts = vec![CacheMount {
            name: "cargo-target".into(),
            path: "target".into(),
            scope: CacheScope::Project,
        }];

        // Attempt 1: cold cache, populates a build artifact.
        let a1 = AttemptId::derive(b"att1");
        let src1 = work.path().join("ws1/src");
        fs::create_dir_all(&src1).unwrap();
        let acq1 = pool.acquire(&a1, &project, "check", &src1, &mounts);
        assert!(acq1.warm.is_empty());
        assert_eq!(acq1.cold, vec!["cargo-target"]);
        fs::write(src1.join("target/lib.rlib"), b"compiled").unwrap();

        // Attempt 2 running concurrently gets an isolated second slot (also cold).
        let a2 = AttemptId::derive(b"att2");
        let src2 = work.path().join("ws2/src");
        fs::create_dir_all(&src2).unwrap();
        let acq2 = pool.acquire(&a2, &project, "check", &src2, &mounts);
        assert!(acq2.warm.is_empty());
        assert_eq!(acq2.cold, vec!["cargo-target"]);
        assert!(!src2.join("target/lib.rlib").exists());

        // Release attempt 1 preserving its cache; attempt 3 picks up the warm slot.
        pool.release(&a1, true);
        assert!(!src1.join("target").exists());

        let a3 = AttemptId::derive(b"att3");
        let src3 = work.path().join("ws3/src");
        fs::create_dir_all(&src3).unwrap();
        let acq3 = pool.acquire(&a3, &project, "check", &src3, &mounts);
        assert_eq!(acq3.warm, vec!["cargo-target"]);
        assert!(acq3.cold.is_empty());
        assert_eq!(fs::read(src3.join("target/lib.rlib")).unwrap(), b"compiled");

        pool.release(&a2, false);
        pool.release(&a3, true);
    }

    #[test]
    fn tracked_files_at_cache_path_are_never_clobbered() {
        let work = tempfile::tempdir().unwrap();
        let pool = WorkspaceCachePool::new(work.path());
        let project = ProjectId::derive(b"proj");
        let a1 = AttemptId::derive(b"att1");
        let src = work.path().join("ws/src");
        fs::create_dir_all(src.join("cache_dir")).unwrap();
        fs::write(src.join("cache_dir/tracked.txt"), b"keep me").unwrap();

        let acq = pool.acquire(
            &a1,
            &project,
            "build",
            &src,
            &[CacheMount {
                name: "build".into(),
                path: "cache_dir".into(),
                scope: CacheScope::Project,
            }],
        );
        assert!(acq.warm.is_empty() && acq.cold.is_empty());
        assert_eq!(acq.notes.len(), 1);
        assert_eq!(
            fs::read(src.join("cache_dir/tracked.txt")).unwrap(),
            b"keep me"
        );
    }
}
