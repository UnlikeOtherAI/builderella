//! Persistent local stat-to-digest cache for accelerating repeated working-tree captures.
//!
//! A cache hit skips re-reading and re-hashing an unchanged file only when:
//! * its full filesystem signature (size, mtime, and Unix inode/ctime/mode or Windows creation time) matches;
//! * its mtime is strictly older than the racy-mtime safety cutoff (2 seconds before capture start);
//! * the referenced digest is confirmed present in the local object store; and
//! * the candidate is neither a symlink nor a potential symlink placeholder or unverified LFS pointer.
//!
//! End-of-pass tree verification (`changed_since`) still runs on every capture, preserving
//! consistency guarantees unchanged.

use crate::read::Sig;
use bella_core::ids::Digest;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HEADER: &str = "bella-stat-cache-v1";
/// Maximum entries kept on disk per workspace stat cache.
const MAX_ENTRIES: usize = 100_000;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
/// Files modified within this window before capture start are always re-read (racy-mtime guard).
pub(crate) const RACY_MTIME_WINDOW: Duration = Duration::from_secs(2);

/// Platform-specific metadata fingerprint derived from [`Sig`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatKey {
    pub len: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub a: u64,
    pub b: u64,
    pub c: u64,
    pub d: i64,
    pub e: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatEntry {
    pub key: StatKey,
    pub digest: Digest,
    /// `true` when the file was verified not to be a Git LFS pointer (or is larger than LFS max).
    pub not_lfs: bool,
}

/// Loaded stat cache shared read-only across capture worker threads.
#[derive(Default)]
pub(crate) struct StatCache {
    entries: HashMap<String, StatEntry>,
    dirty: bool,
}

