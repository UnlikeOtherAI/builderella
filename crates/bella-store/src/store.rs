//! [`FsStore`]: the filesystem object store.

use crate::format::{self, BodyReader, HEADER_LEN, Header};
use bella_core::ids::DigestWriter;
use bella_core::store::{ObjectStore, StoreError};
use bella_core::{Clock, Digest, SystemClock, defaults};
use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const OBJECTS_DIR: &str = "objects";
const TMP_DIR: &str = "tmp";
const LOCK_FILE: &str = "lock";
const LAYOUT_FILE: &str = "VERSION";
const LAYOUT_VERSION: &str = "1";
const TEMP_SUFFIX: &str = ".tmp";
const TEMP_NAME_ATTEMPTS: usize = 64;
const COPY_CHUNK: usize = 64 * 1024;

/// Settings for [`FsStore::open_with`].
#[derive(Clone)]
pub struct StoreOptions {
    /// Largest uncompressed object `put` and `put_compressed` accept.
    /// Defaults to [`defaults::MAX_OBJECT_BYTES`].
    pub max_object_bytes: u64,
    /// Clock used to stamp objects when they are published or re-put, and
    /// to measure their age during garbage collection. Temporary files are
    /// timestamped by the operating system as they are written, so their
    /// age is always measured against the system clock.
    pub clock: Arc<dyn Clock>,
    /// Flush each object to the disk before it counts as stored, so a crash
    /// or power loss never leaves a published object damaged. On by
    /// default. Off only for a store that is thrown away when its process
    /// ends, such as the spool a snapshot is captured into before upload:
    /// flushing every one of tens of thousands of small files is what makes
    /// a capture slow, on Windows above all.
    pub durable: bool,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            max_object_bytes: defaults::MAX_OBJECT_BYTES,
            clock: Arc::new(SystemClock),
            durable: true,
        }
    }
}

impl fmt::Debug for StoreOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreOptions")
            .field("max_object_bytes", &self.max_object_bytes)
            .finish_non_exhaustive()
    }
}

/// Object count and size on disk, from [`FsStore::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// Number of published objects.
    pub objects: u64,
    /// Bytes those objects occupy as stored (compressed, headers included).
    pub stored_bytes: u64,
}

/// What one [`FsStore::gc`] pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Objects deleted: not live and at least `grace` old.
    pub objects_removed: u64,
    /// Objects kept because `is_live` returned true, on either check.
    pub objects_live: u64,
    /// Objects that are not live but were published or refreshed less than
    /// `grace` ago.
    pub objects_in_grace: u64,
    /// Temporary files deleted.
    pub temps_removed: u64,
    /// Temporary files younger than `grace`, left alone.
    pub temps_in_grace: u64,
    /// Stored bytes released by the deleted objects and temporary files.
    pub bytes_freed: u64,
    /// Entries that could not be examined or deleted. Each is logged; the
    /// pass continues past them.
    pub failed: u64,
}

/// Result of [`FsStore::verify`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verification {
    /// The object decodes to `len` bytes that hash to its digest.
    Valid { len: u64 },
    /// No object with that digest is stored.
    Missing,
    /// The stored file is damaged: bad header, bad or truncated frame,
    /// wrong length, trailing data, or content that does not match the
    /// digest.
    Corrupt { reason: String },
}

/// What [`FsStore::repair`] and [`FsStore::repair_compressed`] found under
/// the digest and did about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repaired {
    /// The stored object was intact. It was kept, the supplied copy was
    /// discarded and the grace period was restarted, as a `put` would.
    Intact,
    /// The stored object was damaged and the supplied copy has taken its
    /// place. `reason` is what [`FsStore::verify`] reported.
    Replaced { reason: String },
    /// Nothing was stored under the digest; the supplied copy was published.
    Stored,
}

struct PublishLockState {
    file: File,
    shared: usize,
    exclusive: bool,
    exclusive_waiters: usize,
}

/// Refcounted in-process + cross-process advisory lock on `lock`.
///
/// Concurrent `put` threads inside one process share a single OS `flock(LOCK_SH)`
/// without paying `open/flock/unlock/close` per file, while releasing the OS
/// lock immediately when the last in-process holder drops so another process's
/// `gc`/`remove` never starves.
struct PublishLock {
    state: Mutex<PublishLockState>,
    changed: Condvar,
}

impl PublishLock {
    fn new(file: File) -> Self {
        Self {
            state: Mutex::new(PublishLockState {
                file,
                shared: 0,
                exclusive: false,
                exclusive_waiters: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn acquire_shared(&self) -> io::Result<SharedLock<'_>> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while st.exclusive || st.exclusive_waiters > 0 {
            st = self
                .changed
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if st.shared == 0 {
            retry_interrupted(|| st.file.lock_shared())?;
        }
        st.shared += 1;
        Ok(SharedLock(self))
    }

    fn acquire_exclusive(&self) -> io::Result<ExclusiveLock<'_>> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.exclusive_waiters += 1;
        while st.exclusive || st.shared > 0 {
            st = self
                .changed
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner);
        }
        st.exclusive_waiters -= 1;
        if let Err(err) = retry_interrupted(|| st.file.lock()) {
            self.changed.notify_all();
            return Err(err);
        }
        st.exclusive = true;
        Ok(ExclusiveLock(self))
    }

    fn release_shared(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.shared -= 1;
        if st.shared == 0 {
            let _ = st.file.unlock();
            if st.exclusive_waiters > 0 {
                self.changed.notify_all();
            }
        }
    }

    fn release_exclusive(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = st.file.unlock();
        st.exclusive = false;
        self.changed.notify_all();
    }
}

/// Content-addressed object store in a directory.
///
/// See the [crate documentation](crate) for the layout, the guarantees and
/// the platform differences. All methods take `&self`; one `FsStore` can be
/// shared between threads, and several `FsStore` values, in one process or
/// many, can use the same root at the same time.
pub struct FsStore {
    root: PathBuf,
    objects: PathBuf,
    tmp: PathBuf,
    publish_lock: PublishLock,
    max_object_bytes: u64,
    clock: Arc<dyn Clock>,
    durable: bool,
    nonce: u64,
    temp_seq: AtomicU64,
    temp_collisions: AtomicU64,
    /// Tracks which of the 256 hex shard directories have been created so
    /// first-time puts avoid failing `rename` with `ENOENT` and retrying.
    shards_ready: [AtomicBool; 256],
}

impl fmt::Debug for FsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FsStore")
            .field("root", &self.root)
            .field("max_object_bytes", &self.max_object_bytes)
            .finish_non_exhaustive()
    }
}

