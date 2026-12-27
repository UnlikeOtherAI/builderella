//! The capture itself: list, read once, verify, describe.

use crate::enumerate::{Candidate, Class, Listing, Rules, enumerate, first_difference, link_above};
use crate::error::CaptureError;
use crate::git;
use crate::read::{DirCache, Observed, READ_BUFFER_BYTES, Sig, SpoolError, Spooled, observe};
use crate::stat_cache::{RACY_MTIME_WINDOW, StatCache, StatEntry};
use crate::{CaptureBarrier, CapturePolicy, CaptureResult, CaptureStats, RootSpec};
use bella_core::snapshot::{
    Consistency, Entry, Manifest, ManifestError, RootManifest, RootProvenance, SnapshotMeta,
    has_collisions, validate_symlink, windows_incompatibility,
};
use bella_core::store::{ObjectStore, StoreError};
use bella_core::time::Clock;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::SystemTime;

/// Reads of one file before giving up: the first and three retries.
pub(crate) const READ_ATTEMPTS: u32 = 4;
/// Passes over the whole tree before giving up.
pub(crate) const MAX_PASSES: u32 = 3;
/// A regular file standing in for a symlink holds a path, not content.
const SYMLINK_PLACEHOLDER_MAX_BYTES: u64 = 4096;

/// Points at which a test can change the tree mid-capture.
pub(crate) trait Hooks: Sync {
    /// A file was opened for reading and no byte has been read yet.
    fn file_opened(&self, _path: &Path, _rel: &str, _attempt: u32) {}
    /// Every file of a pass was read; verification is about to start.
    fn before_verify(&self, _pass: u32) {}
}

pub(crate) struct Tuning<'a> {
    /// Bytes of one file kept in memory before spooling to a temporary file.
    pub spool_memory: usize,
    pub hooks: Option<&'a dyn Hooks>,
    /// Optional path to a persistent local stat-to-digest cache.
    pub stat_cache_path: Option<&'a Path>,
}

impl Default for Tuning<'_> {
    fn default() -> Self {
        Self {
            spool_memory: 4 * 1024 * 1024,
            hooks: None,
            stat_cache_path: None,
        }
    }
}

/// What one pass learned about one root.
struct RootPass {
    listing: Listing,
    /// What was at each candidate's path when it was captured, in the order
    /// of `listing.candidates`.
    observed: Vec<Observed>,
    entries: Vec<Entry>,
    provenance: RootProvenance,
    warnings: Vec<String>,
}

/// Counters that survive a restarted pass: the work was really done.
#[derive(Default)]
struct Carried {
    objects_stored: u64,
    bytes_stored: u64,
    objects_reused: u64,
    read_retries: u32,
}

/// The text put in front of a root-relative path in messages.
fn shown_prefix(root: &RootSpec) -> String {
    if root.mount == "." {
        String::new()
    } else {
        format!("{}/", root.mount)
    }
}

pub(crate) fn run(
    roots: &[RootSpec],
    policy: &CapturePolicy,
    store: &dyn ObjectStore,
    barrier: Option<&dyn CaptureBarrier>,
    clock: &dyn Clock,
    tuning: &Tuning<'_>,
) -> Result<CaptureResult, CaptureError> {
    if roots.is_empty() {
        return Err(CaptureError::NoRoots);
    }
    // The manifest rules for mounts, applied before anything is read.
    Manifest::new(
        roots
            .iter()
            .map(|root| RootManifest {
                mount: root.mount.clone(),
                entries: Vec::new(),
            })
            .collect(),
    )
    .validate()?;
    let rules = Rules::compile(policy)?;

    let mut warnings = Vec::new();
    let guard = match barrier.map(|barrier| barrier.acquire()) {
        Some(Ok(guard)) => Some(guard),
        Some(Err(reason)) => {
            warnings.push(format!("the capture barrier was not acquired: {reason}"));
            None
        }
        None => None,
    };
    let consistency = if guard.is_some() {
        Consistency::Coordinated
    } else {
        Consistency::BestEffort
    };
    if consistency < policy.required_consistency {
        return Err(CaptureError::Consistency {
            required: policy.required_consistency,
            achieved: consistency,
        });
    }

    for root in roots {
        let invalid = |reason: String| CaptureError::InvalidRoot {
            path: root.path.display().to_string(),
            reason,
        };
        match fs::metadata(&root.path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(invalid("not a directory".into())),
            Err(e) => return Err(invalid(e.to_string())),
        }
    }

    let mut stat_cache = tuning.stat_cache_path.map(StatCache::load);
    let racy_cutoff = SystemTime::now()
        .checked_sub(RACY_MTIME_WINDOW)
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut carried = Carried::default();
    let mut last_change = String::new();
    for pass in 1..=MAX_PASSES {
        let done = capture_pass(
            roots,
            policy,
            &rules,
            store,
            tuning,
            stat_cache.as_mut(),
            racy_cutoff,
            &mut carried,
        )?;
        if let Some(hooks) = tuning.hooks {
            hooks.before_verify(pass);
        }
        match changed_since(roots, &rules, &done)? {
            Some(path) => {
                tracing::debug!(pass, path = %path, "tree changed during capture; starting over");
                last_change = path;
            }
            None => {
                let result = describe(done, consistency, clock, &carried, pass, warnings)?;
                if let (Some(path), Some(cache)) = (tuning.stat_cache_path, stat_cache.as_ref()) {
                    cache.save(path);
                }
                // The barrier is released only now, after verification.
                drop(guard);
                return Ok(result);
            }
        }
    }
    Err(CaptureError::TreeChanged {
        path: last_change,
        passes: MAX_PASSES,
    })
}

