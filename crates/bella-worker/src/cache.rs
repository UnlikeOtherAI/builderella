//! Read-through object cache in front of the controller's object store.

use bella_core::AttemptId;
use bella_core::ids::Digest;
use bella_core::store::{ObjectStore, StoreError};
use bella_store::{FsStore, GcReport, StoreOptions, Verification};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// A local [`FsStore`] that fetches what it lacks from the remote store and
/// keeps it.
///
/// * `open` serves from the local store when the object is there. Otherwise
///   it copies the object from the remote store into the local one, which
///   verifies the bytes against the digest while storing them, and then
///   serves the local copy. Readers verify again at end of stream.
/// * Objects pinned for an attempt are never collected. An attempt pins its
///   manifest when its offer is held and every file object before the first
///   one is fetched, and unpins when it is released.
pub(crate) struct ObjectCache {
    local: FsStore,
    remote: Arc<dyn ObjectStore>,
    pins: Mutex<BTreeMap<AttemptId, BTreeSet<Digest>>>,
    pins_gen: AtomicU64,
}

impl ObjectCache {
    pub(crate) fn open(root: &Path, remote: Arc<dyn ObjectStore>) -> Result<Self, StoreError> {
        Ok(Self {
            local: FsStore::open_with(
                root,
                StoreOptions {
                    durable: false,
                    ..StoreOptions::default()
                },
            )?,
            remote,
            pins: Mutex::new(BTreeMap::new()),
            pins_gen: AtomicU64::new(0),
        })
    }

    fn pins(&self) -> MutexGuard<'_, BTreeMap<AttemptId, BTreeSet<Digest>>> {
        self.pins.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The controller's store, for uploads.
    pub(crate) fn remote(&self) -> &dyn ObjectStore {
        self.remote.as_ref()
    }

    /// Is the object already in the local store?
    pub(crate) fn has_local(&self, digest: &Digest) -> bool {
        self.local.contains(digest).unwrap_or(false)
    }

    /// Return the deduplicated subset of `digests` not currently in the local
    /// store, using parallel `stat` calls for large manifests.
    pub(crate) fn missing_local(&self, digests: &[Digest]) -> Vec<Digest> {
        match self.local.contains_many(digests) {
            Ok(missing) => missing,
            Err(_) => digests
                .iter()
                .filter(|digest| !self.has_local(digest))
                .cloned()
                .collect(),
        }
    }

    /// Protect `digests` from collection for as long as `attempt` is pinned.
    pub(crate) fn pin(&self, attempt: &AttemptId, digests: impl IntoIterator<Item = Digest>) {
        let mut pins = self.pins();
        self.pins_gen.fetch_add(1, Ordering::SeqCst);
        pins.entry(attempt.clone()).or_default().extend(digests);
    }

    pub(crate) fn unpin(&self, attempt: &AttemptId) {
        let mut pins = self.pins();
        self.pins_gen.fetch_add(1, Ordering::SeqCst);
        pins.remove(attempt);
    }

    fn is_pinned(&self, digest: &Digest) -> bool {
        self.pins().values().any(|set| set.contains(digest))
    }

    /// Delete local objects that no pinned attempt needs and that were
    /// fetched at least `retention` ago. Liveness is checked again
    /// immediately before each delete (see [`FsStore::gc`]).
    pub(crate) fn gc(&self, retention: Duration) -> Result<GcReport, StoreError> {
        let (snap_gen, pinned_snapshot) = {
            let pins = self.pins();
            let generation = self.pins_gen.load(Ordering::Acquire);
            let mut set = HashSet::new();
            for digests in pins.values() {
                set.extend(digests.iter().cloned());
            }
            (generation, set)
        };
        self.local.gc(
            &|digest| {
                if self.pins_gen.load(Ordering::Acquire) == snap_gen {
                    pinned_snapshot.contains(digest)
                } else {
                    self.is_pinned(digest)
                }
            },
            retention,
        )
    }

    /// Drop the local copy of `digest` if it no longer verifies, so the
    /// next `open` fetches it again. Returns `true` when a damaged copy was
    /// removed.
    pub(crate) fn discard_if_corrupt(&self, digest: &Digest) -> bool {
        match self.local.verify(digest) {
            Ok(Verification::Corrupt { reason }) => {
                tracing::warn!(%digest, %reason, "removing a damaged object from the local cache");
                matches!(self.local.remove(digest), Ok(true))
            }
            _ => false,
        }
    }

