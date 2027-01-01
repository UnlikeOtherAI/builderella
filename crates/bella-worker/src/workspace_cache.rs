//! Persistent per-worker build caches:
//! * Shared concurrency-safe tool caches (`<work_root>/_caches/tool`) and per-project
//!   shared cache directories (`<work_root>/_caches/project/<project_id>`).
//! * Exclusive per-slot workspace cache pools (`<work_root>/_caches/slots/<project>/<scope>/<name>/slot-N`)
//!   atomically moved into `<workspace>/src/<path>` before steps execute and moved back
//!   after the attempt's containment scope is verified empty, before workspace removal.
//! * Exclusive fixed-path cache slots (`<work_root>/_caches/f/<hash>/sN`) kept at a
//!   short, stable canonical absolute path across attempts (for absolute-path build
//!   tools like Unreal UBT, CMake, or Xcode), exposed via `BELLA_CACHE_<NAME>` / `env`
//!   and optionally linked into `<workspace>/src/<path>` via junction/symlink.

use bella_core::job::{CacheMount, CacheMountMode, CacheScope};
use bella_core::snapshot::validate_rel_path;
use bella_core::{AttemptId, Digest, ProjectId};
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
const FIXED_DIR: &str = "f";
const LAST_USED_MARKER: &str = ".bella-last-used";
const EVICTING_PREFIX: &str = ".evicting-";
/// Maximum cleanup passes a `Move` cache slot stays leased while waiting for a
/// transient Windows lock (`os error 5/32/33`) to clear before falling back to
/// workspace removal. Prevents a broken cache destination from wedging cleanup.
const MAX_SLOT_RETURN_PASSES: u8 = 2;
/// Retention cap for CocoaPods `Pods/External` cache entries.
///
/// CocoaPods hashes local/path podspecs using the attempt's unique workspace
/// path (`<work_root>/<short_attempt_id>/...`), so every iOS build writes a
/// fresh copy under `CP_HOME_DIR/cache/Pods/External/<Pod>/<hash>` that no
/// subsequent attempt can ever hit again. Pruning entries older than two hours
/// keeps any in-flight `pod install` untouched while preventing unbounded disk
/// growth, and leaves versioned `Pods/Release` and `repos` intact.
const COCOAPODS_EXTERNAL_RETENTION: Duration = Duration::from_secs(2 * 60 * 60);

/// Serializable cache slot lease persisted across worker daemon restarts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SavedCacheLease {
    pub name: String,
    pub warm: bool,
    #[serde(default)]
    pub mode: CacheMountMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<PathBuf>,
    pub slot_path: PathBuf,
}

#[derive(Clone, Debug)]
struct LeasedMount {
    name: String,
    warm: bool,
    mode: CacheMountMode,
    /// Target path inside the attempt's materialized workspace (`<src>/<mount.path>`),
    /// if the cache was moved or linked into the workspace.
    workspace_path: Option<PathBuf>,
    /// Pool slot directory under `<work_root>/_caches/...`.
    slot_path: PathBuf,
    /// Prior cleanup passes on which returning this `Move` slot hit a transient
    /// OS busy error and was deferred so the warm cache would not be destroyed.
    return_failures: u8,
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
    /// Environment variables pointing steps at acquired caches
    /// (`BELLA_CACHE_<UPPER_NAME>` plus any custom `mount.env`).
    pub env_vars: BTreeMap<String, PathBuf>,
    /// Non-fatal notes to write to the attempt's system log.
    pub notes: Vec<String>,
}

/// Summary of a disk-pressure workspace cache eviction pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DiskEvictionReport {
    pub slots_removed: usize,
    pub cocoapods_removed: usize,
}

impl DiskEvictionReport {
    pub(crate) fn any_removed(self) -> bool {
        self.slots_removed > 0 || self.cocoapods_removed > 0
    }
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
            let scope_dir = match mount.scope {
                CacheScope::Project => "project".to_string(),
                CacheScope::Recipe => format!("recipe-{}", sanitize_key(recipe)),
            };
            let rel = mount.path.strip_suffix('/').unwrap_or(&mount.path);
            let needs_workspace_target = mount.mode == CacheMountMode::Move || !rel.is_empty();
            let target = if needs_workspace_target {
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
                Some(target)
            } else {
                None
            };

            let (pool_dir, slot_prefix) = match mount.mode {
                CacheMountMode::Move => (
                    self.root
                        .join(SLOTS_DIR)
                        .join(sanitize_key(project_id.as_str()))
                        .join(&scope_dir)
                        .join(sanitize_key(&mount.name)),
                    "slot-",
                ),
                CacheMountMode::Fixed => {
                    // Compact deterministic directory keeps Windows paths well
                    // below MAX_PATH for deep Unreal/CMake build trees.
                    let key = Digest::of_bytes(
                        format!("{}\0{}\0{}", project_id.as_str(), scope_dir, mount.name)
                            .as_bytes(),
                    );
                    let short = &key.as_str()[..12];
                    (self.root.join(FIXED_DIR).join(short), "s")
                }
            };
            if let Err(error) = fs::create_dir_all(&pool_dir) {
                acquired.notes.push(format!(
                    "skipped cache `{}`: could not create cache pool: {error}",
                    mount.name
                ));
                continue;
            }