impl StatCache {
    pub(crate) fn load(path: &Path) -> Self {
        let Ok(file) = fs::File::open(path) else {
            return Self::default();
        };
        let mut reader = BufReader::new(file);
        let mut first = String::new();
        if reader.read_line(&mut first).is_err() || first.trim_end() != HEADER {
            return Self::default();
        }
        let mut entries = HashMap::new();
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
            if let Some((path_key, entry)) = parse_line(line.trim_end_matches(['\r', '\n'])) {
                entries.insert(path_key, entry);
                if entries.len() >= MAX_ENTRIES {
                    break;
                }
            }
            line.clear();
        }
        Self {
            entries,
            dirty: false,
        }
    }

    pub(crate) fn get(&self, abs: &Path) -> Option<&StatEntry> {
        let key = abs.to_str()?;
        self.entries.get(key)
    }

    pub(crate) fn merge(&mut self, updates: Vec<(String, StatEntry)>) {
        for (path, entry) in updates {
            let changed = self.entries.get(&path) != Some(&entry);
            if changed {
                self.entries.insert(path, entry);
                self.dirty = true;
            }
        }
    }

    pub(crate) fn save(&self, path: &Path) {
        if !self.dirty {
            return;
        }
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
        let write_ok = (|| -> std::io::Result<()> {
            let file = fs::File::create(&tmp)?;
            let mut out = BufWriter::new(file);
            writeln!(out, "{HEADER}")?;
            for (path_key, entry) in self.entries.iter().take(MAX_ENTRIES) {
                if path_key.contains('\n') || path_key.contains('\r') || path_key.contains('\t') {
                    continue;
                }
                let k = &entry.key;
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    k.len,
                    k.mtime_sec,
                    k.mtime_nsec,
                    k.a,
                    k.b,
                    k.c,
                    k.d,
                    k.e,
                    u8::from(entry.not_lfs),
                    entry.digest.as_str(),
                    path_key
                )?;
            }
            out.flush()
        })();
        if write_ok.is_err() {
            let _ = fs::remove_file(&tmp);
            return;
        }
        if fs::rename(&tmp, path).is_err() {
            // Windows does not always replace an existing destination atomically via `rename`.
            let _ = fs::remove_file(path);
            if fs::rename(&tmp, path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn parse_line(line: &str) -> Option<(String, StatEntry)> {
    let mut parts = line.splitn(11, '\t');
    let len = parts.next()?.parse().ok()?;
    let mtime_sec = parts.next()?.parse().ok()?;
    let mtime_nsec = parts.next()?.parse().ok()?;
    let a = parts.next()?.parse().ok()?;
    let b = parts.next()?.parse().ok()?;
    let c = parts.next()?.parse().ok()?;
    let d = parts.next()?.parse().ok()?;
    let e = parts.next()?.parse().ok()?;
    let not_lfs = match parts.next()? {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    let digest: Digest = parts.next()?.parse().ok()?;
    let path_key = parts.next()?.to_string();
    if path_key.is_empty() {
        return None;
    }
    Some((
        path_key,
        StatEntry {
            key: StatKey {
                len,
                mtime_sec,
                mtime_nsec,
                a,
                b,
                c,
                d,
                e,
            },
            digest,
            not_lfs,
        },
    ))
}

pub(crate) fn system_time_parts(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            (-(d.as_secs() as i64), d.subsec_nanos())
        }
    }
}

impl Sig {
    /// Convert this file signature into a cacheable key when its mtime is present
    /// and strictly older than `racy_cutoff`.
    pub(crate) fn stat_key(&self, racy_cutoff: SystemTime) -> Option<StatKey> {
        let modified = self.modified?;
        if modified >= racy_cutoff {
            return None;
        }
        let (mtime_sec, mtime_nsec) = system_time_parts(modified);
        #[cfg(unix)]
        let (a, b, c, d, e) = (
            self.inode.0,
            self.inode.1,
            u64::from(self.inode.2),
            self.inode.3,
            self.inode.4,
        );
        #[cfg(windows)]
        let (a, b, c, d, e) = match self.created {
            Some(created) => {
                let (sec, nsec) = system_time_parts(created);
                (sec as u64, u64::from(nsec), 0, 0, 0)
            }
            None => (0, 0, 0, 0, 0),
        };
        #[cfg(not(any(unix, windows)))]
        let (a, b, c, d, e) = (0, 0, 0, 0, 0);

        Some(StatKey {
            len: self.len,
            mtime_sec,
            mtime_nsec,
            a,
            b,
            c,
            d,
            e,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_entries_across_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("stat-cache.tsv");
        let mut cache = StatCache::default();
        let entry = StatEntry {
            key: StatKey {
                len: 42,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 123_456,
                a: 1,
                b: 2,
                c: 0o100644,
                d: 1_700_000_000,
                e: 123_456,
            },
            digest: Digest::of_bytes(b"hello"),
            not_lfs: true,
        };
        cache.merge(vec![("/repo/src/lib.rs".into(), entry.clone())]);
        cache.save(&file);
        let loaded = StatCache::load(&file);
        assert_eq!(loaded.get(Path::new("/repo/src/lib.rs")), Some(&entry));
    }

    #[test]
    fn stat_cache_reuses_unchanged_files_and_invalidates_on_edit() {
        use crate::{CapturePolicy, RootSpec, capture_with_stat_cache};
        use bella_core::store::MemStore;

        let root_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_file = cache_dir.path().join("stat-cache-v1.tsv");

        let file_a = root_dir.path().join("hello.txt");
        fs::write(&file_a, b"version-1").unwrap();
        // Push mtime back by 10 seconds so it is strictly older than the 2s racy-mtime cutoff.
        let past = SystemTime::now() - Duration::from_secs(10);
        let f = fs::File::options().write(true).open(&file_a).unwrap();
        f.set_modified(past).unwrap();
        drop(f);

        let store = MemStore::new();
        let roots = [RootSpec::single(root_dir.path())];
        let policy = CapturePolicy::default();

        let first =
            capture_with_stat_cache(&roots, &policy, &store, None, Some(&cache_file)).unwrap();
        assert_eq!(first.stats.objects_stored, 1);
        assert_eq!(first.stats.objects_reused, 0);

        // Second capture with identical old mtime hits the stat cache cleanly.
        let second =
            capture_with_stat_cache(&roots, &policy, &store, None, Some(&cache_file)).unwrap();
        assert_eq!(second.snapshot_id, first.snapshot_id);
        assert_eq!(second.stats.objects_stored, 0);
        assert_eq!(second.stats.objects_reused, 1);

        // Editing the file invalidates the stat cache and changes the snapshot ID.
        fs::write(&file_a, b"version-2-modified").unwrap();
        let third =
            capture_with_stat_cache(&roots, &policy, &store, None, Some(&cache_file)).unwrap();
        assert_ne!(third.snapshot_id, first.snapshot_id);
        assert_eq!(third.stats.objects_stored, 1);
    }
}