#[allow(clippy::too_many_arguments)]
fn capture_pass(
    roots: &[RootSpec],
    policy: &CapturePolicy,
    rules: &Rules,
    store: &dyn ObjectStore,
    tuning: &Tuning<'_>,
    mut stat_cache: Option<&mut StatCache>,
    racy_cutoff: SystemTime,
    carried: &mut Carried,
) -> Result<Vec<RootPass>, CaptureError> {
    let mut listings = Vec::with_capacity(roots.len());
    for root in roots {
        listings.push(enumerate(&root.path, rules, &shown_prefix(root))?);
    }
    require_declared_inputs(roots, rules, &listings)?;

    let mut total_bytes = 0u64;
    let mut done = Vec::with_capacity(roots.len());
    for (root, listing) in roots.iter().zip(listings) {
        let label = fs::canonicalize(&root.path)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let prefix = shown_prefix(root);
        let stat_cache_ref = stat_cache.as_deref();
        // Overlap `git::provenance` subprocesses with reading and storing the
        // working tree so git status/rev-parse latency stays off the critical path.
        let (git_res, capture_res) = std::thread::scope(|scope| {
            let h_git = listing
                .git
                .then(|| scope.spawn(|| git::provenance(&root.path, rules.include_untracked)));
            let capture_res = if tuning.hooks.is_none() && listing.candidates.len() >= 32 {
                capture_root_parallel(
                    &root.path,
                    &prefix,
                    &listing,
                    policy,
                    store,
                    tuning,
                    stat_cache_ref,
                    racy_cutoff,
                    carried,
                    &mut total_bytes,
                )
            } else {
                let mut reader = Reader {
                    root: &root.path,
                    shown_prefix: prefix,
                    listing: &listing,
                    policy,
                    store,
                    tuning,
                    stat_cache: stat_cache_ref,
                    racy_cutoff,
                    stat_updates: Vec::new(),
                    carried: &mut *carried,
                    total_bytes: &mut total_bytes,
                    dirs: DirCache::default(),
                    symlink_support: vec![None; listing.repos.len()],
                    warnings: Vec::new(),
                    read_buf: vec![0u8; READ_BUFFER_BYTES],
                    spool_buf: Vec::new(),
                };
                let mut observed = Vec::with_capacity(listing.candidates.len());
                let mut entries = Vec::with_capacity(listing.candidates.len());
                let mut err = None;
                for candidate in &listing.candidates {
                    match reader.capture(candidate) {
                        Ok((entry, seen)) => {
                            entries.extend(entry);
                            observed.push(seen);
                        }
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                match err {
                    Some(e) => Err(e),
                    None => Ok((observed, entries, reader.warnings, reader.stat_updates)),
                }
            };
            let git_res = h_git
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(CaptureError::GitUnavailable {
                            dir: root.path.display().to_string(),
                            reason: "git provenance thread panicked".into(),
                        })
                    })
                })
                .transpose();
            (git_res, capture_res)
        });
        let git = git_res?;
        let (observed, entries, warnings, stat_updates) = capture_res?;
        if let Some(cache) = stat_cache.as_deref_mut() {
            cache.merge(stat_updates);
        }
        done.push(RootPass {
            listing,
            observed,
            entries,
            provenance: RootProvenance {
                mount: root.mount.clone(),
                label,
                git,
            },
            warnings,
        });
    }
    Ok(done)
}

type RootCapture = (
    Vec<Observed>,
    Vec<Entry>,
    Vec<String>,
    Vec<(String, StatEntry)>,
);