            let Some((slot_path, warm)) = self.lease_slot(attempt_id, &pool_dir, slot_prefix)
            else {
                acquired.notes.push(format!(
                    "skipped cache `{}`: could not allocate a cache slot",
                    mount.name
                ));
                continue;
            };

            let exposed_path = match mount.mode {
                CacheMountMode::Move => {
                    let target = target.as_ref().expect("move cache requires workspace path");
                    if let Err(error) = retry_windows_busy_fs(|| fs::rename(&slot_path, target)) {
                        self.unlease_slot(&slot_path);
                        acquired.notes.push(format!(
                            "skipped cache `{}`: could not move slot into workspace: {error}",
                            mount.name
                        ));
                        continue;
                    }
                    acquired.mounted_paths.push(target.clone());
                    target.clone()
                }
                CacheMountMode::Fixed => {
                    if let Some(target) = target.as_ref() {
                        if let Err(error) = create_dir_link(target, &slot_path) {
                            self.unlease_slot(&slot_path);
                            acquired.notes.push(format!(
                                "skipped cache `{}`: could not link fixed slot into workspace: {error}",
                                mount.name
                            ));
                            continue;
                        }
                        acquired.mounted_paths.push(target.clone());
                    }
                    slot_path.clone()
                }
            };

            acquired
                .env_vars
                .insert(cache_env_key(&mount.name), exposed_path.clone());
            if let Some(custom_env) = &mount.env {
                acquired.env_vars.insert(custom_env.clone(), exposed_path);
            }

            if warm {
                acquired.warm.push(mount.name.clone());
            } else {
                acquired.cold.push(mount.name.clone());
            }
            leased.push(LeasedMount {
                name: mount.name.clone(),
                warm,
                mode: mount.mode,
                workspace_path: target,
                slot_path,
                return_failures: 0,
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
                        mode: m.mode,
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
        mounts: &[CacheMount],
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
            if let Some(workspace_path) = &lease.workspace_path {
                acquired.mounted_paths.push(workspace_path.clone());
            }
            let exposed_path = match lease.mode {
                CacheMountMode::Move => lease
                    .workspace_path
                    .as_ref()
                    .unwrap_or(&lease.slot_path)
                    .clone(),
                CacheMountMode::Fixed => lease.slot_path.clone(),
            };
            acquired
                .env_vars
                .insert(cache_env_key(&lease.name), exposed_path.clone());
            if let Some(custom_env) = mounts
                .iter()
                .find(|m| m.name == lease.name)
                .and_then(|m| m.env.as_ref())
            {
                acquired.env_vars.insert(custom_env.clone(), exposed_path);
            }
            restored.push(LeasedMount {
                name: lease.name.clone(),
                warm: lease.warm,
                mode: lease.mode,
                workspace_path: lease.workspace_path.clone(),
                slot_path: lease.slot_path.clone(),
                return_failures: 0,
            });
        }
        state.by_attempt.insert(attempt_id.clone(), restored);
        acquired
    }

    /// Return mounted workspace caches to their pool slots (when `preserve` is true)
    /// and release all slot leases held by `attempt_id`.
    /// Must run after the attempt's scope is verified empty and before `remove_tree(&workspace)`.
    ///
    /// On Windows, returns `Err` (keeping the slot leased for the next cleanup
    /// retry) if a `Move` cache directory is still transiently locked after
    /// inline retries, up to [`MAX_SLOT_RETURN_PASSES`] passes, so temporary AV
    /// or post-termination handle teardown does not destroy a warm cache slot.
    pub(crate) fn release(&self, attempt_id: &AttemptId, preserve: bool) -> Result<(), String> {
        self.release_with(
            attempt_id,
            preserve,
            |from, to| retry_windows_busy_fs(|| fs::rename(from, to)),
            is_windows_transient_busy,
        )
    }

    fn release_with(
        &self,
        attempt_id: &AttemptId,
        preserve: bool,
        mut rename_slot: impl FnMut(&Path, &Path) -> std::io::Result<()>,
        is_transient: impl Fn(&std::io::Error) -> bool,
    ) -> Result<(), String> {
        let mounts = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.by_attempt.remove(attempt_id).unwrap_or_default()
        };
        let mut deferred = Vec::new();
        let mut first_deferred_err: Option<String> = None;