impl FsStore {
    /// [`sync_file`], unless this store is not [`StoreOptions::durable`].
    fn flush(&self, file: &File) -> io::Result<()> {
        if self.durable {
            sync_file(file)
        } else {
            Ok(())
        }
    }

    /// [`sync_dir`], unless this store is not [`StoreOptions::durable`].
    fn flush_dir(&self, path: &Path) -> io::Result<()> {
        if self.durable { sync_dir(path) } else { Ok(()) }
    }

    /// Opens the store at `root` with default options, creating the
    /// directory and its layout if needed.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with(root, StoreOptions::default())
    }

    /// Opens the store at `root`, creating `objects/` (with its 256 fan-out
    /// directories), `tmp/`, the lock file and the layout version file if
    /// they are missing.
    ///
    /// Fails with [`StoreError::Unavailable`] when the directory was written
    /// by a different layout version, and with an I/O error when the
    /// filesystem cannot take the advisory file lock the store relies on.
    pub fn open_with(root: impl AsRef<Path>, options: StoreOptions) -> Result<Self, StoreError> {
        let root = root.as_ref().to_path_buf();
        let objects = root.join(OBJECTS_DIR);
        let tmp = root.join(TMP_DIR);
        fs::create_dir_all(&objects)?;
        fs::create_dir_all(&tmp)?;
        // Creating the fan-out directories up front means publishing an
        // object only ever adds one entry to one existing directory.
        // Non-durable ephemeral/cache stores create shards lazily on demand.
        if options.durable {
            for shard in 0..=u8::MAX {
                match fs::create_dir(objects.join(format!("{shard:02x}"))) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let lock_path = root.join(LOCK_FILE);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        let store = Self {
            nonce: RandomState::new().hash_one((std::process::id(), SystemTime::now())),
            root,
            objects,
            tmp,
            publish_lock: PublishLock::new(lock_file),
            max_object_bytes: options.max_object_bytes,
            clock: options.clock,
            durable: options.durable,
            temp_seq: AtomicU64::new(0),
            temp_collisions: AtomicU64::new(0),
            shards_ready: std::array::from_fn(|_| AtomicBool::new(options.durable)),
        };
        // Fails here, not on the first put, if the filesystem has no locks.
        drop(store.lock_shared()?);
        store.check_layout()?;
        store.flush_dir(&store.objects)?;
        store.flush_dir(&store.root)?;
        Ok(store)
    }

    /// The directory this store lives in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Largest uncompressed object this store accepts.
    pub fn max_object_bytes(&self) -> u64 {
        self.max_object_bytes
    }

    /// Stores an object that is already in the [stored format](crate::format)
    /// and returns its uncompressed length.
    ///
    /// The stream is written as received while it is decoded and hashed; it
    /// is published only if it is a well-formed stored object whose content
    /// hashes to `expected`. A content mismatch is
    /// [`StoreError::DigestMismatch`], a recorded length over the limit is
    /// [`StoreError::TooLarge`], and a malformed, truncated or over-long
    /// stream is an `InvalidData` I/O error. Nothing is published and no
    /// temporary file is left in any of those cases.
    ///
    /// An object that is already stored is judged by its header only, as in
    /// `put`; use [`repair_compressed`](Self::repair_compressed) to replace
    /// one whose body is damaged.
    pub fn put_compressed(
        &self,
        reader: &mut dyn Read,
        expected: &Digest,
    ) -> Result<u64, StoreError> {
        let (temp, len) = self.receive_compressed(reader, expected)?;
        self.publish(temp, expected, len)?;
        Ok(len)
    }

    /// Fast path for small in-memory stored-format (`BOBJ`) uploads: verifies
    /// header, length limit, zstd frame, and SHA-256 in memory using a pooled
    /// decoder, skipping temp-file creation if already stored and otherwise
    /// writing the verified bytes in one `write_all` call.
    pub fn put_compressed_bytes(&self, bytes: &[u8], expected: &Digest) -> Result<u64, StoreError> {
        if bytes.len() < HEADER_LEN {
            return Err(StoreError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "stored object is shorter than its header",
            )));
        }
        let mut hdr = [0u8; HEADER_LEN];
        hdr.copy_from_slice(&bytes[..HEADER_LEN]);
        let header = Header::parse(&hdr)?;
        if header.len > self.max_object_bytes {
            return Err(StoreError::TooLarge {
                limit: self.max_object_bytes,
            });
        }
        if bytes.len() as u64 > format::max_stored_len(header.len) {
            return Err(StoreError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "stored object is longer than its encoding allows",
            )));
        }
        let mut hasher = DigestWriter::new();
        {
            let mut body = BodyReader::new(io::Cursor::new(&bytes[HEADER_LEN..]), header.len)?;
            let mut buf = format::checkout_copy_buf();
            let copy_res = (|| -> Result<(), StoreError> {
                loop {
                    match body.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => hasher.update(&buf[..n]),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })();
            format::checkin_copy_buf(buf);
            copy_res?;
        }
        let (actual, len) = hasher.finish();
        if actual != *expected {
            return Err(StoreError::DigestMismatch {
                expected: expected.clone(),
                actual,
            });
        }
        let dst = self.object_path(expected);
        {
            let _lock = self.lock_shared()?;
            if self.refresh_existing(&dst, len)? {
                return Ok(len);
            }
        }
        let mut temp = self.create_temp()?;
        temp.file_mut()?.write_all(bytes)?;
        self.publish(temp, expected, len)?;
        Ok(len)
    }

    /// Writes a stream in the stored format to a temporary file, checking
    /// that it is well formed and that its content hashes to `expected`.
    fn receive_compressed(
        &self,
        reader: &mut dyn Read,
        expected: &Digest,
    ) -> Result<(TempFile, u64), StoreError> {
        let header = Header::read_from(reader)?;
        if header.len > self.max_object_bytes {
            return Err(StoreError::TooLarge {
                limit: self.max_object_bytes,
            });
        }
        let mut temp = self.create_temp()?;
        let mut hasher = DigestWriter::new();
        {
            let mut sink = BufWriter::with_capacity(COPY_CHUNK, temp.file_mut()?);
            sink.write_all(&header.encode())?;
            let tee = Tee {
                src: reader,
                sink: &mut sink,
                budget: format::max_stored_len(header.len) - HEADER_LEN as u64,
            };
            let mut body = BodyReader::new(tee, header.len)?;
            let mut buf = format::checkout_copy_buf();
            let copy_res = (|| -> Result<(), StoreError> {
                loop {
                    match body.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => hasher.update(&buf[..n]),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })();
            format::checkin_copy_buf(buf);
            copy_res?;
            drop(body);
            sink.flush()?;
        }
        let (actual, len) = hasher.finish();
        if actual != *expected {
            return Err(StoreError::DigestMismatch {
                expected: expected.clone(),
                actual,
            });
        }
        Ok((temp, len))
    }

    /// Compresses and hashes `reader` into a temporary file, checking the
    /// size limit and that the content hashes to `expected` when given.
    fn receive(
        &self,
        reader: &mut dyn Read,
        expected: Option<&Digest>,
    ) -> Result<(TempFile, Digest, u64), StoreError> {
        let mut temp = self.create_temp()?;
        let encoded = format::encode(reader, temp.file_mut()?, self.max_object_bytes)?;
        if let Some(expected) = expected
            && *expected != encoded.digest
        {
            return Err(StoreError::DigestMismatch {
                expected: expected.clone(),
                actual: encoded.digest,
            });
        }
        Ok((temp, encoded.digest, encoded.len))
    }

    /// Stores the object `digest` from its bytes, replacing a stored copy
    /// that fails [`verify`](Self::verify).
    ///
    /// `put` and `put_compressed` judge an existing object by its header
    /// alone, so that putting an object the store already has costs one
    /// small read however large it is. The price is that they keep a copy
    /// whose body is damaged. `repair` is the explicit, slower call for
    /// that case: it reads the stored copy completely and replaces it only
    /// if it is damaged. Call it for a digest that `verify` or a failed read
    /// reported as corrupt; [`remove`](Self::remove) followed by a `put`
    /// does the same in two steps.
    ///
    /// The supplied bytes are checked exactly as `put` checks them, before
    /// the stored copy is looked at: content that does not hash to `digest`
    /// is [`StoreError::DigestMismatch`] and changes nothing. A damaged copy
    /// is replaced by an atomic rename while holding the publish lock
    /// exclusively, so readers see the old file or the new one, and
    /// concurrent repairs of one object replace it once. The replacement
    /// starts a new grace period. On Windows the rename can be refused
    /// while a reader holds the damaged file open; the call then fails
    /// with that I/O error, changes nothing and can be repeated.
    pub fn repair(&self, digest: &Digest, reader: &mut dyn Read) -> Result<Repaired, StoreError> {
        let (temp, _, len) = self.receive(reader, Some(digest))?;
        self.publish_repair(temp, digest, len)
    }

    /// [`repair`](Self::repair) for a copy that is already in the
    /// [stored format](crate::format), checked as
    /// [`put_compressed`](Self::put_compressed) checks it.
    pub fn repair_compressed(
        &self,
        digest: &Digest,
        reader: &mut dyn Read,
    ) -> Result<Repaired, StoreError> {
        let (temp, len) = self.receive_compressed(reader, digest)?;
        self.publish_repair(temp, digest, len)
    }

    /// Deletes the object `digest` and returns whether there was one.
    ///
    /// Unlike [`gc`](Self::gc) this asks nothing: the object is deleted
    /// whether or not anything references it, however young it is and
    /// whether or not it is intact. It exists to take a damaged object out
    /// of the store; deciding that the object may go is the caller's job.
    ///
    /// The delete happens while holding the publish lock exclusively, the
    /// way `gc` deletes, so it never interleaves with a `put`: a put of the
    /// same object that returned earlier is undone, one that publishes
    /// afterwards stays. A reader that already opened the object keeps
    /// reading the deleted file.
    pub fn remove(&self, digest: &Digest) -> Result<bool, StoreError> {
        let path = self.object_path(digest);
        let removed = {
            let _held = self.publish_lock.acquire_exclusive()?;
            match fs::remove_file(&path) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            }
        };
        if removed && let Some(shard) = path.parent() {
            self.flush_dir(shard)?;
        }
        Ok(removed)
    }

    /// Opens an object for verified reading and returns both the reader and
    /// its recorded uncompressed length in a single `open` syscall.
    pub fn open_with_size(
        &self,
        digest: &Digest,
    ) -> Result<(Box<dyn Read + Send>, u64), StoreError> {
        let file = self.open_object(digest)?;
        let (reader, len) = format::decode(file, digest)?;
        Ok((Box::new(reader), len))
    }

    /// Returns the deduplicated subset of `digests` not currently stored,
    /// preserving first-seen order and fanning out `stat` calls across threads
    /// for large batches.
    pub fn contains_many(&self, digests: &[Digest]) -> Result<Vec<Digest>, StoreError> {
        if digests.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique = Vec::with_capacity(digests.len());
        let mut seen = HashSet::with_capacity(digests.len());
        for d in digests {
            if seen.insert(d) {
                unique.push(d);
            }
        }
        if unique.len() < 128 {
            let mut missing = Vec::new();
            for d in unique {
                if !self.contains(d)? {
                    missing.push(d.clone());
                }
            }
            return Ok(missing);
        }
        let max_threads = if cfg!(windows) { 16 } else { 8 };
        let threads = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(2, max_threads)
            .min(unique.len() / 64);
        let chunk_size = unique.len().div_ceil(threads);
        let parts: Vec<Result<Vec<Digest>, StoreError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = unique
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> Result<Vec<Digest>, StoreError> {
                        let mut miss = Vec::new();
                        for d in chunk {
                            if !self.contains(d)? {
                                miss.push((*d).clone());
                            }
                        }
                        Ok(miss)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(StoreError::Io(io::Error::other("stat worker panicked")))
                    })
                })
                .collect()
        });
        let mut missing = Vec::new();
        for part in parts {
            missing.extend(part?);
        }
        Ok(missing)
    }

    /// Opens the stored bytes of an object, in the
    /// [stored format](crate::format), together with their length.
    ///
    /// Nothing is decoded or checked here: the bytes are meant to be sent to
    /// a receiver that verifies them, such as another store's
    /// [`put_compressed`](Self::put_compressed) or [`format::decode`].
    pub fn open_compressed(&self, digest: &Digest) -> Result<(File, u64), StoreError> {
        let file = self.open_object(digest)?;
        let len = file.metadata()?.len();
        Ok((file, len))
    }

    /// Reads one object completely and reports whether it is intact.
    ///
    /// Damage is reported as [`Verification::Corrupt`]; an `Err` means the
    /// check itself could not be carried out.
    pub fn verify(&self, digest: &Digest) -> Result<Verification, StoreError> {
        let mut reader = match self.open(digest) {
            Ok(reader) => reader,
            Err(StoreError::NotFound(_)) => return Ok(Verification::Missing),
            Err(StoreError::Io(e)) if e.kind() == io::ErrorKind::InvalidData => {
                return Ok(Verification::Corrupt {
                    reason: e.to_string(),
                });
            }
            Err(e) => return Err(e),
        };
        let mut buf = format::checkout_copy_buf();
        let mut len = 0u64;
        let result = loop {
            match reader.read(&mut buf) {
                Ok(0) => break Ok(Verification::Valid { len }),
                Ok(n) => len += n as u64,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    break Ok(Verification::Corrupt {
                        reason: e.to_string(),
                    });
                }
                Err(e) => break Err(e.into()),
            }
        };
        format::checkin_copy_buf(buf);
        result
    }

    /// Iterates over the digests of all published objects, in no particular
    /// order. Temporary files and files that are not named like an object
    /// are never listed. Objects published or deleted while iterating may or
    /// may not appear.
    pub fn list(&self) -> Result<ObjectIter, StoreError> {
        Ok(ObjectIter(self.walk()?))
    }

    /// Counts the published objects and the bytes they occupy on disk.
    pub fn stats(&self) -> Result<StoreStats, StoreError> {
        let mut stats = StoreStats::default();
        for entry in self.walk()? {
            let (_, path) = entry?;
            if let Some(meta) = stat(&path)? {
                stats.objects += 1;
                stats.stored_bytes += meta.len();
            }
        }
        Ok(stats)
    }

    /// Deletes objects that nothing references and temporary files that
    /// were left behind.
    ///
    /// An object is deleted only if `is_live` returns false for it and it
    /// was published, or last re-put, at least `grace` ago. `is_live` is
    /// asked again immediately before each delete, together with a fresh
    /// look at the object's age, while holding the store's publish lock
    /// exclusively. A `put` that returns therefore leaves its object safe
    /// from every collector on this root until `grace` after the moment it
    /// published or refreshed the object, which is just before it returned.
    /// That is the time the caller has to make `is_live` return true.
    ///
    /// Temporary files (`tmp/*.tmp`) not written to for `grace`, by the
    /// system clock, are deleted. `grace` must be longer than the longest
    /// stall of an upload in progress, or that upload fails when it tries
    /// to publish.
    ///
    /// `is_live` may be called twice per object and must not call back into
    /// this store's `put`, `put_compressed` or `gc`.
    ///
    /// A failure on one entry is counted in [`GcReport::failed`] and logged;
    /// an `Err` is returned only when the store itself cannot be read.
    pub fn gc(
        &self,
        is_live: &dyn Fn(&Digest) -> bool,
        grace: Duration,
    ) -> Result<GcReport, StoreError> {
        const GC_DELETE_BATCH: usize = 256;
        let mut report = GcReport::default();
        let mut candidates: Vec<(Digest, PathBuf)> = Vec::with_capacity(GC_DELETE_BATCH);

        let flush_candidates =
            |candidates: &mut Vec<(Digest, PathBuf)>, report: &mut GcReport| -> io::Result<()> {
                if candidates.is_empty() {
                    return Ok(());
                }
                let _held = self.publish_lock.acquire_exclusive()?;
                for (digest, path) in candidates.drain(..) {
                    let outcome = (|| -> io::Result<Collected> {
                        let Some(meta) = stat(&path)? else {
                            return Ok(Collected::Gone);
                        };
                        if !self.object_is_older_than(&meta, grace)? {
                            return Ok(Collected::InGrace);
                        }
                        if is_live(&digest) {
                            return Ok(Collected::Live);
                        }
                        match fs::remove_file(&path) {
                            Ok(()) => Ok(Collected::Removed(meta.len())),
                            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Collected::Gone),
                            Err(e) => Err(e),
                        }
                    })();
                    match outcome {
                        Ok(Collected::Live) => report.objects_live += 1,
                        Ok(Collected::InGrace) => report.objects_in_grace += 1,
                        Ok(Collected::Removed(bytes)) => {
                            report.objects_removed += 1;
                            report.bytes_freed += bytes;
                        }
                        Ok(Collected::Gone) => {}
                        Err(error) => {
                            report.failed += 1;
                            tracing::warn!(%error, "object store gc could not process an object");
                        }
                    }
                }
                Ok(())
            };

        for entry in self.walk()? {
            match entry {
                Ok((digest, path)) => {
                    if is_live(&digest) {
                        report.objects_live += 1;
                        continue;
                    }
                    match stat(&path).and_then(|meta| match meta {
                        None => Ok(Some(Collected::Gone)),
                        Some(meta) if !self.object_is_older_than(&meta, grace)? => {
                            Ok(Some(Collected::InGrace))
                        }
                        Some(_) => Ok(None),
                    }) {
                        Ok(Some(Collected::InGrace)) => report.objects_in_grace += 1,
                        Ok(Some(Collected::Gone)) => {}
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            candidates.push((digest, path));
                            if candidates.len() >= GC_DELETE_BATCH {
                                flush_candidates(&mut candidates, &mut report)?;
                            }
                        }
                        Err(error) => {
                            report.failed += 1;
                            tracing::warn!(%error, "object store gc could not process an object");
                        }
                    }
                }
                Err(error) => {
                    report.failed += 1;
                    tracing::warn!(%error, "object store gc could not process an object");
                }
            }
        }
        flush_candidates(&mut candidates, &mut report)?;

        for entry in fs::read_dir(&self.tmp)? {
            match entry.and_then(|entry| self.collect_temp(&entry.path(), grace)) {
                Ok(Collected::Removed(bytes)) => {
                    report.temps_removed += 1;
                    report.bytes_freed += bytes;
                }
                Ok(Collected::InGrace) => report.temps_in_grace += 1,
                Ok(Collected::Live | Collected::Gone) => {}
                Err(error) => {
                    report.failed += 1;
                    tracing::warn!(%error, "object store gc could not process a temporary file");
                }
            }
        }
        Ok(report)
    }

    fn collect_temp(&self, path: &Path, grace: Duration) -> io::Result<Collected> {
        let is_temp = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(TEMP_SUFFIX));
        if !is_temp {
            return Ok(Collected::Gone);
        }
        let Some(meta) = stat(path)? else {
            return Ok(Collected::Gone);
        };
        if !meta.is_file() {
            return Ok(Collected::Gone);
        }
        // The operating system stamped this file, so its age is measured
        // on the operating system's clock.
        if !is_older_than(&meta, SystemTime::now(), grace)? {
            return Ok(Collected::InGrace);
        }
        match fs::remove_file(path) {
            Ok(()) => Ok(Collected::Removed(meta.len())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Collected::Gone),
            Err(e) => Err(e),
        }
    }

    /// Whether an object was published or refreshed at least `grace` ago
    /// by this store's clock, which is the clock that stamped it.
    fn object_is_older_than(&self, meta: &fs::Metadata, grace: Duration) -> io::Result<bool> {
        is_older_than(meta, self.now(), grace)
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.clock.now().0)
    }

    pub(crate) fn object_path(&self, digest: &Digest) -> PathBuf {
        let mut path = PathBuf::with_capacity(self.objects.as_os_str().len() + 68);
        path.push(&self.objects);
        path.push(digest.shard());
        path.push(digest.as_str());
        path
    }

    fn open_object(&self, digest: &Digest) -> Result<File, StoreError> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_FLAG_SEQUENTIAL_SCAN: hints Windows cache manager for
            // straight-through object reads.
            opts.custom_flags(0x0800_0000);
        }
        match opts.open(self.object_path(digest)) {
            Ok(file) => Ok(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(StoreError::NotFound(digest.clone()))
            }
            Err(e) => Err(e.into()),
        }
    }

    fn walk(&self) -> io::Result<Walk> {
        Ok(Walk {
            shards: fs::read_dir(&self.objects)?,
            current: None,
        })
    }

    pub(crate) fn lock_shared(&self) -> io::Result<SharedLock<'_>> {
        self.publish_lock.acquire_shared()
    }

    fn check_layout(&self) -> Result<(), StoreError> {
        let path = self.root.join(LAYOUT_FILE);
        let found = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut temp = self.create_temp()?;
                let file = temp.file_mut()?;
                file.write_all(format!("{LAYOUT_VERSION}\n").as_bytes())?;
                sync_file(file)?;
                temp.close();
                match fs::rename(temp.path(), &path) {
                    Ok(()) => temp.disarm(),
                    // Another opener may have written it first.
                    Err(e) if !path.exists() => return Err(e.into()),
                    Err(_) => {}
                }
                fs::read_to_string(&path)?
            }
            Err(e) => return Err(e.into()),
        };
        let found = found.trim();
        if found != LAYOUT_VERSION {
            return Err(StoreError::Unavailable(format!(
                "object store at {} has layout version `{found}`, this build reads version {LAYOUT_VERSION}",
                self.root.display()
            )));
        }
        Ok(())
    }

    pub(crate) fn temp_name(&self) -> String {
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        format!(
            "{:08x}-{:016x}-{seq:08x}{TEMP_SUFFIX}",
            std::process::id(),
            self.nonce
        )
    }

    /// Creates a new, empty temporary file that no other put can be using:
    /// the name is unique to this process, this store value and this call,
    /// and the file is created with `create_new`, so a leftover with the
    /// same name is skipped instead of being reused.
    pub(crate) fn create_temp(&self) -> io::Result<TempFile> {
        let mut last = None;
        for _ in 0..TEMP_NAME_ATTEMPTS {
            let path = self.tmp.join(self.temp_name());
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(TempFile {
                        path,
                        file: Some(file),
                        armed: true,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    self.temp_collisions.fetch_add(1, Ordering::Relaxed);
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("no temporary file name available")))
    }

    #[cfg(test)]
    pub(crate) fn temp_collisions(&self) -> u64 {
        self.temp_collisions.load(Ordering::Relaxed)
    }

    fn ensure_shard(&self, digest: &Digest, dst: &Path) -> io::Result<()> {
        let b = digest.shard().as_bytes();
        let hex = |c: u8| match c {
            b'0'..=b'9' => (c - b'0') as usize,
            b'a'..=b'f' => (c - b'a' + 10) as usize,
            b'A'..=b'F' => (c - b'A' + 10) as usize,
            _ => 0,
        };
        let idx = if b.len() == 2 {
            (hex(b[0]) << 4) | hex(b[1])
        } else {
            0
        };
        if !self.shards_ready[idx].load(Ordering::Acquire) {
            if let Some(shard) = dst.parent() {
                fs::create_dir_all(shard)?;
                self.flush_dir(&self.objects)?;
            }
            self.shards_ready[idx].store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Makes a complete temporary file the object `digest`, or discards it
    /// if that object is already published.
    fn publish(&self, mut temp: TempFile, digest: &Digest, len: u64) -> Result<(), StoreError> {
        let dst = self.object_path(digest);
        self.ensure_shard(digest, &dst)?;
        // Check whether the object already exists before paying `fsync` on a
        // duplicate temporary file.
        let mut flushed = false;
        if !header_matches(&dst, len) {
            self.flush(temp.file_mut()?)?;
            flushed = true;
        }

        let renamed = {
            let _lock = self.lock_shared()?;
            if self.refresh_existing(&dst, len)? {
                false
            } else {
                // If `header_matches` raced with a concurrent removal, make
                // sure the file is flushed before publishing.
                if !flushed {
                    self.flush(temp.file_mut()?)?;
                }
                // The modification time is the publication time by the
                // store's own clock; gc measures age from it. It is set
                // under the lock so no collector can see an older one.
                temp.file_mut()?.set_modified(self.now())?;
                temp.close();
                self.rename_into_place(temp.path(), &dst, len)?
            }
        };
        if renamed {
            temp.disarm();
            if let Some(shard) = dst.parent() {
                self.flush_dir(shard)?;
            }
        }
        Ok(())
    }

    /// Publishes a complete temporary file as `digest` unless an intact
    /// copy is stored, replacing a damaged one.
    fn publish_repair(
        &self,
        mut temp: TempFile,
        digest: &Digest,
        len: u64,
    ) -> Result<Repaired, StoreError> {
        // Without the lock first: an intact or absent object needs nothing
        // an ordinary publish does not do, and reading a large object must
        // not hold up every other put.
        match self.verify(digest)? {
            Verification::Valid { .. } => {
                self.publish(temp, digest, len)?;
                return Ok(Repaired::Intact);
            }
            Verification::Missing => {
                self.publish(temp, digest, len)?;
                return Ok(Repaired::Stored);
            }
            Verification::Corrupt { .. } => {}
        }

        let dst = self.object_path(digest);
        self.flush(temp.file_mut()?)?;
        let outcome = {
            // Exclusive, so that no put, repair or collector touches the
            // object between the check and the rename.
            let _held = self.publish_lock.acquire_exclusive()?;
            let outcome = match self.verify(digest)? {
                // Another repair got here first.
                Verification::Valid { .. } if self.refresh_existing(&dst, len)? => {
                    return Ok(Repaired::Intact);
                }
                Verification::Valid { .. } | Verification::Missing => Repaired::Stored,
                Verification::Corrupt { reason } => Repaired::Replaced { reason },
            };
            temp.file_mut()?.set_modified(self.now())?;
            temp.close();
            // Not `rename_into_place`: a damaged file with a plausible
            // header must not pass for the object being published.
            rename_over(temp.path(), &dst)?;
            outcome
        };
        temp.disarm();
        if let Some(shard) = dst.parent() {
            self.flush_dir(shard)?;
        }
        Ok(outcome)
    }

    /// If `dst` already holds an object of this length, restarts its grace
    /// period and returns true. A file whose header is unreadable or records
    /// another length is damaged and is left for the caller to replace.
    fn refresh_existing(&self, dst: &Path, len: u64) -> io::Result<bool> {
        let mut file = match OpenOptions::new().read(true).write(true).open(dst) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        match Header::read_from(&mut file) {
            Ok(header) if header.len == len => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(false),
            Err(e) => return Err(e),
        }
        file.set_modified(self.now())?;
        Ok(true)
    }

    /// Renames `temp` to `dst`. Returns false when the rename was refused
    /// but `dst` already holds the object, which happens on Windows when
    /// another writer published it first and a reader has it open.
    pub(crate) fn rename_into_place(&self, temp: &Path, dst: &Path, len: u64) -> io::Result<bool> {
        let mut recreated_shard = false;
        let mut busy_retries = 0u32;
        loop {
            let error = match fs::rename(temp, dst) {
                Ok(()) => return Ok(true),
                Err(error) => error,
            };
            if header_matches(dst, len) {
                return Ok(false);
            }
            let shard = dst.parent().filter(|shard| !shard.exists());
            if let Some(shard) = shard
                && error.kind() == io::ErrorKind::NotFound
                && !recreated_shard
            {
                fs::create_dir_all(shard)?;
                self.flush_dir(&self.objects)?;
                recreated_shard = true;
                continue;
            }
            // A scanner or indexer can hold a freshly written file for a
            // moment on Windows; that clears by itself.
            if cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied && busy_retries < 5
            {
                busy_retries += 1;
                std::thread::sleep(Duration::from_millis(20 * u64::from(busy_retries)));
                continue;
            }
            return Err(error);
        }
    }
}

impl ObjectStore for FsStore {
    fn contains(&self, digest: &Digest) -> Result<bool, StoreError> {
        Ok(stat(&self.object_path(digest))?.is_some_and(|meta| meta.is_file()))
    }

    /// Streams `reader` into a new temporary file, compressing and hashing
    /// the same bytes, then publishes it atomically. Content longer than the
    /// store's limit is [`StoreError::TooLarge`]. On any error nothing is
    /// published and the temporary file is removed.
    ///
    /// If the object is already stored, the new copy is discarded and the
    /// existing one has its grace period restarted. The existing file is
    /// judged by its header only: one with an unreadable header or another
    /// recorded length is replaced, but damage inside the frame is found by
    /// reading the object or by [`FsStore::verify`], not here, and is put
    /// right with [`FsStore::repair`].
    fn put(
        &self,
        reader: &mut dyn Read,
        expected: Option<&Digest>,
    ) -> Result<(Digest, u64), StoreError> {
        // Fast path for small objects (< 64 KiB): read and hash in memory first.
        // If already stored, refresh mtime in place without creating a temp file
        // or compressing at all.
        let mut buf = format::checkout_copy_buf();
        let result = (|| -> Result<(Digest, u64), StoreError> {
            let filled = format::read_full(reader, &mut buf)?;
            if filled as u64 > self.max_object_bytes {
                return Err(StoreError::TooLarge {
                    limit: self.max_object_bytes,
                });
            }
            if filled < format::CHUNK {
                let plain = &buf[..filled];
                let digest = Digest::of_bytes(plain);
                let len = filled as u64;
                if let Some(expected) = expected
                    && *expected != digest
                {
                    return Err(StoreError::DigestMismatch {
                        expected: expected.clone(),
                        actual: digest,
                    });
                }
                let dst = self.object_path(&digest);
                {
                    let _lock = self.lock_shared()?;
                    if self.refresh_existing(&dst, len)? {
                        return Ok((digest, len));
                    }
                }
                let mut temp = self.create_temp()?;
                format::encode_small_slice(plain, temp.file_mut()?)?;
                self.publish(temp, &digest, len)?;
                return Ok((digest, len));
            }
            let mut first = format::checkout_copy_buf();
            first[..filled].copy_from_slice(&buf[..filled]);
            let mut temp = self.create_temp()?;
            let encoded = format::encode_stream_from_first_chunk(
                &first[..filled],
                reader,
                temp.file_mut()?,
                self.max_object_bytes,
                &mut buf,
            );
            format::checkin_copy_buf(first);
            let encoded = encoded?;
            if let Some(expected) = expected
                && *expected != encoded.digest
            {
                return Err(StoreError::DigestMismatch {
                    expected: expected.clone(),
                    actual: encoded.digest,
                });
            }
            self.publish(temp, &encoded.digest, encoded.len)?;
            Ok((encoded.digest, encoded.len))
        })();
        format::checkin_copy_buf(buf);
        result
    }

    /// The reader yields exactly the recorded number of bytes and fails with
    /// `InvalidData` if the stored file is damaged in any way; see
    /// [`format::decode`]. A damaged header fails here, before any read.
    fn open(&self, digest: &Digest) -> Result<Box<dyn Read + Send>, StoreError> {
        let file = self.open_object(digest)?;
        let (reader, _) = format::decode(file, digest)?;
        Ok(Box::new(reader))
    }

    /// Reads the length from the object's header: one open and one 16-byte
    /// read, whatever the object's size. The body is not checked.
    fn size(&self, digest: &Digest) -> Result<Option<u64>, StoreError> {
        let mut file = match self.open_object(digest) {
            Ok(file) => file,
            Err(StoreError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(Header::read_from(&mut file)?.len))
    }

    fn verifies_on_open(&self) -> bool {
        true
    }

    fn read_small_verified(
        &self,
        digest: &Digest,
        expected_len: u64,
        out: &mut [u8],
    ) -> Option<Result<usize, StoreError>> {
        if expected_len > out.len() as u64 {
            return None;
        }
        let file = match self.open_object(digest) {
            Ok(file) => file,
            Err(e) => return Some(Err(e)),
        };
        format::decode_small_into(file, digest, expected_len, out)
    }
}

/// Iterator returned by [`FsStore::list`].
pub struct ObjectIter(Walk);

impl Iterator for ObjectIter {
    type Item = Result<Digest, StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0
            .next()
            .map(|entry| entry.map(|(digest, _)| digest).map_err(StoreError::from))
    }
}

enum Collected {
    Live,
    InGrace,
    Removed(u64),
    Gone,
}

/// Walks `objects/<shard>/<digest>`, skipping everything that is not a
/// regular file named by a digest inside its own shard.
struct Walk {
    shards: fs::ReadDir,
    current: Option<([u8; 2], fs::ReadDir)>,
}

impl Walk {
    fn next_shard(&mut self) -> Option<io::Result<()>> {
        loop {
            let entry = match self.shards.next()? {
                Ok(entry) => entry,
                Err(e) => return Some(Err(e)),
            };
            let name = entry.file_name();
            let Some(&[a, b]) = name.to_str().map(str::as_bytes) else {
                continue;
            };
            let is_hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
            if !is_hex(a) || !is_hex(b) {
                continue;
            }
            let path = entry.path();
            match stat(&path) {
                Ok(Some(meta)) if meta.is_dir() => {}
                Ok(_) => continue,
                Err(e) => return Some(Err(e)),
            }
            match fs::read_dir(&path) {
                Ok(dir) => {
                    self.current = Some(([a, b], dir));
                    return Some(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl Iterator for Walk {
    type Item = io::Result<(Digest, PathBuf)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let Some((shard, mut dir)) = self.current.take() else {
                match self.next_shard()? {
                    Ok(()) => continue,
                    Err(e) => return Some(Err(e)),
                }
            };
            let Some(entry) = dir.next() else {
                continue;
            };
            self.current = Some((shard, dir));
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => return Some(Err(e)),
            };
            let name = entry.file_name();
            let Some(digest) = name.to_str().and_then(|name| Digest::parse(name).ok()) else {
                continue;
            };
            if digest.shard().as_bytes() != shard {
                continue;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_file() => return Some(Ok((digest, entry.path()))),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

/// A file under `tmp/` that is deleted on drop unless it was published.
pub(crate) struct TempFile {
    path: PathBuf,
    file: Option<File>,
    armed: bool,
}

impl TempFile {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn file_mut(&mut self) -> io::Result<&mut File> {
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("temporary file is already closed"))
    }

    /// Closes the handle; the file stays until dropped or disarmed.
    pub(crate) fn close(&mut self) {
        self.file = None;
    }

    /// The file now belongs to someone else and must not be deleted.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.file = None;
        if self.armed {
            // If this fails the file is a stale temporary for gc to remove.
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Copies everything read from `src` into `sink`, and fails once more than
/// `budget` bytes have passed through.
struct Tee<'a, W: Write> {
    src: &'a mut dyn Read,
    sink: &'a mut W,
    budget: u64,
}

impl<W: Write> Read for Tee<'_, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.src.read(buf)?;
        if n as u64 > self.budget {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "compressed object is larger than its recorded length allows",
            ));
        }
        self.budget -= n as u64;
        self.sink.write_all(&buf[..n])?;
        Ok(n)
    }
}

/// Shared hold on the publish lock, released on drop.
pub(crate) struct SharedLock<'a>(&'a PublishLock);

impl Drop for SharedLock<'_> {
    fn drop(&mut self) {
        self.0.release_shared();
    }
}

/// Exclusive hold on the publish lock, released on drop.
struct ExclusiveLock<'a>(&'a PublishLock);

impl Drop for ExclusiveLock<'_> {
    fn drop(&mut self) {
        self.0.release_exclusive();
    }
}

fn retry_interrupted(mut op: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// Metadata of `path`, or `None` if nothing is there. Asks the file itself
/// instead of trusting a directory listing, whose timestamps can lag on
/// Windows while a file is still open for writing.
fn stat(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether the file was last modified at least `grace` before `now`. A
/// modification time after `now` counts as age zero.
fn is_older_than(meta: &fs::Metadata, now: SystemTime, grace: Duration) -> io::Result<bool> {
    let age = now.duration_since(meta.modified()?).unwrap_or_default();
    Ok(age >= grace)
}

/// Renames `temp` onto `dst`, replacing whatever is there.
fn rename_over(temp: &Path, dst: &Path) -> io::Result<()> {
    let mut busy_retries = 0u32;
    loop {
        match fs::rename(temp, dst) {
            Ok(()) => return Ok(()),
            // A scanner or indexer can hold a freshly written file for a
            // moment on Windows; that clears by itself.
            Err(error)
                if cfg!(windows)
                    && error.kind() == io::ErrorKind::PermissionDenied
                    && busy_retries < 5 =>
            {
                busy_retries += 1;
                std::thread::sleep(Duration::from_millis(20 * u64::from(busy_retries)));
            }
            Err(error) => return Err(error),
        }
    }
}

fn header_matches(path: &Path, len: u64) -> bool {
    File::open(path)
        .and_then(|mut file| Header::read_from(&mut file))
        .is_ok_and(|header| header.len == len)
}

/// Flush a file to the disk. On Apple systems `sync_all` asks the drive to
/// empty its whole cache (`F_FULLFSYNC`), which takes tens of milliseconds
/// per call and holds up every other write on the volume; materializing a
/// snapshot of thousands of objects then crawls. A plain `fsync` is the
/// guarantee SQLite gives its own commits, and objects are verified by
/// digest when read, so a damaged one is fetched again.
#[cfg(target_vendor = "apple")]
fn sync_file(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `fsync` takes a file descriptor that `file` keeps open.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_vendor = "apple"))]
fn sync_file(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Flushes a directory's entries to disk so a completed rename survives a
/// power loss.
#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    sync_file(&File::open(path)?)
}

/// Windows offers no way to flush a directory through the standard library;
/// the rename is made durable by the filesystem's own metadata journal.
#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}