#[allow(clippy::too_many_arguments)]
fn capture_root_parallel(
    root: &Path,
    shown_prefix: &str,
    listing: &Listing,
    policy: &CapturePolicy,
    store: &dyn ObjectStore,
    tuning: &Tuning<'_>,
    stat_cache: Option<&StatCache>,
    racy_cutoff: SystemTime,
    carried: &mut Carried,
    total_bytes: &mut u64,
) -> Result<RootCapture, CaptureError> {
    let n = listing.candidates.len();
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(1, 16)
        .min((n / 16).max(1));

    // Pre-resolve `core.symlinks` only for repos that actually have a symlink
    // candidate in the index, avoiding shared mutable state across threads.
    let mut symlink_support = vec![None; listing.repos.len()];
    for candidate in &listing.candidates {
        if candidate.index_mode == Some(git::MODE_SYMLINK)
            && let Some(index) = candidate.repo
            && symlink_support[index].is_none()
        {
            let known =
                git::config_bool(&listing.repos[index].dir, "core.symlinks")? != Some(false);
            symlink_support[index] = Some(known);
        }
    }

    enum SlotOutcome {
        Ok {
            entry: Option<Entry>,
            observed: Observed,
            file_bytes: u64,
            warning: Option<String>,
        },
        OverLimit {
            file_bytes: u64,
            shown: String,
        },
        Err(CaptureError),
    }

    let next = AtomicUsize::new(0);
    let first_failed = AtomicUsize::new(usize::MAX);
    let running_bytes = AtomicU64::new(*total_bytes);
    const CHUNK: usize = 16;

    type WorkerBatch = (Vec<(usize, SlotOutcome)>, Carried, Vec<(String, StatEntry)>);
    let run_worker = || -> WorkerBatch {
        let mut local_carried = Carried::default();
        let mut single_bytes = 0u64;
        let mut reader = Reader {
            root,
            shown_prefix: shown_prefix.to_string(),
            listing,
            policy,
            store,
            tuning,
            stat_cache,
            racy_cutoff,
            stat_updates: Vec::new(),
            carried: &mut local_carried,
            total_bytes: &mut single_bytes,
            dirs: DirCache::default(),
            symlink_support: symlink_support.clone(),
            warnings: Vec::new(),
            read_buf: vec![0u8; READ_BUFFER_BYTES],
            spool_buf: Vec::new(),
        };
        let mut out = Vec::new();
        loop {
            let start = next.fetch_add(CHUNK, Ordering::Relaxed);
            if start >= n || start > first_failed.load(Ordering::Relaxed) {
                break;
            }
            let end = (start + CHUNK).min(n);
            for (idx, candidate) in listing.candidates[start..end].iter().enumerate() {
                let idx = start + idx;
                if idx > first_failed.load(Ordering::Relaxed) {
                    break;
                }
                *reader.total_bytes = 0;
                let warn_before = reader.warnings.len();
                // Check total_bytes overflow conservatively using running_bytes
                // before storing large objects when already over limit.
                let outcome = capture_one_parallel(
                    &mut reader,
                    candidate,
                    &running_bytes,
                    policy.max_total_bytes,
                );
                match outcome {
                    Ok(Some((entry, observed, file_bytes))) => {
                        let warning = (reader.warnings.len() > warn_before)
                            .then(|| reader.warnings.pop())
                            .flatten();
                        out.push((
                            idx,
                            SlotOutcome::Ok {
                                entry,
                                observed,
                                file_bytes,
                                warning,
                            },
                        ));
                    }
                    Ok(None) => {
                        let shown = format!("{shown_prefix}{}", candidate.rel);
                        out.push((
                            idx,
                            SlotOutcome::OverLimit {
                                file_bytes: *reader.total_bytes,
                                shown,
                            },
                        ));
                    }
                    Err(err) => {
                        first_failed.fetch_min(idx, Ordering::Relaxed);
                        out.push((idx, SlotOutcome::Err(err)));
                        break;
                    }
                }
            }
        }
        let local_stat_updates = std::mem::take(&mut reader.stat_updates);
        drop(reader);
        (out, local_carried, local_stat_updates)
    };

    let worker_results: Vec<WorkerBatch> = if workers <= 1 {
        vec![run_worker()]
    } else {
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers - 1);
            for _ in 1..workers {
                handles.push(scope.spawn(run_worker));
            }
            let mut all = Vec::with_capacity(workers);
            all.push(run_worker());
            for handle in handles {
                if let Ok(res) = handle.join() {
                    all.push(res);
                }
            }
            all
        })
    };

    let mut slots: Vec<Option<SlotOutcome>> = (0..n).map(|_| None).collect();
    let mut stat_updates = Vec::new();
    for (batch, local_carried, updates) in worker_results {
        carried.objects_stored += local_carried.objects_stored;
        carried.bytes_stored += local_carried.bytes_stored;
        carried.objects_reused += local_carried.objects_reused;
        carried.read_retries += local_carried.read_retries;
        stat_updates.extend(updates);
        for (idx, outcome) in batch {
            slots[idx] = Some(outcome);
        }
    }

    let mut observed = Vec::with_capacity(n);
    let mut entries = Vec::with_capacity(n);
    let mut warnings = Vec::new();
    for (idx, slot) in slots.into_iter().enumerate() {
        let Some(outcome) = slot else {
            break;
        };
        match outcome {
            SlotOutcome::Err(err) => return Err(err),
            SlotOutcome::OverLimit { file_bytes, shown } => {
                *total_bytes = total_bytes.saturating_add(file_bytes);
                if *total_bytes > policy.max_total_bytes {
                    return Err(CaptureError::TotalTooLarge {
                        path: shown,
                        limit: policy.max_total_bytes,
                    });
                }
                // Running total was exceeded by later candidates, so an even
                // later candidate is guaranteed to exceed `max_total_bytes`.
                let _ = idx;
            }
            SlotOutcome::Ok {
                entry,
                observed: obs,
                file_bytes,
                warning,
            } => {
                if file_bytes > 0 {
                    *total_bytes = total_bytes.saturating_add(file_bytes);
                    if *total_bytes > policy.max_total_bytes {
                        let shown = format!("{shown_prefix}{}", listing.candidates[idx].rel);
                        return Err(CaptureError::TotalTooLarge {
                            path: shown,
                            limit: policy.max_total_bytes,
                        });
                    }
                }
                if let Some(entry) = entry {
                    entries.push(entry);
                }
                observed.push(obs);
                if let Some(w) = warning {
                    warnings.push(w);
                }
            }
        }
    }
    Ok((observed, entries, warnings, stat_updates))
}