        for mut mount in mounts {
            match mount.mode {
                CacheMountMode::Move => {
                    if let Some(workspace_path) = &mount.workspace_path
                        && preserve
                        && workspace_path.is_dir()
                    {
                        if let Some(parent) = mount.slot_path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        if mount.slot_path.exists() {
                            let _ = bella_materialize::remove_tree(&mount.slot_path);
                        }
                        match rename_slot(workspace_path, &mount.slot_path) {
                            Ok(()) => {
                                let _ = fs::write(mount.slot_path.join(LAST_USED_MARKER), b"");
                                self.unlease_slot(&mount.slot_path);
                            }
                            Err(error)
                                if is_transient(&error)
                                    && mount.return_failures < MAX_SLOT_RETURN_PASSES =>
                            {
                                mount.return_failures = mount.return_failures.saturating_add(1);
                                tracing::warn!(
                                    attempt = %attempt_id,
                                    cache = %mount.name,
                                    from = %workspace_path.display(),
                                    to = %mount.slot_path.display(),
                                    pass = mount.return_failures,
                                    max_passes = MAX_SLOT_RETURN_PASSES,
                                    %error,
                                    "workspace cache slot is transiently locked; deferring cleanup retry to preserve cache"
                                );
                                first_deferred_err.get_or_insert_with(|| {
                                    format!(
                                        "workspace cache `{}` could not be returned yet: {error}",
                                        mount.name
                                    )
                                });
                                deferred.push(mount);
                            }
                            Err(error) => {
                                tracing::warn!(
                                    attempt = %attempt_id,
                                    from = %workspace_path.display(),
                                    to = %mount.slot_path.display(),
                                    %error,
                                    "could not return workspace cache slot; leaving it for workspace cleanup"
                                );
                                self.unlease_slot(&mount.slot_path);
                            }
                        }
                    } else {
                        self.unlease_slot(&mount.slot_path);
                    }
                }
                CacheMountMode::Fixed => {
                    // Remove only the workspace junction/symlink, never touching
                    // files inside the fixed canonical slot directory.
                    if let Some(link_path) = &mount.workspace_path
                        && let Err(error) = retry_windows_busy_fs(|| remove_dir_link(link_path))
                    {
                        tracing::warn!(
                            attempt = %attempt_id,
                            link = %link_path.display(),
                            %error,
                            "could not remove fixed cache workspace link"
                        );
                    }
                    if preserve && mount.slot_path.is_dir() {
                        let _ = fs::write(mount.slot_path.join(LAST_USED_MARKER), b"");
                    }
                    self.unlease_slot(&mount.slot_path);
                }
            }
        }