    /// Fetch the `digests` the local store lacks, `threads` at a time, and
    /// return how many were fetched. A snapshot holds thousands of small
    /// objects, and one request at a time spends nearly all its time
    /// waiting on the network. A failed fetch is left for the caller's own
    /// read to report. Stops early once `stop` returns true.
    pub(crate) fn prefetch(
        &self,
        digests: &[Digest],
        threads: usize,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> usize {
        let next = AtomicUsize::new(0);
        let fetched = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..threads.clamp(1, digests.len().max(1)) {
                scope.spawn(|| {
                    while !stop() {
                        let Some(digest) = digests.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        if !self.has_local(digest) && self.fetch(digest).is_ok() {
                            fetched.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        fetched.into_inner()
    }

    fn fetch(&self, digest: &Digest) -> Result<(), StoreError> {
        if self
            .remote
            .fetch_compressed_into(digest, &mut |reader| {
                self.local.put_compressed(reader, digest)
            })?
            .is_some()
        {
            return Ok(());
        }
        let mut reader = self.remote.open(digest)?;
        self.local.put(&mut reader, Some(digest))?;
        Ok(())
    }
}

impl ObjectStore for ObjectCache {
    fn contains(&self, digest: &Digest) -> Result<bool, StoreError> {
        if self.local.contains(digest)? {
            return Ok(true);
        }
        self.remote.contains(digest)
    }

    /// Uploads go to the controller's store; the cache holds only what was
    /// fetched.
    fn put(
        &self,
        reader: &mut dyn Read,
        expected: Option<&Digest>,
    ) -> Result<(Digest, u64), StoreError> {
        self.remote.put(reader, expected)
    }

    fn open(&self, digest: &Digest) -> Result<Box<dyn Read + Send>, StoreError> {
        match self.local.open(digest) {
            Ok(reader) => Ok(reader),
            Err(StoreError::NotFound(_)) => {
                self.fetch(digest)?;
                self.local.open(digest)
            }
            Err(error) => Err(error),
        }
    }

    fn size(&self, digest: &Digest) -> Result<Option<u64>, StoreError> {
        match self.local.size(digest)? {
            Some(size) => Ok(Some(size)),
            None => self.remote.size(digest),
        }
    }

    fn verifies_on_open(&self) -> bool {
        self.local.verifies_on_open()
    }

    fn read_small_verified(
        &self,
        digest: &Digest,
        expected_len: u64,
        out: &mut [u8],
    ) -> Option<Result<usize, StoreError>> {
        match self.local.read_small_verified(digest, expected_len, out) {
            Some(Err(StoreError::NotFound(_))) => match self.fetch(digest) {
                Ok(()) => self.local.read_small_verified(digest, expected_len, out),
                Err(error) => Some(Err(error)),
            },
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::store::{MemStore, get_bytes, put_bytes};

    fn cache() -> (tempfile::TempDir, Arc<MemStore>, ObjectCache) {
        let dir = tempfile::tempdir().unwrap();
        let remote = Arc::new(MemStore::new());
        let cache = ObjectCache::open(&dir.path().join("cache"), remote.clone()).unwrap();
        (dir, remote, cache)
    }

    #[test]
    fn objects_are_fetched_once_and_served_locally() {
        let (_dir, remote, cache) = cache();
        let digest = put_bytes(remote.as_ref(), b"source file").unwrap();
        assert!(!cache.has_local(&digest));
        assert_eq!(get_bytes(&cache, &digest).unwrap(), b"source file");
        assert!(cache.has_local(&digest));
        // Uploads go to the remote store, not into the cache.
        let uploaded = cache.put(&mut &b"artifact"[..], None).unwrap().0;
        assert!(remote.contains(&uploaded).unwrap());
        assert!(!cache.has_local(&uploaded));
    }

    #[test]
    fn prefetch_fetches_only_what_is_missing_and_stops_when_asked() {
        let (_dir, remote, cache) = cache();
        let digests: Vec<Digest> = (0..40)
            .map(|i| put_bytes(remote.as_ref(), format!("object {i}").as_bytes()).unwrap())
            .collect();
        get_bytes(&cache, &digests[0]).unwrap();
        assert_eq!(cache.prefetch(&digests, 8, &|| false), 39);
        assert!(digests.iter().all(|digest| cache.has_local(digest)));
        assert_eq!(cache.prefetch(&digests, 8, &|| false), 0);

        let (_dir, remote, cache) = self::cache();
        let digests: Vec<Digest> = (0..10)
            .map(|i| put_bytes(remote.as_ref(), format!("other {i}").as_bytes()).unwrap())
            .collect();
        assert_eq!(cache.prefetch(&digests, 4, &|| true), 0);
        assert!(!cache.has_local(&digests[0]));
    }

    /// a46 at the worker's level: collection never removes an object that
    /// a held attempt still needs, however old it is.
    #[test]
    fn a46_collection_spares_objects_pinned_by_held_attempts() {
        let (_dir, remote, cache) = cache();
        let needed = put_bytes(remote.as_ref(), b"needed").unwrap();
        let spare = put_bytes(remote.as_ref(), b"spare").unwrap();
        get_bytes(&cache, &needed).unwrap();
        get_bytes(&cache, &spare).unwrap();
        let attempt = AttemptId::derive(b"held");
        cache.pin(&attempt, [needed.clone()]);
        cache.gc(Duration::ZERO).unwrap();
        assert!(cache.has_local(&needed), "a pinned object was collected");
        assert!(!cache.has_local(&spare), "an unneeded object was kept");
        cache.unpin(&attempt);
        cache.gc(Duration::ZERO).unwrap();
        assert!(!cache.has_local(&needed));
    }
}