fn capture_one_parallel(
    reader: &mut Reader<'_>,
    candidate: &Candidate,
    running_bytes: &AtomicU64,
    max_total_bytes: u64,
) -> Result<Option<(Option<Entry>, Observed, u64)>, CaptureError> {
    let shown = format!("{}{}", reader.shown_prefix, candidate.rel);
    let io_error = |source| CaptureError::Io {
        path: shown.clone(),
        source,
    };
    for attempt in 1..=READ_ATTEMPTS {
        let before = observe(reader.root, candidate, &mut reader.dirs).map_err(io_error)?;
        let sig = match &before {
            Observed::Missing | Observed::Dir => {
                reader.refuse_path_behind_link(candidate)?;
                return Ok(Some((None, before, 0)));
            }
            Observed::Other => {
                reader.warnings.push(format!(
                    "`{shown}` is not a regular file, directory or symlink and was not captured"
                ));
                return Ok(Some((None, before, 0)));
            }
            Observed::Symlink(target) => {
                refuse_tracked_secret(candidate, &shown)?;
                let target = target
                    .to_str()
                    .ok_or_else(|| CaptureError::Symlink {
                        path: shown.clone(),
                        target: target.to_string_lossy().into_owned(),
                        reason: "target is not valid UTF-8".into(),
                    })?
                    .to_string();
                #[cfg(windows)]
                let target = target.replace('\\', "/");
                let entry = symlink_entry(candidate, &shown, target)?;
                return Ok(Some((Some(entry), before, 0)));
            }
            Observed::File(sig) => sig.clone(),
        };
        refuse_tracked_secret(candidate, &shown)?;
        let limit = reader.policy.max_file_bytes;
        let too_large = |size| CaptureError::FileTooLarge {
            path: shown.clone(),
            size,
            limit,
        };
        if sig.len > limit {
            return Err(too_large(sig.len));
        }
        // Fast path: unchanged file whose signature matches the local stat cache
        // and whose bytes are already present in the local store skips reading & hashing.
        if let Some(digest) = reader.try_stat_cache(candidate, &sig) {
            let prev = running_bytes.fetch_add(sig.len, Ordering::Relaxed);
            if prev.saturating_add(sig.len) > max_total_bytes {
                *reader.total_bytes = sig.len;
                return Ok(None);
            }
            reader.carried.objects_reused += 1;
            let entry = Entry::File {
                path: candidate.rel.clone(),
                digest,
                size: sig.len,
                executable: sig
                    .executable()
                    .unwrap_or(candidate.index_mode == Some(git::MODE_EXECUTABLE)),
            };
            return Ok(Some((Some(entry), before, sig.len)));
        }
        let spool_buf = std::mem::take(&mut reader.spool_buf);
        let read = Spooled::read_with_bufs(
            &candidate.abs,
            limit,
            reader.tuning.spool_memory,
            &mut reader.read_buf,
            spool_buf,
            || {},
        );
        let spooled = match read {
            Ok(spooled) => Some(spooled),
            Err(SpoolError::Vanished) => None,
            Err(SpoolError::TooLarge(size)) => return Err(too_large(size)),
            Err(SpoolError::Io(e)) => return Err(io_error(e)),
        };
        let after = observe(reader.root, candidate, &mut reader.dirs).map_err(io_error)?;
        let stable = spooled
            .as_ref()
            .is_some_and(|spooled| after == before && spooled.len == sig.len);
        let Some(mut spooled) = spooled.filter(|_| stable) else {
            tracing::debug!(path = %shown, attempt, "file changed while it was read");
            if attempt < READ_ATTEMPTS {
                reader.carried.read_retries += 1;
            }
            reader.dirs.clear();
            continue;
        };
        // Check symlink placeholder and LFS before counting bytes.
        let repo = candidate
            .repo
            .map(|index| (index, &reader.listing.repos[index]));
        if candidate.index_mode == Some(git::MODE_SYMLINK)
            && spooled.len <= SYMLINK_PLACEHOLDER_MAX_BYTES
            && let Some((index, _)) = repo
            && reader.symlink_support[index] == Some(false)
        {
            let bytes = spooled.bytes().map_err(io_error)?;
            reader.spool_buf = spooled.recycle_buf();
            let target = String::from_utf8(bytes).map_err(|e| CaptureError::Symlink {
                path: shown.clone(),
                target: String::from_utf8_lossy(e.as_bytes()).into_owned(),
                reason: "target is not valid UTF-8".into(),
            })?;
            let entry = symlink_entry(candidate, &shown, target)?;
            return Ok(Some((Some(entry), before, 0)));
        }
        if spooled.len <= git::LFS_POINTER_MAX_BYTES
            && let Some((_, repo)) = repo
        {
            let is_lfs = match spooled.as_slice() {
                Some(slice) => git::is_lfs_pointer(slice),
                None => git::is_lfs_pointer(&spooled.bytes().map_err(io_error)?),
            };
            if is_lfs && git::has_lfs_filter(&repo.dir, &candidate.rel[candidate.prefix_len..])? {
                return Err(CaptureError::LfsNotHydrated { path: shown });
            }
        }

        let prev = running_bytes.fetch_add(spooled.len, Ordering::Relaxed);
        if prev.saturating_add(spooled.len) > max_total_bytes {
            *reader.total_bytes = spooled.len;
            reader.spool_buf = spooled.recycle_buf();
            return Ok(None);
        }

        let store_error = |source| CaptureError::Store {
            path: shown.clone(),
            source,
        };
        if reader
            .store
            .contains(&spooled.digest)
            .map_err(store_error)?
        {
            reader.carried.objects_reused += 1;
        } else {
            let expected = spooled.digest.clone();
            let store = reader.store;
            let (digest, len) = spooled
                .with_reader(|r| store.put(r, Some(&expected)))
                .map_err(io_error)?
                .map_err(store_error)?;
            if digest != expected || len != spooled.len {
                return Err(store_error(StoreError::DigestMismatch {
                    expected,
                    actual: digest,
                }));
            }
            reader.carried.objects_stored += 1;
            reader.carried.bytes_stored += len;
        }
        let file_bytes = spooled.len;
        let digest = spooled.digest.clone();
        reader.spool_buf = spooled.recycle_buf();
        reader.remember_stat_cache(candidate, &sig, &digest);
        let entry = Entry::File {
            path: candidate.rel.clone(),
            digest,
            size: file_bytes,
            executable: sig
                .executable()
                .unwrap_or(candidate.index_mode == Some(git::MODE_EXECUTABLE)),
        };
        return Ok(Some((Some(entry), before, file_bytes)));
    }
    Err(CaptureError::FileChanged {
        path: shown,
        attempts: READ_ATTEMPTS,
    })
}