        if !deferred.is_empty() {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .by_attempt
                .entry(attempt_id.clone())
                .or_default()
                .extend(deferred);
            return Err(first_deferred_err
                .unwrap_or_else(|| "workspace cache slot is transiently locked".to_string()));
        }
        Ok(())
    }

    /// Remove idle cache slots untouched for longer than `retention`, and
    /// prune attempt-path-keyed CocoaPods `External` pod cache entries that
    /// cannot be reused across attempts.
    pub(crate) fn gc(&self, retention: Duration) {
        self.gc_tree(&self.root.join(SLOTS_DIR), "slot-", retention);
        self.gc_tree(&self.root.join(FIXED_DIR), "s", retention);
        self.gc_cocoapods_external(retention.min(COCOAPODS_EXTERNAL_RETENTION));
    }

    /// Evict oldest unleased workspace cache slots (across both Move and Fixed
    /// pools) until `free_bytes()` reaches `target_free_bytes` or no evictable
    /// slots remain. Active leased slots are never touched.
    pub(crate) fn evict_for_disk_pressure(
        &self,
        target_free_bytes: u64,
        mut free_bytes: impl FnMut() -> Option<u64>,
    ) -> DiskEvictionReport {
        let mut report = DiskEvictionReport::default();
        if free_bytes().is_none_or(|free| free >= target_free_bytes) {
            return report;
        }

        let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
        self.collect_unleased_slots(&self.root.join(SLOTS_DIR), "slot-", &mut candidates);
        self.collect_unleased_slots(&self.root.join(FIXED_DIR), "s", &mut candidates);
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        for (_, path) in candidates {
            if free_bytes().is_none_or(|free| free >= target_free_bytes) {
                break;
            }
            if self.remove_unleased_slot(&path) {
                report.slots_removed += 1;
            }
        }

        if free_bytes().is_some_and(|free| free < target_free_bytes) {
            report.cocoapods_removed = self.gc_cocoapods_external(Duration::ZERO);
        }
        report
    }

    fn gc_cocoapods_external(&self, retention: Duration) -> usize {
        let external = self
            .root
            .join(TOOL_DIR)
            .join("cocoapods")
            .join("cache")
            .join("Pods")
            .join("External");
        if !external.is_dir() {
            return 0;
        }
        let now = SystemTime::now();
        let Ok(pods) = fs::read_dir(&external) else {
            return 0;
        };
        let mut removed = 0usize;
        for pod in pods.flatten() {
            let pod_path = pod.path();
            if !pod_path.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&pod_path) else {
                continue;
            };
            let mut remaining = 0usize;
            for entry in entries.flatten() {
                let path = entry.path();
                let expired = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .is_some_and(|at| {
                        now.duration_since(at).unwrap_or(Duration::ZERO) >= retention
                    });
                if expired {
                    if path.is_dir() {
                        if bella_materialize::remove_tree(&path).is_ok() {
                            removed += 1;
                        } else {
                            remaining += 1;
                        }
                    } else if fs::remove_file(&path).is_ok() {
                        removed += 1;
                    } else {
                        remaining += 1;
                    }
                } else {
                    remaining += 1;
                }
            }
            if remaining == 0 {
                let _ = fs::remove_dir(&pod_path);
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                path = %external.display(),
                "pruned stale CocoaPods External cache entries"
            );
        }
        removed
    }

    fn gc_tree(&self, root: &Path, slot_prefix: &str, retention: Duration) {
        if !root.is_dir() {
            return;
        }
        let now = SystemTime::now();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.starts_with(EVICTING_PREFIX) {
                    let _ = bella_materialize::remove_tree(&path);
                    continue;
                }
                if !is_slot_name(name, slot_prefix) {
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
                if let Some(at) = slot_last_used(&path)
                    && now.duration_since(at).unwrap_or(Duration::ZERO) >= retention
                {
                    self.remove_unleased_slot(&path);
                }
            }
        }
    }

    fn collect_unleased_slots(
        &self,
        root: &Path,
        slot_prefix: &str,
        out: &mut Vec<(SystemTime, PathBuf)>,
    ) {
        if !root.is_dir() {
            return;
        }
        let leased_snapshot: std::collections::HashSet<PathBuf> = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .leased_slots
            .keys()
            .cloned()
            .collect();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.starts_with(EVICTING_PREFIX) {
                    let _ = bella_materialize::remove_tree(&path);
                    continue;
                }
                if !is_slot_name(name, slot_prefix) {
                    stack.push(path);
                    continue;
                }
                if leased_snapshot.contains(&path) {
                    continue;
                }
                let last_used = slot_last_used(&path).unwrap_or(SystemTime::UNIX_EPOCH);
                out.push((last_used, path));
            }
        }
    }

    /// Atomically claim an unleased slot by renaming it to a hidden sibling
    /// while holding `self.state`, then remove the renamed tree outside the
    /// lock so concurrent `acquire()` calls can never race with deletion.
    fn remove_unleased_slot(&self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let Some(parent) = path.parent() else {
            return false;
        };
        let evicting = parent.join(format!("{EVICTING_PREFIX}{name}"));
        let renamed = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.leased_slots.contains_key(path) {
                return false;
            }
            if evicting.exists() {
                let _ = bella_materialize::remove_tree(&evicting);
            }
            fs::rename(path, &evicting).is_ok()
        };
        if !renamed {
            return false;
        }
        if let Err(error) = bella_materialize::remove_tree(&evicting) {
            tracing::warn!(
                path = %evicting.display(),
                %error,
                "could not remove evicted workspace cache slot"
            );
            return false;
        }
        true
    }

    fn lease_slot(
        &self,
        attempt_id: &AttemptId,
        pool_dir: &Path,
        slot_prefix: &str,
    ) -> Option<(PathBuf, bool)> {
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
                    .and_then(|n| n.strip_prefix(slot_prefix))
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
        // Prefer an existing warm slot (lowest index) to maximize cache hits
        // and keep fixed-path single-concurrency builds pinned to `s0`.
        existing.sort_by_key(|(num, _, warm)| (!warm, *num));
        if let Some((_, path, warm)) = existing.into_iter().next() {
            state.leased_slots.insert(path.clone(), attempt_id.clone());
            return Some((path, warm));
        }

        // All existing slots are in use (or none exist yet): allocate the lowest free index.
        let mut idx = 0u32;
        loop {
            let candidate = pool_dir.join(format!("{slot_prefix}{idx}"));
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

fn cache_env_key(name: &str) -> String {
    let suffix: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("BELLA_CACHE_{suffix}")
}

/// Windows error codes caused by an open handle or AV scan inside a directory
/// being renamed or unlinked right after process termination:
/// `ERROR_ACCESS_DENIED` (5), `ERROR_SHARING_VIOLATION` (32), and
/// `ERROR_LOCK_VIOLATION` (33).
#[cfg(windows)]
fn is_windows_transient_busy(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(not(windows))]
fn is_windows_transient_busy(_error: &std::io::Error) -> bool {
    false
}

fn retry_with<E>(
    mut op: impl FnMut() -> Result<(), E>,
    is_retryable: impl Fn(&E) -> bool,
    max_retries: u32,
    mut sleep: impl FnMut(u32),
) -> Result<(), E> {
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(error) if is_retryable(&error) && attempt < max_retries => {
                attempt += 1;
                sleep(attempt);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Retry a directory move or junction removal briefly on Windows when a virus
/// scanner or dying child process still holds a handle inside the cache tree
/// (up to ~4.25 s across 12 bounded backoff steps).
fn retry_windows_busy_fs(op: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let max_retries = if cfg!(windows) { 12 } else { 0 };
    retry_with(op, is_windows_transient_busy, max_retries, |attempt| {
        let delay_ms = (50 * u64::from(attempt)).min(500);
        std::thread::sleep(Duration::from_millis(delay_ms));
    })
}

#[cfg(unix)]
fn create_dir_link(link: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_dir_link(link: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let link_str = link.to_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "non-UTF-8 link path")
    })?;
    let target_str = target.to_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "non-UTF-8 target path")
    })?;
    if [link_str, target_str]
        .iter()
        .any(|s| s.contains('"') || s.contains('\r') || s.contains('\n'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsafe characters in junction path",
        ));
    }
    let output = std::process::Command::new("cmd.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .raw_arg(format!("/D /C mklink /J \"{link_str}\" \"{target_str}\""))
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