/// A wildcard-free `include_ignored` entry is a required input: it must be
/// on disk in some root or among the selected paths.
fn require_declared_inputs(
    roots: &[RootSpec],
    rules: &Rules,
    listings: &[Listing],
) -> Result<(), CaptureError> {
    for pattern in rules.include_ignored.patterns() {
        let Some(literal) = pattern.literal_path() else {
            continue;
        };
        let on_disk = roots
            .iter()
            .any(|root| root.path.join(&literal).symlink_metadata().is_ok());
        let selected = || {
            listings
                .iter()
                .any(|listing| listing.candidates.iter().any(|c| pattern.covers(&c.rel)))
        };
        if !on_disk && !selected() {
            return Err(CaptureError::MissingDeclaredInput {
                pattern: pattern.raw().to_string(),
            });
        }
    }
    Ok(())
}

struct Reader<'a> {
    root: &'a Path,
    shown_prefix: String,
    listing: &'a Listing,
    policy: &'a CapturePolicy,
    store: &'a dyn ObjectStore,
    tuning: &'a Tuning<'a>,
    stat_cache: Option<&'a StatCache>,
    racy_cutoff: SystemTime,
    stat_updates: Vec<(String, StatEntry)>,
    carried: &'a mut Carried,
    total_bytes: &'a mut u64,
    dirs: DirCache,
    /// Per repository: whether its checkout uses real symlinks.
    symlink_support: Vec<Option<bool>>,
    warnings: Vec<String>,
    read_buf: Vec<u8>,
    spool_buf: Vec<u8>,
}

impl Reader<'_> {
    fn try_stat_cache(&self, candidate: &Candidate, sig: &Sig) -> Option<bella_core::ids::Digest> {
        if self.tuning.hooks.is_some() || candidate.index_mode == Some(git::MODE_SYMLINK) {
            return None;
        }
        let cache = self.stat_cache?;
        let key = sig.stat_key(self.racy_cutoff)?;
        let entry = cache.get(&candidate.abs)?;
        if entry.key != key {
            return None;
        }
        if sig.len <= git::LFS_POINTER_MAX_BYTES && !entry.not_lfs {
            return None;
        }
        if !self.store.contains(&entry.digest).unwrap_or(false) {
            return None;
        }
        Some(entry.digest.clone())
    }

    fn remember_stat_cache(
        &mut self,
        candidate: &Candidate,
        sig: &Sig,
        digest: &bella_core::ids::Digest,
    ) {
        if self.stat_cache.is_none() || candidate.index_mode == Some(git::MODE_SYMLINK) {
            return;
        }
        let Some(key) = sig.stat_key(self.racy_cutoff) else {
            return;
        };
        let Some(path_str) = candidate.abs.to_str() else {
            return;
        };
        self.stat_updates.push((
            path_str.to_string(),
            StatEntry {
                key,
                digest: digest.clone(),
                not_lfs: true,
            },
        ));
    }
    /// Capture one candidate: the manifest entry, if the path holds
    /// something to record, and what was observed there.
    fn capture(
        &mut self,
        candidate: &Candidate,
    ) -> Result<(Option<Entry>, Observed), CaptureError> {
        let shown = format!("{}{}", self.shown_prefix, candidate.rel);
        let io_error = |source| CaptureError::Io {
            path: shown.clone(),
            source,
        };
        for attempt in 1..=READ_ATTEMPTS {
            let before = observe(self.root, candidate, &mut self.dirs).map_err(io_error)?;
            let sig = match &before {
                Observed::Missing | Observed::Dir => {
                    self.refuse_path_behind_link(candidate)?;
                    return Ok((None, before));
                }
                Observed::Other => {
                    self.warnings.push(format!(
                        "`{shown}` is not a regular file, directory or symlink and was not captured"
                    ));
                    return Ok((None, before));
                }
                Observed::Symlink(target) => {
                    refuse_tracked_secret(candidate, &shown)?;
                    let target = target
                        .to_str()
                        .ok_or_else(|| CaptureError::Symlink {
                            path: shown.clone(),
                            target: target.to_string_lossy().into_owned(),
                            reason: "target is not valid UTF-8".into(),
                        })?
                        .to_string();
                    // Windows spells the separator of a link target `\`.
                    #[cfg(windows)]
                    let target = target.replace('\\', "/");
                    let entry = symlink_entry(candidate, &shown, target)?;
                    return Ok((Some(entry), before));
                }
                Observed::File(sig) => sig.clone(),
            };
            refuse_tracked_secret(candidate, &shown)?;
            let limit = self.policy.max_file_bytes;
            let too_large = |size| CaptureError::FileTooLarge {
                path: shown.clone(),
                size,
                limit,
            };
            if sig.len > limit {
                return Err(too_large(sig.len));
            }
            if let Some(digest) = self.try_stat_cache(candidate, &sig) {
                *self.total_bytes += sig.len;
                if *self.total_bytes > self.policy.max_total_bytes {
                    return Err(CaptureError::TotalTooLarge {
                        path: shown,
                        limit: self.policy.max_total_bytes,
                    });
                }
                self.carried.objects_reused += 1;
                let entry = Entry::File {
                    path: candidate.rel.clone(),
                    digest,
                    size: sig.len,
                    executable: sig
                        .executable()
                        .unwrap_or(candidate.index_mode == Some(git::MODE_EXECUTABLE)),
                };
                return Ok((Some(entry), before));
            }
            let hooks = self.tuning.hooks;
            let opened = || {
                if let Some(hooks) = hooks {
                    hooks.file_opened(&candidate.abs, &candidate.rel, attempt);
                }
            };
            let spool_buf = std::mem::take(&mut self.spool_buf);
            let read = Spooled::read_with_bufs(
                &candidate.abs,
                limit,
                self.tuning.spool_memory,
                &mut self.read_buf,
                spool_buf,
                opened,
            );
            let spooled = match read {
                Ok(spooled) => Some(spooled),
                Err(SpoolError::Vanished) => None,
                Err(SpoolError::TooLarge(size)) => return Err(too_large(size)),
                Err(SpoolError::Io(e)) => return Err(io_error(e)),
            };
            let after = observe(self.root, candidate, &mut self.dirs).map_err(io_error)?;
            let stable = spooled
                .as_ref()
                .is_some_and(|spooled| after == before && spooled.len == sig.len);
            let Some(mut spooled) = spooled.filter(|_| stable) else {
                tracing::debug!(path = %shown, attempt, "file changed while it was read");
                if attempt < READ_ATTEMPTS {
                    self.carried.read_retries += 1;
                }
                self.dirs.clear();
                continue;
            };
            let entry = self.record(candidate, &shown, &sig, &mut spooled)?;
            self.spool_buf = spooled.recycle_buf();
            return Ok((Some(entry), before));
        }
        Err(CaptureError::FileChanged {
            path: shown,
            attempts: READ_ATTEMPTS,
        })
    }

    /// A path that git lists although a directory above it is a link (a
    /// junction on Windows) cannot be captured: links are not followed, and
    /// leaving the files out without a word would break the build that
    /// needs them. A tracked path in that position is one git itself
    /// reports as deleted where links are real symlinks, so it is absent.
    fn refuse_path_behind_link(&self, candidate: &Candidate) -> Result<(), CaptureError> {
        if candidate.class == Class::Tracked && cfg!(unix) {
            return Ok(());
        }
        match link_above(self.root, &candidate.rel) {
            Some((dir, target)) => Err(CaptureError::Symlink {
                path: format!("{}{dir}", self.shown_prefix),
                target: target.to_string_lossy().into_owned(),
                reason: format!(
                    "`{}` is listed below this directory link, and links are not followed; \
                     exclude the link or replace it with a directory",
                    candidate.rel
                ),
            }),
            None => Ok(()),
        }
    }

    /// Turn one stable read into a manifest entry, storing its object.
    fn record(
        &mut self,
        candidate: &Candidate,
        shown: &str,
        sig: &Sig,
        spooled: &mut Spooled,
    ) -> Result<Entry, CaptureError> {
        let io_error = |source| CaptureError::Io {
            path: shown.to_string(),
            source,
        };
        let repo = candidate
            .repo
            .map(|index| (index, &self.listing.repos[index]));

        // A checkout without symlink support writes a link as a small file
        // holding its target; git still treats that file as the link.
        if candidate.index_mode == Some(git::MODE_SYMLINK)
            && spooled.len <= SYMLINK_PLACEHOLDER_MAX_BYTES
            && let Some((index, repo)) = repo
        {
            let supported = match self.symlink_support[index] {
                Some(known) => known,
                None => {
                    let known = git::config_bool(&repo.dir, "core.symlinks")? != Some(false);
                    self.symlink_support[index] = Some(known);
                    known
                }
            };
            if !supported {
                let bytes = spooled.bytes().map_err(io_error)?;
                let target = String::from_utf8(bytes).map_err(|e| CaptureError::Symlink {
                    path: shown.to_string(),
                    target: String::from_utf8_lossy(e.as_bytes()).into_owned(),
                    reason: "target is not valid UTF-8".into(),
                })?;
                return symlink_entry(candidate, shown, target);
            }
        }

        if spooled.len <= git::LFS_POINTER_MAX_BYTES
            && let Some((_, repo)) = repo
        {
            let is_lfs = match spooled.as_slice() {
                Some(slice) => git::is_lfs_pointer(slice),
                None => git::is_lfs_pointer(&spooled.bytes().map_err(io_error)?),
            };
            if is_lfs && git::has_lfs_filter(&repo.dir, &candidate.rel[candidate.prefix_len..])? {
                return Err(CaptureError::LfsNotHydrated {
                    path: shown.to_string(),
                });
            }
        }

        *self.total_bytes += spooled.len;
        if *self.total_bytes > self.policy.max_total_bytes {
            return Err(CaptureError::TotalTooLarge {
                path: shown.to_string(),
                limit: self.policy.max_total_bytes,
            });
        }

        let store_error = |source| CaptureError::Store {
            path: shown.to_string(),
            source,
        };
        if self.store.contains(&spooled.digest).map_err(store_error)? {
            self.carried.objects_reused += 1;
        } else {
            let expected = spooled.digest.clone();
            let store = self.store;
            let (digest, len) = spooled
                .with_reader(|reader| store.put(reader, Some(&expected)))
                .map_err(io_error)?
                .map_err(store_error)?;
            if digest != expected || len != spooled.len {
                return Err(store_error(StoreError::DigestMismatch {
                    expected,
                    actual: digest,
                }));
            }
            self.carried.objects_stored += 1;
            self.carried.bytes_stored += len;
        }

        self.remember_stat_cache(candidate, sig, &spooled.digest);
        Ok(Entry::File {
            path: candidate.rel.clone(),
            digest: spooled.digest.clone(),
            size: spooled.len,
            // Without mode bits on disk the index is the only record.
            executable: sig
                .executable()
                .unwrap_or(candidate.index_mode == Some(git::MODE_EXECUTABLE)),
        })
    }
}