#[cfg(unix)]
fn remove_dir_link(link: &Path) -> std::io::Result<()> {
    match fs::remove_file(link) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
fn remove_dir_link(link: &Path) -> std::io::Result<()> {
    // Win32 RemoveDirectoryW removes only the junction reparse point, never the target.
    match fs::remove_dir(link) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn is_slot_name(name: &str, slot_prefix: &str) -> bool {
    name.strip_prefix(slot_prefix)
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn slot_last_used(path: &Path) -> Option<SystemTime> {
    fs::metadata(path.join(LAST_USED_MARKER))
        .or_else(|_| fs::metadata(path))
        .and_then(|m| m.modified())
        .ok()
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
            mode: CacheMountMode::Move,
            env: None,
        }];

        // Attempt 1: cold cache, populates a build artifact.
        let a1 = AttemptId::derive(b"att1");
        let src1 = work.path().join("ws1/src");
        fs::create_dir_all(&src1).unwrap();
        let acq1 = pool.acquire(&a1, &project, "check", &src1, &mounts);
        assert!(acq1.warm.is_empty());
        assert_eq!(acq1.cold, vec!["cargo-target"]);
        assert_eq!(
            acq1.env_vars.get("BELLA_CACHE_CARGO_TARGET"),
            Some(&src1.join("target"))
        );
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
        pool.release(&a1, true).unwrap();
        assert!(!src1.join("target").exists());

        let a3 = AttemptId::derive(b"att3");
        let src3 = work.path().join("ws3/src");
        fs::create_dir_all(&src3).unwrap();
        let acq3 = pool.acquire(&a3, &project, "check", &src3, &mounts);
        assert_eq!(acq3.warm, vec!["cargo-target"]);
        assert!(acq3.cold.is_empty());
        assert_eq!(fs::read(src3.join("target/lib.rlib")).unwrap(), b"compiled");

        pool.release(&a2, false).unwrap();
        pool.release(&a3, true).unwrap();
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
                mode: CacheMountMode::Move,
                env: None,
            }],
        );
        assert!(acq.warm.is_empty() && acq.cold.is_empty());
        assert_eq!(acq.notes.len(), 1);
        assert_eq!(
            fs::read(src.join("cache_dir/tracked.txt")).unwrap(),
            b"keep me"
        );
    }

    #[test]
    fn fixed_mode_keeps_stable_absolute_path_and_preserves_target_across_cleanup() {
        let work = tempfile::tempdir().unwrap();
        let pool = WorkspaceCachePool::new(work.path());
        let project = ProjectId::derive(b"horselife");
        let mounts = vec![
            CacheMount {
                name: "ue-slot".into(),
                path: String::new(),
                scope: CacheScope::Recipe,
                mode: CacheMountMode::Fixed,
                env: Some("HORSELIFE_SLOT_DIR".into()),
            },
            CacheMount {
                name: "ue-int".into(),
                path: "Intermediate".into(),
                scope: CacheScope::Recipe,
                mode: CacheMountMode::Fixed,
                env: None,
            },
        ];

        // Attempt 1: cold fixed slots at canonical paths.
        let a1 = AttemptId::derive(b"att1");
        let ws1 = work.path().join("ws1");
        let src1 = ws1.join("src");
        fs::create_dir_all(&src1).unwrap();
        let acq1 = pool.acquire(&a1, &project, "windows-game", &src1, &mounts);
        assert!(acq1.warm.is_empty());
        assert_eq!(acq1.cold, vec!["ue-slot", "ue-int"]);
        let slot1 = acq1.env_vars["HORSELIFE_SLOT_DIR"].clone();
        assert_eq!(acq1.env_vars["BELLA_CACHE_UE_SLOT"], slot1);
        let int1 = acq1.env_vars["BELLA_CACHE_UE_INT"].clone();
        assert!(!slot1.starts_with(&ws1));
        assert!(!int1.starts_with(&ws1));
        fs::write(slot1.join("pch.bin"), b"unreal-pch").unwrap();
        // Writing through the workspace link writes into the canonical fixed slot.
        fs::write(src1.join("Intermediate/module.obj"), b"compiled-obj").unwrap();
        assert_eq!(fs::read(int1.join("module.obj")).unwrap(), b"compiled-obj");

        // Concurrent attempt 2 gets its own isolated fixed slot `s1`.
        let a2 = AttemptId::derive(b"att2");
        let src2 = work.path().join("ws2/src");
        fs::create_dir_all(&src2).unwrap();
        let acq2 = pool.acquire(&a2, &project, "windows-game", &src2, &mounts);
        let slot2 = acq2.env_vars["HORSELIFE_SLOT_DIR"].clone();
        assert_ne!(slot1, slot2);
        assert!(!slot2.join("pch.bin").exists());

        // Release attempt 1 and remove its workspace completely: the fixed slot
        // contents must survive untouched.
        pool.release(&a1, true).unwrap();
        bella_materialize::remove_tree(&ws1).unwrap();
        assert_eq!(fs::read(slot1.join("pch.bin")).unwrap(), b"unreal-pch");
        assert_eq!(fs::read(int1.join("module.obj")).unwrap(), b"compiled-obj");

        // Attempt 3 reuses the exact same canonical path `slot1` / `int1` warm!
        let a3 = AttemptId::derive(b"att3");
        let src3 = work.path().join("ws3/src");
        fs::create_dir_all(&src3).unwrap();
        let acq3 = pool.acquire(&a3, &project, "windows-game", &src3, &mounts);
        assert_eq!(acq3.warm, vec!["ue-slot", "ue-int"]);
        assert!(acq3.cold.is_empty());
        assert_eq!(acq3.env_vars["HORSELIFE_SLOT_DIR"], slot1);
        assert_eq!(acq3.env_vars["BELLA_CACHE_UE_INT"], int1);
        assert_eq!(
            fs::read(src3.join("Intermediate/module.obj")).unwrap(),
            b"compiled-obj"
        );

        pool.release(&a2, false).unwrap();
        pool.release(&a3, true).unwrap();
        // Zero-retention GC prunes released fixed slots.
        pool.gc(Duration::ZERO);
        assert!(!slot1.exists());
        assert!(!int1.exists());
    }

    #[test]
    fn saved_leases_and_restore_preserve_fixed_and_move_cache_env() {
        let work = tempfile::tempdir().unwrap();
        let pool1 = WorkspaceCachePool::new(work.path());
        let project = ProjectId::derive(b"resume-proj");
        let mounts = vec![
            CacheMount {
                name: "cargo-target".into(),
                path: "target".into(),
                scope: CacheScope::Project,
                mode: CacheMountMode::Move,
                env: None,
            },
            CacheMount {
                name: "ue-slot".into(),
                path: String::new(),
                scope: CacheScope::Recipe,
                mode: CacheMountMode::Fixed,
                env: Some("CUSTOM_SLOT".into()),
            },
        ];
        let a1 = AttemptId::derive(b"att-resume");
        let src = work.path().join("ws/src");
        fs::create_dir_all(&src).unwrap();
        let acq = pool1.acquire(&a1, &project, "build", &src, &mounts);
        let saved = pool1.saved_leases(&a1);
        let json = serde_json::to_vec(&saved).unwrap();
        let decoded: Vec<SavedCacheLease> = serde_json::from_slice(&json).unwrap();

        let pool2 = WorkspaceCachePool::new(work.path());
        let restored = pool2.restore(&a1, &decoded, &mounts);
        assert_eq!(restored.env_vars, acq.env_vars);
        assert_eq!(restored.mounted_paths, acq.mounted_paths);
        pool2.release(&a1, true).unwrap();
    }

    #[test]
    fn transient_slot_return_failure_preserves_lease_then_recovers_and_bounds_fallback() {
        let work = tempfile::tempdir().unwrap();
        let pool = WorkspaceCachePool::new(work.path());
        let project = ProjectId::derive(b"win-proj");
        let mounts = vec![CacheMount {
            name: "node-modules".into(),
            path: "node_modules".into(),
            scope: CacheScope::Project,
            mode: CacheMountMode::Move,
            env: None,
        }];

        // Inline retry helper succeeds once transient error clears.
        let mut tries = 0u32;
        let mut sleeps = Vec::new();
        retry_with(
            || {
                tries += 1;
                if tries < 3 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "locked",
                    ))
                } else {
                    Ok(())
                }
            },
            |err| err.kind() == std::io::ErrorKind::PermissionDenied,
            5,
            |n| sleeps.push(n),
        )
        .unwrap();
        assert_eq!(tries, 3);
        assert_eq!(sleeps, vec![1, 2]);

        // Pass 1 hits a transient lock -> returns Err and keeps the slot leased.
        let a1 = AttemptId::derive(b"att-lock-1");
        let src1 = work.path().join("ws1/src");
        fs::create_dir_all(&src1).unwrap();
        pool.acquire(&a1, &project, "android", &src1, &mounts);
        fs::write(src1.join("node_modules/pkg.js"), b"warm-data").unwrap();

        let err = pool
            .release_with(
                &a1,
                true,
                |_, _| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "os error 5",
                    ))
                },
                |e| e.kind() == std::io::ErrorKind::PermissionDenied,
            )
            .unwrap_err();
        assert!(err.contains("node-modules"));
        assert!(src1.join("node_modules/pkg.js").exists());

        // Pass 2 succeeds -> moves the intact warm cache back to its slot.
        pool.release_with(&a1, true, |from, to| fs::rename(from, to), |_| false)
            .unwrap();
        assert!(!src1.join("node_modules").exists());

        let a2 = AttemptId::derive(b"att-lock-2");
        let src2 = work.path().join("ws2/src");
        fs::create_dir_all(&src2).unwrap();
        let acq2 = pool.acquire(&a2, &project, "android", &src2, &mounts);
        assert_eq!(acq2.warm, vec!["node-modules"]);
        assert_eq!(
            fs::read(src2.join("node_modules/pkg.js")).unwrap(),
            b"warm-data"
        );

        // Persistent failures defer only MAX_SLOT_RETURN_PASSES times, then
        // unlease and fall back to workspace removal so cleanup never wedges.
        for _ in 0..MAX_SLOT_RETURN_PASSES {
            assert!(
                pool.release_with(
                    &a2,
                    true,
                    |_, _| Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "stuck",
                    )),
                    |e| e.kind() == std::io::ErrorKind::PermissionDenied,
                )
                .is_err()
            );
        }
        pool.release_with(
            &a2,
            true,
            |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "stuck",
                ))
            },
            |e| e.kind() == std::io::ErrorKind::PermissionDenied,
        )
        .unwrap();
        assert!(src2.join("node_modules/pkg.js").exists());
    }

    #[test]
    fn gc_prunes_expired_cocoapods_external_entries_and_preserves_release_cache() {
        let work = tempfile::tempdir().unwrap();
        let pool = WorkspaceCachePool::new(work.path());
        let cocoapods = work.path().join("_caches/tool/cocoapods/cache/Pods");
        let ext_entry = cocoapods.join("External/React-Core-prebuilt/abc123-dead");
        let rel_entry = cocoapods.join("Release/WebRTC-SDK/def456");
        fs::create_dir_all(&ext_entry).unwrap();
        fs::create_dir_all(&rel_entry).unwrap();
        fs::write(ext_entry.join("React.xcframework"), b"big").unwrap();
        fs::write(rel_entry.join("WebRTC.xcframework"), b"keep").unwrap();

        // A fresh External entry is kept while inside the active retention window.
        pool.gc(Duration::from_secs(7 * 24 * 60 * 60));
        assert!(ext_entry.exists());
        assert!(rel_entry.exists());

        // Once expired, External entries and empty pod dirs are removed while Release stays.
        pool.gc(Duration::ZERO);
        assert!(!ext_entry.exists());
        assert!(!cocoapods.join("External/React-Core-prebuilt").exists());
        assert!(rel_entry.join("WebRTC.xcframework").exists());
    }

    #[test]
    fn evict_for_disk_pressure_evicts_oldest_unleased_slots_until_target_met() {
        let work = tempfile::tempdir().unwrap();
        let pool = WorkspaceCachePool::new(work.path());
        let project = ProjectId::derive(b"disk-proj");
        let move_mount = |name: &str, path: &str| {
            vec![CacheMount {
                name: name.into(),
                path: path.into(),
                scope: CacheScope::Project,
                mode: CacheMountMode::Move,
                env: None,
            }]
        };
        let fixed_mount = vec![CacheMount {
            name: "fixed-old".into(),
            path: String::new(),
            scope: CacheScope::Recipe,
            mode: CacheMountMode::Fixed,
            env: None,
        }];

        // Create three released slots and one actively leased slot.
        let a_old = AttemptId::derive(b"a-old");
        let src_old = work.path().join("ws-old/src");
        fs::create_dir_all(&src_old).unwrap();
        pool.acquire(
            &a_old,
            &project,
            "r1",
            &src_old,
            &move_mount("old-move", "c1"),
        );
        fs::write(src_old.join("c1/data"), b"old").unwrap();
        pool.release(&a_old, true).unwrap();

        let a_fixed = AttemptId::derive(b"a-fixed");
        let src_fixed = work.path().join("ws-fixed/src");
        fs::create_dir_all(&src_fixed).unwrap();
        let acq_fixed = pool.acquire(&a_fixed, &project, "r2", &src_fixed, &fixed_mount);
        let fixed_slot = acq_fixed.env_vars["BELLA_CACHE_FIXED_OLD"].clone();
        fs::write(fixed_slot.join("data"), b"fixed").unwrap();
        pool.release(&a_fixed, true).unwrap();

        let a_new = AttemptId::derive(b"a-new");
        let src_new = work.path().join("ws-new/src");
        fs::create_dir_all(&src_new).unwrap();
        pool.acquire(
            &a_new,
            &project,
            "r3",
            &src_new,
            &move_mount("new-move", "c3"),
        );
        fs::write(src_new.join("c3/data"), b"new").unwrap();
        pool.release(&a_new, true).unwrap();

        let a_leased = AttemptId::derive(b"a-leased");
        let src_leased = work.path().join("ws-leased/src");
        fs::create_dir_all(&src_leased).unwrap();
        let acq_leased = pool.acquire(
            &a_leased,
            &project,
            "r4",
            &src_leased,
            &[CacheMount {
                name: "active-fixed".into(),
                path: String::new(),
                scope: CacheScope::Recipe,
                mode: CacheMountMode::Fixed,
                env: None,
            }],
        );
        let leased_slot = acq_leased.env_vars["BELLA_CACHE_ACTIVE_FIXED"].clone();
        fs::write(leased_slot.join("data"), b"active").unwrap();

        let old_slot = work
            .path()
            .join("_caches/slots")
            .join(sanitize_key(project.as_str()))
            .join("project/old-move/slot-0");
        let new_slot = work
            .path()
            .join("_caches/slots")
            .join(sanitize_key(project.as_str()))
            .join("project/new-move/slot-0");

        // Set deterministic mtimes: leased (oldest, must be skipped) < old_slot < fixed_slot < new_slot.
        let base = SystemTime::now();
        let set_age = |dir: &Path, secs_ago: u64| {
            let marker = dir.join(LAST_USED_MARKER);
            let _ = fs::write(&marker, b"");
            let t = base.checked_sub(Duration::from_secs(secs_ago)).unwrap();
            let f = fs::OpenOptions::new().write(true).open(&marker).unwrap();
            f.set_modified(t).unwrap();
        };
        set_age(&leased_slot, 10_000);
        set_age(&old_slot, 3_600);
        set_age(&fixed_slot, 1_800);
        set_age(&new_slot, 60);

        // Above target: nothing evicted.
        let noop = pool.evict_for_disk_pressure(50, || Some(60));
        assert_eq!(noop, DiskEvictionReport::default());
        assert!(old_slot.exists() && fixed_slot.exists() && new_slot.exists());

        // Simulate free space starting at 46 and gaining 3 per removed slot (target = 52 -> needs 2 slots).
        let report = pool.evict_for_disk_pressure(52, || {
            let removed = [old_slot.exists(), fixed_slot.exists(), new_slot.exists()]
                .into_iter()
                .filter(|exists| !exists)
                .count() as u64;
            Some(46 + removed * 3)
        });
        assert_eq!(report.slots_removed, 2);
        assert!(
            !old_slot.exists(),
            "oldest unleased move slot evicted first"
        );
        assert!(
            !fixed_slot.exists(),
            "second-oldest fixed slot evicted second"
        );
        assert!(
            new_slot.exists(),
            "newest warm slot preserved once target met"
        );
        assert!(leased_slot.exists(), "actively leased slot never evicted");

        pool.release(&a_leased, true).unwrap();
    }

    #[test]
    fn gc_sweeps_leftover_evicting_directories() {
        let work = tempfile::tempdir().unwrap();
        let pool = WorkspaceCachePool::new(work.path());
        let orphan = work
            .path()
            .join("_caches/slots/prj/project/foo/.evicting-slot-0");
        fs::create_dir_all(&orphan).unwrap();
        fs::write(orphan.join("stale"), b"1").unwrap();

        pool.gc(Duration::from_secs(7 * 24 * 60 * 60));
        assert!(!orphan.exists());
    }
}