/// A tracked path that matches a secret pattern fails the capture once it
/// is known to exist.
fn refuse_tracked_secret(candidate: &Candidate, shown: &str) -> Result<(), CaptureError> {
    match (&candidate.secret, candidate.class) {
        (Some(pattern), Class::Tracked) => Err(CaptureError::TrackedSecret {
            path: shown.to_string(),
            pattern: pattern.clone(),
        }),
        _ => Ok(()),
    }
}

fn symlink_entry(
    candidate: &Candidate,
    shown: &str,
    target: String,
) -> Result<Entry, CaptureError> {
    match validate_symlink(&candidate.rel, &target) {
        Ok(()) => Ok(Entry::Symlink {
            path: candidate.rel.clone(),
            target,
        }),
        Err(reason) => Err(CaptureError::Symlink {
            path: shown.to_string(),
            target,
            reason,
        }),
    }
}

/// List and examine every root again. Returns the first path that is not
/// what the pass captured: created, removed, modified or reclassified.
fn changed_since(
    roots: &[RootSpec],
    rules: &Rules,
    done: &[RootPass],
) -> Result<Option<String>, CaptureError> {
    for (root, pass) in roots.iter().zip(done) {
        let prefix = shown_prefix(root);
        let now = enumerate(&root.path, rules, &prefix)?;
        if let Some(rel) = first_difference(&pass.listing.candidates, &now.candidates) {
            return Ok(Some(format!("{prefix}{rel}")));
        }
        if now.excluded_secrets != pass.listing.excluded_secrets {
            let before: BTreeSet<&String> = pass.listing.excluded_secrets.iter().collect();
            let after: BTreeSet<&String> = now.excluded_secrets.iter().collect();
            let path = before.symmetric_difference(&after).next();
            return Ok(Some(path.map(|p| p.to_string()).unwrap_or_default()));
        }
        let n = pass.listing.candidates.len();
        if n >= 64 {
            let workers = std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(4)
                .clamp(1, 16)
                .min((n / 32).max(1));
            if workers > 1 {
                let next = AtomicUsize::new(0);
                let first_hit = AtomicUsize::new(usize::MAX);
                const CHUNK: usize = 32;
                let check_worker = || -> Option<(usize, Result<String, CaptureError>)> {
                    let mut dirs = DirCache::default();
                    let mut best: Option<(usize, Result<String, CaptureError>)> = None;
                    loop {
                        let start = next.fetch_add(CHUNK, Ordering::Relaxed);
                        if start >= n || start >= first_hit.load(Ordering::Relaxed) {
                            break;
                        }
                        let end = (start + CHUNK).min(n);
                        for idx in start..end {
                            if idx >= first_hit.load(Ordering::Relaxed) {
                                break;
                            }
                            let candidate = &pass.listing.candidates[idx];
                            let captured = &pass.observed[idx];
                            match observe(&root.path, candidate, &mut dirs) {
                                Ok(current) if current == *captured => {}
                                Ok(_) => {
                                    first_hit.fetch_min(idx, Ordering::Relaxed);
                                    best = Some((idx, Ok(format!("{prefix}{}", candidate.rel))));
                                    break;
                                }
                                Err(source) => {
                                    first_hit.fetch_min(idx, Ordering::Relaxed);
                                    best = Some((
                                        idx,
                                        Err(CaptureError::Io {
                                            path: format!("{prefix}{}", candidate.rel),
                                            source,
                                        }),
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                    best
                };
                let hits: Vec<_> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers - 1);
                    for _ in 1..workers {
                        handles.push(scope.spawn(check_worker));
                    }
                    let mut all = Vec::with_capacity(workers);
                    if let Some(hit) = check_worker() {
                        all.push(hit);
                    }
                    for handle in handles {
                        if let Ok(Some(hit)) = handle.join() {
                            all.push(hit);
                        }
                    }
                    all
                });
                if let Some((_, earliest)) = hits.into_iter().min_by_key(|(idx, _)| *idx) {
                    return Ok(Some(earliest?));
                }
                continue;
            }
        }
        let mut dirs = DirCache::default();
        for (candidate, captured) in pass.listing.candidates.iter().zip(&pass.observed) {
            let current =
                observe(&root.path, candidate, &mut dirs).map_err(|source| CaptureError::Io {
                    path: format!("{prefix}{}", candidate.rel),
                    source,
                })?;
            if current != *captured {
                return Ok(Some(format!("{prefix}{}", candidate.rel)));
            }
        }
    }
    Ok(None)
}

/// Facts about a tree that decide where it can be materialized: the first
/// reason it cannot exist on Windows, whether it needs a case-sensitive
/// filesystem, and whether it has symlinks.
pub(crate) fn tree_facts(manifest: &Manifest) -> (Option<String>, bool, bool) {
    fn note_borrowed<'a>(
        paths: &mut HashSet<Cow<'a, str>>,
        path: &'a str,
        windows_incompatible: &mut Option<String>,
    ) {
        if windows_incompatible.is_none() {
            *windows_incompatible =
                windows_incompatibility(path).map(|reason| format!("`{path}`: {reason}"));
        }
        if paths.insert(Cow::Borrowed(path)) {
            let mut cur = path;
            while let Some((parent, _)) = cur.rsplit_once('/') {
                if !paths.insert(Cow::Borrowed(parent)) {
                    break;
                }
                cur = parent;
            }
        }
    }

    let mut windows_incompatible = None;
    let mut has_symlinks = false;
    // Every path and every directory above it: `Dir/a` and `dir/b` collide
    // through their directories although the full paths differ.
    let est: usize = manifest.roots.iter().map(|r| r.entries.len()).sum();
    let mut paths: HashSet<Cow<'_, str>> = HashSet::with_capacity(est + est / 4);
    for root in &manifest.roots {
        if root.mount == "." {
            for entry in &root.entries {
                let path = entry.path();
                note_borrowed(&mut paths, path, &mut windows_incompatible);
                if let Entry::Symlink { target, .. } = entry {
                    has_symlinks = true;
                    let names: Vec<&str> = target
                        .split('/')
                        .filter(|c| !matches!(*c, "" | "." | ".."))
                        .collect();
                    if windows_incompatible.is_none()
                        && let Some(reason) = windows_incompatibility(&names.join("/"))
                    {
                        windows_incompatible =
                            Some(format!("symlink `{path}` -> `{target}`: {reason}"));
                    }
                }
            }
        } else {
            note_borrowed(&mut paths, &root.mount, &mut windows_incompatible);
            let base = format!("{}/", root.mount);
            for entry in &root.entries {
                let path = format!("{base}{}", entry.path());
                if windows_incompatible.is_none() {
                    windows_incompatible =
                        windows_incompatibility(&path).map(|reason| format!("`{path}`: {reason}"));
                }
                let mut cur: &str = &path;
                while let Some((parent, _)) = cur.rsplit_once('/') {
                    if paths.contains(parent) {
                        break;
                    }
                    paths.insert(Cow::Owned(parent.to_string()));
                    cur = parent;
                }
                if let Entry::Symlink { target, .. } = entry {
                    has_symlinks = true;
                    let names: Vec<&str> = target
                        .split('/')
                        .filter(|c| !matches!(*c, "" | "." | ".."))
                        .collect();
                    if windows_incompatible.is_none()
                        && let Some(reason) = windows_incompatibility(&names.join("/"))
                    {
                        windows_incompatible =
                            Some(format!("symlink `{path}` -> `{target}`: {reason}"));
                    }
                }
                paths.insert(Cow::Owned(path));
            }
        }
    }
    let case_sensitive_only = has_collisions(paths.iter().map(Cow::as_ref));
    (windows_incompatible, case_sensitive_only, has_symlinks)
}

fn describe(
    done: Vec<RootPass>,
    consistency: Consistency,
    clock: &dyn Clock,
    carried: &Carried,
    passes: u32,
    mut warnings: Vec<String>,
) -> Result<CaptureResult, CaptureError> {
    let mut excluded_secrets = Vec::new();
    let mut provenance = Vec::with_capacity(done.len());
    let mut roots = Vec::with_capacity(done.len());
    for pass in done {
        excluded_secrets.extend(pass.listing.excluded_secrets);
        warnings.extend(pass.listing.warnings);
        warnings.extend(pass.warnings);
        roots.push(RootManifest {
            mount: pass.provenance.mount.clone(),
            entries: pass.entries,
        });
        provenance.push(pass.provenance);
    }
    excluded_secrets.sort();
    provenance.sort_by(|a, b| a.mount.as_bytes().cmp(b.mount.as_bytes()));

    let manifest = Manifest::new(roots);
    manifest.validate().map_err(|error| match error {
        // The same failure as a single link that leaves its root, found by
        // following the links through each other.
        ManifestError::SymlinkEscapes {
            mount,
            path,
            target,
        } => CaptureError::Symlink {
            path: if mount == "." {
                path
            } else {
                format!("{mount}/{path}")
            },
            target,
            reason: "the target leaves the source root when followed through other links".into(),
        },
        other => CaptureError::Manifest(other),
    })?;
    let (windows_incompatible, case_sensitive_only, has_symlinks) = tree_facts(&manifest);
    let symlinks = manifest
        .roots
        .iter()
        .flat_map(|root| &root.entries)
        .filter(|entry| matches!(entry, Entry::Symlink { .. }))
        .count() as u64;
    Ok(CaptureResult {
        snapshot_id: manifest.id(),
        stats: CaptureStats {
            files: manifest.file_count(),
            symlinks,
            bytes: manifest.total_bytes(),
            objects_stored: carried.objects_stored,
            bytes_stored: carried.bytes_stored,
            objects_reused: carried.objects_reused,
            read_retries: carried.read_retries,
            passes,
        },
        meta: SnapshotMeta {
            consistency,
            captured_at: clock.now(),
            roots: provenance,
            windows_incompatible,
            case_sensitive_only,
            has_symlinks,
        },
        manifest,
        excluded_secrets,
        warnings,
    })
}
