//! The controller's object store over HTTP.

use crate::blocking::OwnedRuntime;
use crate::client::{Call, Client, Failure};
use crate::error::ClientError;
use crate::retry::Attempts;
use crate::spool::{Spool, SpoolContent};
use bella_core::api::{MissingObjectsRequest, MissingObjectsResponse};
use bella_core::ids::DigestWriter;
use bella_core::store::{ObjectStore, StoreError};
use bella_core::{Digest, ErrorCode};
use bella_store::{batch, format};
use bytes::Bytes;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::{Method, Response, Url};
use std::cell::{Cell, RefCell};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::time::Instant;

/// Content type of an object in the `bella_store::format` encoding: the
/// 16-byte header followed by one zstd frame.
pub const OBJECT_CONTENT_TYPE: &str = "application/vnd.builderella.object";

/// Content type of a `BBAT` v1 batched object transfer.
pub use bella_store::batch::OBJECT_BATCH_CONTENT_TYPE;

/// Response header of `HEAD /objects/{digest}` carrying the uncompressed
/// length of the object in decimal.
pub const OBJECT_LENGTH_HEADER: &str = "x-bella-object-length";

/// Digests asked about in one `POST /objects/missing`.
/// Well below the controller's `MAX_MISSING_QUERY` (250,000) and body limit
/// while cutting large-repository round trips by 10x.
const MISSING_BATCH: usize = 10_000;
/// Concurrent `POST /objects/missing` requests when a snapshot spans multiple batches.
const MISSING_CONCURRENCY: usize = 4;
/// Digests requested in one `POST /objects/batch-get` call.
const BATCH_GET_CHUNK: usize = 128;
/// Concurrent `POST /objects/batch-get` requests in flight.
const BATCH_GET_CONCURRENCY: usize = 4;
/// Maximum objects packed into one `POST /objects/batch-put` request.
const BATCH_PUT_MAX_OBJECTS: usize = 128;
/// Soft target body size per `POST /objects/batch-put` request.
const BATCH_PUT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Concurrent `POST /objects/batch-put` requests in flight.
const BATCH_PUT_CONCURRENCY: usize = 4;
/// Bytes per body chunk of an upload.
const UPLOAD_CHUNK: usize = 256 * 1024;
/// The slowest rate at which the controller is expected to verify an upload
/// it has received, used to allow large objects more time for the answer.
const VERIFY_BYTES_PER_SEC: u64 = 16 * 1024 * 1024;

const IN_RUNTIME: &str = "the HTTP object store blocks its calling thread and was called from a \
     thread that belongs to a Tokio runtime (an async task or a spawn_blocking closure); call it \
     from a plain thread such as std::thread::spawn or std::thread::scope";

/// Limits and scratch space of an [`HttpObjectStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectStoreOptions {
    /// An object being transferred is held in memory up to this many bytes
    /// and in a self-deleting temporary file beyond that. Default 4 MiB.
    pub memory_spool_bytes: usize,
    /// Largest object, by uncompressed length, that is uploaded or
    /// downloaded. Default `bella_core::defaults::MAX_OBJECT_BYTES`.
    pub max_object_bytes: u64,
    /// Directory for temporary files; the system's temporary directory when
    /// `None`.
    pub spool_dir: Option<PathBuf>,
}

impl Default for ObjectStoreOptions {
    fn default() -> Self {
        Self {
            memory_spool_bytes: 4 * 1024 * 1024,
            max_object_bytes: bella_core::defaults::MAX_OBJECT_BYTES,
            spool_dir: None,
        }
    }
}

/// [`ObjectStore`] backed by the controller's `/objects` routes.
///
/// # Calling context
///
/// `ObjectStore` is a blocking interface. Every method runs its requests on
/// the runtime behind the [`Handle`] given at construction and blocks the
/// calling thread until they finish. It must therefore be called from a
/// thread that is **not** part of a Tokio runtime: a thread made with
/// `std::thread::spawn` or `std::thread::scope`, or the main thread of a
/// synchronous program. Called from an async task, or from a
/// `spawn_blocking` closure (which also carries the runtime's context),
/// every method returns [`StoreError::Unavailable`] with a message that
/// says so. It never panics and never blocks a runtime thread. The runtime
/// must stay alive for as long as the store is used, and must drive its own
/// I/O and timers: a multi-thread runtime does, a current-thread runtime
/// only while some thread is inside its `Runtime::block_on`.
///
/// # Guarantees
///
/// * **Upload.** `put` compresses the reader's bytes into a spool while
///   hashing them, so what is uploaded is exactly what was hashed. With
///   `expected`, a mismatch fails before anything is sent. The controller
///   is asked whether it already has the object and the upload is skipped
///   when it does. An interrupted upload is repeated within the client's
///   retry policy. An upload has no overall time limit, but one that makes
///   no progress, or is not answered, for the client's
///   `stream_idle_timeout` (plus time to verify a large object) fails.
/// * **Download.** `open` receives the stored encoding, decodes it with
///   `bella_store::format::decode` into a spool and checks the length and
///   the SHA-256 of the content against the digest before it returns. The
///   reader it returns therefore only ever yields verified bytes; a
///   damaged, truncated, over-long or wrong object is an error from `open`
///   itself.
/// * **Bounds.** Nothing larger than `max_object_bytes` is sent or
///   accepted, and a download is cut off once it is longer than any valid
///   encoding of the length it announced.
#[derive(Clone)]
enum RuntimeSource {
    Handle(Handle),
    Owned(Arc<OwnedRuntime>),
}

impl RuntimeSource {
    fn handle(&self) -> Result<&Handle, StoreError> {
        match self {
            Self::Handle(handle) => Ok(handle),
            Self::Owned(runtime) => runtime.handle().map_err(|e| store_error(e, None)),
        }
    }
}

#[derive(Clone)]
pub struct HttpObjectStore {
    client: Client,
    runtime: RuntimeSource,
    options: ObjectStoreOptions,
    batch_get_supported: Arc<AtomicBool>,
    batch_get_probed: Arc<AtomicBool>,
    batch_put_supported: Arc<AtomicBool>,
    batch_put_probed: Arc<AtomicBool>,
}

impl std::fmt::Debug for HttpObjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpObjectStore")
            .field("client", &self.client)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl HttpObjectStore {
    /// A store that sends its requests through `client` on the runtime
    /// behind `handle`, with the default [`ObjectStoreOptions`].
    pub fn new(client: Client, handle: Handle) -> Self {
        Self::with_options(client, handle, ObjectStoreOptions::default())
    }

    /// [`HttpObjectStore::new`] with explicit limits.
    pub fn with_options(client: Client, handle: Handle, options: ObjectStoreOptions) -> Self {
        Self {
            client,
            runtime: RuntimeSource::Handle(handle),
            options,
            batch_get_supported: Arc::new(AtomicBool::new(true)),
            batch_get_probed: Arc::new(AtomicBool::new(false)),
            batch_put_supported: Arc::new(AtomicBool::new(true)),
            batch_put_probed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn with_runtime(client: Client, runtime: Arc<OwnedRuntime>) -> Self {
        Self {
            client,
            runtime: RuntimeSource::Owned(runtime),
            options: ObjectStoreOptions::default(),
            batch_get_supported: Arc::new(AtomicBool::new(true)),
            batch_get_probed: Arc::new(AtomicBool::new(false)),
            batch_put_supported: Arc::new(AtomicBool::new(true)),
            batch_put_probed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Replaces the limits.
    pub fn options(mut self, options: ObjectStoreOptions) -> Self {
        self.options = options;
        self
    }

    /// The client requests go through.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Which of `digests` the controller does not have, in the order given
    /// and without duplicates. Asks in batches, so any number of digests
    /// can be passed. Blocking; see the type documentation.
    pub fn missing(&self, digests: &[Digest]) -> Result<Vec<Digest>, StoreError> {
        self.guard()?;
        if digests.is_empty() {
            return Ok(Vec::new());
        }
        let handle = self.runtime.handle()?;
        let mut missing = std::collections::HashSet::new();
        if digests.len() <= MISSING_BATCH {
            let request = MissingObjectsRequest {
                digests: digests.to_vec(),
            };
            let response = handle
                .block_on(self.client.missing_objects(&request))
                .map_err(|e| store_error(e, None))?;
            missing.extend(response.missing);
        } else {
            let client = self.client.clone();
            let batches: Vec<Vec<Digest>> = digests
                .chunks(MISSING_BATCH)
                .map(|chunk| chunk.to_vec())
                .collect();
            let responses = handle.block_on(async move {
                use futures_util::stream::{self, StreamExt};
                stream::iter(batches)
                    .map(|batch| {
                        let client = client.clone();
                        async move {
                            let request = MissingObjectsRequest { digests: batch };
                            client
                                .missing_objects(&request)
                                .await
                                .map_err(|e| store_error(e, None))
                        }
                    })
                    .buffer_unordered(MISSING_CONCURRENCY)
                    .collect::<Vec<_>>()
                    .await
            });
            for response in responses {
                missing.extend(response?.missing);
            }
        }
        let mut seen = std::collections::HashSet::with_capacity(missing.len());
        Ok(digests
            .iter()
            .filter(|digest| missing.contains(*digest) && seen.insert((*digest).clone()))
            .cloned()
            .collect())
    }

    /// Downloads the stored compressed `BOBJ` representation of `digest`,
    /// decodes and verifies SHA-256 locally, and writes the verified bytes
    /// into a new file at `path`. Cuts network bytes and controller CPU
    /// compared to `?raw=1`. Blocking; see the type documentation.
    pub fn fetch_to_file(&self, digest: &Digest, path: &Path) -> Result<u64, StoreError> {
        self.guard()?;
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let result = self
            .download(digest, false, &mut file)
            .and_then(|len| flush_file(&file).map(|()| len).map_err(StoreError::Io));
        drop(file);
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    /// Downloads the raw bytes of an object into a new file at `path` and
    /// returns their number.
    ///
    /// The file is created exclusively: an existing `path` fails with
    /// `AlreadyExists` and is left untouched. The bytes are hashed as they
    /// are written; if the transfer fails or the content does not match
    /// `digest`, the file is removed again and an error is returned, so a
    /// file that this call leaves behind is complete and verified. While
    /// the call is running the file is incomplete. Blocking; see the type
    /// documentation.
    pub fn fetch_raw_to_file(&self, digest: &Digest, path: &Path) -> Result<u64, StoreError> {
        self.guard()?;
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let result = self
            .download(digest, true, &mut file)
            .and_then(|len| flush_file(&file).map(|()| len).map_err(StoreError::Io));
        drop(file);
        if result.is_err() {
            // Best effort: the error being returned is the one that matters.
            let _ = std::fs::remove_file(path);
        }
        result
    }

    /// Uploads a batch of already-compressed `BOBJ` objects concurrently,
    /// packing small objects into `POST /objects/batch-put` frames and
    /// streaming larger objects via `PUT /objects/{digest}`. Transparently
    /// falls back to single-object uploads against older controllers. Returns
    /// the total uncompressed byte count of the uploaded objects.
    pub fn put_compressed_batch<F>(
        &self,
        digests: &[Digest],
        concurrency: usize,
        open_compressed: F,
    ) -> Result<u64, StoreError>
    where
        F: Fn(&Digest) -> Result<(File, u64), StoreError> + Send + Sync,
    {
        self.guard()?;
        if digests.is_empty() {
            return Ok(0);
        }
        if !self.batch_put_supported.load(Ordering::Acquire) {
            return self.put_compressed_singles(digests, concurrency, &open_compressed);
        }

        let mut total_bytes = 0u64;
        let mut large_digests = Vec::new();
        let mut fallback_digests = Vec::new();
        let mut pending_batches: Vec<PendingBatch> = Vec::new();
        let mut current = PendingBatch::new();
        let mut scratch = Vec::new();
        let batch_concurrency = concurrency.clamp(1, BATCH_PUT_CONCURRENCY);

        for (idx, digest) in digests.iter().enumerate() {
            if !self.batch_put_supported.load(Ordering::Acquire) {
                fallback_digests.extend(digests[idx..].iter().cloned());
                break;
            }
            let (mut file, stored_len) = open_compressed(digest)?;
            if stored_len > batch::MAX_BATCH_OBJECT_BYTES {
                drop(file);
                large_digests.push(digest.clone());
                continue;
            }
            let len_usize = usize::try_from(stored_len).map_err(|_| {
                StoreError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stored object length overflows usize",
                ))
            })?;
            scratch.resize(len_usize, 0);
            file.read_exact(&mut scratch).map_err(StoreError::Io)?;
            drop(file);
            if scratch.len() < format::HEADER_LEN {
                return Err(StoreError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stored object is shorter than its header",
                )));
            }
            let mut hdr = [0u8; format::HEADER_LEN];
            hdr.copy_from_slice(&scratch[..format::HEADER_LEN]);
            let header = format::Header::parse(&hdr).map_err(StoreError::Io)?;

            let entry_bytes = batch::BATCH_ENTRY_HEADER_LEN + len_usize;
            let would_exceed_count = current.digests.len() >= BATCH_PUT_MAX_OBJECTS;
            let would_exceed_bytes = !current.digests.is_empty()
                && current.buf.len().saturating_add(entry_bytes) > BATCH_PUT_MAX_BYTES;
            if would_exceed_count || would_exceed_bytes {
                pending_batches.push(current.finish()?);
                current = PendingBatch::new();
                let flush_threshold = if self.batch_put_probed.load(Ordering::Acquire) {
                    batch_concurrency
                } else {
                    1
                };
                if pending_batches.len() >= flush_threshold {
                    let to_send = std::mem::take(&mut pending_batches);
                    total_bytes = total_bytes.saturating_add(self.flush_put_batches(
                        to_send,
                        batch_concurrency,
                        &mut fallback_digests,
                    )?);
                    if !self.batch_put_supported.load(Ordering::Acquire) {
                        fallback_digests.push(digest.clone());
                        fallback_digests.extend(digests[idx + 1..].iter().cloned());
                        break;
                    }
                }
            }
            current.push(digest, &scratch, header.len)?;
        }

        if !current.digests.is_empty() {
            if self.batch_put_supported.load(Ordering::Acquire) {
                pending_batches.push(current.finish()?);
            } else {
                fallback_digests.extend(current.digests);
            }
        }
        if !pending_batches.is_empty() {
            if self.batch_put_supported.load(Ordering::Acquire) {
                if !self.batch_put_probed.load(Ordering::Acquire) && pending_batches.len() > 1 {
                    let first = pending_batches.remove(0);
                    total_bytes = total_bytes.saturating_add(self.flush_put_batches(
                        vec![first],
                        1,
                        &mut fallback_digests,
                    )?);
                }
                if !pending_batches.is_empty() {
                    if self.batch_put_supported.load(Ordering::Acquire) {
                        total_bytes = total_bytes.saturating_add(self.flush_put_batches(
                            pending_batches,
                            batch_concurrency,
                            &mut fallback_digests,
                        )?);
                    } else {
                        for batch in pending_batches {
                            fallback_digests.extend(batch.digests);
                        }
                    }
                }
            } else {
                for batch in pending_batches {
                    fallback_digests.extend(batch.digests);
                }
            }
        }

        fallback_digests.extend(large_digests);
        if !fallback_digests.is_empty() {
            total_bytes = total_bytes.saturating_add(self.put_compressed_singles(
                &fallback_digests,
                concurrency,
                &open_compressed,
            )?);
        }
        Ok(total_bytes)
    }

    fn flush_put_batches(
        &self,
        batches: Vec<PendingBatch>,
        concurrency: usize,
        fallback_digests: &mut Vec<Digest>,
    ) -> Result<u64, StoreError> {
        let client = self.client.clone();
        let workers = concurrency
            .clamp(1, BATCH_PUT_CONCURRENCY)
            .min(batches.len());
        let results: Vec<(Vec<Digest>, u64, Result<(), ClientError>)> =
            self.runtime.handle()?.block_on(async move {
                use futures_util::stream::{self, StreamExt};
                stream::iter(batches)
                    .map(|batch| {
                        let client = client.clone();
                        async move {
                            let PendingBatch {
                                buf,
                                digests,
                                uncompressed_bytes,
                            } = batch;
                            let res = client.batch_put_objects(Bytes::from(buf)).await;
                            (digests, uncompressed_bytes, res)
                        }
                    })
                    .buffer_unordered(workers)
                    .collect()
                    .await
            });
        let mut uploaded = 0u64;
        let mut first_err: Option<StoreError> = None;
        for (digests, uncompressed_bytes, res) in results {
            match res {
                Ok(()) => {
                    self.batch_put_probed.store(true, Ordering::Release);
                    uploaded = uploaded.saturating_add(uncompressed_bytes);
                }
                Err(error) if is_unsupported_batch_route(&error) => {
                    self.batch_put_supported.store(false, Ordering::Release);
                    fallback_digests.extend(digests);
                }
                Err(error) => {
                    if first_err.is_none() {
                        first_err = Some(store_error(error, None));
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(uploaded)
    }

    fn put_compressed_singles<F>(
        &self,
        digests: &[Digest],
        concurrency: usize,
        open_compressed: &F,
    ) -> Result<u64, StoreError>
    where
        F: Fn(&Digest) -> Result<(File, u64), StoreError> + Send + Sync,
    {
        if digests.is_empty() {
            return Ok(0);
        }
        let workers = concurrency.clamp(1, 32).min(digests.len());
        let mem_limit = self.options.memory_spool_bytes;
        let client = self.client.clone();
        let open_ref = open_compressed;

        let upload_all = async {
            use tokio::sync::Semaphore;
            let sem = Arc::new(Semaphore::new(workers));
            let total_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let first_err: Arc<Mutex<Option<StoreError>>> = Arc::new(Mutex::new(None));

            // Prepare URLs up front so async tasks only own plain data.
            let mut prepared = Vec::with_capacity(digests.len());
            for digest in digests {
                prepared.push((digest.clone(), self.object_url(digest)?));
            }

            // Use scoped blocking + async concurrency via `futures_util::stream`
            // without requiring `F: 'static`.
            use futures_util::stream::{self, StreamExt};
            let results: Vec<Result<u64, StoreError>> = stream::iter(prepared)
                .map(|(digest, url)| {
                    let sem = sem.clone();
                    let client = client.clone();
                    let first_err = first_err.clone();
                    async move {
                        let _permit = sem
                            .acquire_owned()
                            .await
                            .map_err(|_| StoreError::Unavailable("upload cancelled".into()))?;
                        if first_err
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .is_some()
                        {
                            return Ok(0);
                        }
                        let (mut file, stored_len) = open_ref(&digest)?;
                        let (header, source) = if stored_len <= mem_limit as u64 {
                            let len_usize = stored_len as usize;
                            let buf = if len_usize > 64 * 1024 {
                                tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
                                    let mut buf = vec![0u8; len_usize];
                                    file.read_exact(&mut buf)?;
                                    Ok(buf)
                                })
                                .await
                                .map_err(|e| StoreError::Io(io::Error::other(e)))?
                                .map_err(StoreError::Io)?
                            } else {
                                let mut buf = vec![0u8; len_usize];
                                file.read_exact(&mut buf).map_err(StoreError::Io)?;
                                buf
                            };
                            if buf.len() < format::HEADER_LEN {
                                return Err(StoreError::Io(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "stored object is shorter than its header",
                                )));
                            }
                            let mut hdr = [0u8; format::HEADER_LEN];
                            hdr.copy_from_slice(&buf[..format::HEADER_LEN]);
                            let header = format::Header::parse(&hdr).map_err(StoreError::Io)?;
                            (header, UploadSource::Memory(Bytes::from(buf)))
                        } else {
                            let header =
                                format::Header::read_from(&mut file).map_err(StoreError::Io)?;
                            file.seek(SeekFrom::Start(0)).map_err(StoreError::Io)?;
                            (header, UploadSource::File(Arc::new(Mutex::new(file))))
                        };
                        upload_source_async(&client, &url, &digest, stored_len, &source)
                            .await
                            .map_err(|e| store_error(e, Some(&digest)))?;
                        Ok(header.len)
                    }
                })
                .buffer_unordered(workers)
                .collect()
                .await;

            for res in results {
                match res {
                    Ok(len) => {
                        total_bytes.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(err) => {
                        let mut slot = first_err.lock().unwrap_or_else(PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(err);
                        }
                    }
                }
            }
            if let Some(err) = first_err
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                return Err(err);
            }
            Ok(total_bytes.load(std::sync::atomic::Ordering::Relaxed))
        };

        self.runtime.handle()?.block_on(upload_all)
    }

    /// Streams the stored `BOBJ` compressed representation of `digest` straight
    /// into `consume` without decompressing it (e.g. `FsStore::put_compressed`),
    /// with full transient retries and idle-timeout protection. Blocking; see
    /// the type documentation.
    pub fn fetch_compressed_into<T, F>(
        &self,
        digest: &Digest,
        mut consume: F,
    ) -> Result<T, StoreError>
    where
        F: FnMut(&mut dyn Read) -> Result<T, StoreError>,
    {
        self.guard()?;
        let handle = self.runtime.handle()?;
        let url = self.object_url(digest)?;
        let mut attempts = Attempts::new(&self.client.options().retry);
        loop {
            let mut call = Call::new(Method::GET, url.clone()).accept(OBJECT_CONTENT_TYPE);
            call.retry = false;
            let attempt = (|| -> Result<T, Interrupted> {
                let response = handle
                    .block_on(self.client.open_once(&call))
                    .map_err(|failure| Interrupted::Transfer(failure.error))?;
                let limit = Cell::new(format::max_stored_len(self.options.max_object_bytes));
                let failure = RefCell::new(None);
                let mut body = ChunkReader {
                    response,
                    handle,
                    idle: self.client.options().stream_idle_timeout,
                    current: Bytes::new(),
                    received: 0,
                    limit: &limit,
                    failure: &failure,
                };
                match consume(&mut body) {
                    Ok(out) => Ok(out),
                    Err(error) => match failure.take() {
                        Some(transfer) => Err(Interrupted::Transfer(transfer)),
                        None => Err(Interrupted::Store(error)),
                    },
                }
            })();
            let error = match attempt {
                Ok(out) => return Ok(out),
                Err(Interrupted::Store(error)) => return Err(error),
                Err(Interrupted::Transfer(error)) => error,
            };
            if !error.is_transient() {
                return Err(store_error(error, Some(digest)));
            }
            let Some(delay) = attempts.next_delay() else {
                return Err(store_error(error, Some(digest)));
            };
            tracing::debug!(%error, %digest, "repeating a compressed object download");
            handle.block_on(async move { tokio::time::sleep(delay).await });
        }
    }

    /// Downloads the stored `BOBJ` compressed representation of `digest`
    /// straight into `Vec<u8>` without decompressing it (the caller's
    /// `FsStore::put_compressed` verifies both the zstd frame and the SHA-256
    /// digest while storing).
    pub fn download_compressed_bytes(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        self.fetch_compressed_into(digest, |reader| {
            let mut out = Vec::new();
            reader.read_to_end(&mut out)?;
            Ok(out)
        })
    }

    /// Refuses to block a thread that belongs to a runtime.
    fn guard(&self) -> Result<(), StoreError> {
        if Handle::try_current().is_ok() {
            return Err(StoreError::Unavailable(IN_RUNTIME.to_owned()));
        }
        Ok(())
    }

    fn object_url(&self, digest: &Digest) -> Result<Url, StoreError> {
        self.client
            .endpoint(&["objects", digest.as_str()])
            .map_err(|e| store_error(e, None))
    }

    fn spool(&self) -> Spool {
        Spool::new(
            self.options.memory_spool_bytes,
            self.options.spool_dir.as_deref(),
        )
    }

    /// Sends a stored-format object, repeating the upload after a transient
    /// failure.
    fn upload(
        &self,
        digest: &Digest,
        stored_len: u64,
        content: SpoolContent,
    ) -> Result<(), StoreError> {
        let url = self.object_url(digest)?;
        let source = match content {
            SpoolContent::Memory(bytes) => UploadSource::Memory(Bytes::from(bytes)),
            SpoolContent::File(file) => UploadSource::File(Arc::new(Mutex::new(file))),
        };
        self.runtime
            .handle()?
            .block_on(upload_source_async(
                &self.client,
                &url,
                digest,
                stored_len,
                &source,
            ))
            .map_err(|e| store_error(e, Some(digest)))
    }

    /// Downloads an object into `sink`, verified, and returns the number of
    /// content bytes written. With `raw` the controller sends the content
    /// itself; otherwise the stored encoding, which is decoded here.
    ///
    /// `sink` holds exactly the verified content when this returns `Ok`.
    /// After a transient failure the sink is emptied and the download
    /// starts again, within the client's retry policy.
    fn download(&self, digest: &Digest, raw: bool, sink: &mut dyn Sink) -> Result<u64, StoreError> {
        let handle = self.runtime.handle()?;
        let mut url = self.object_url(digest)?;
        if raw {
            url.query_pairs_mut().append_pair("raw", "1");
        }
        let mut attempts = Attempts::new(&self.client.options().retry);
        loop {
            let error = match self.download_once(handle, &url, digest, raw, sink) {
                Ok(len) => return Ok(len),
                Err(Interrupted::Store(error)) => return Err(error),
                Err(Interrupted::Transfer(error)) => error,
            };
            if !error.is_transient() {
                return Err(store_error(error, Some(digest)));
            }
            let Some(delay) = attempts.next_delay() else {
                return Err(store_error(error, Some(digest)));
            };
            tracing::debug!(%error, %digest, "repeating an object download");
            // The timer has to be created inside the runtime, which this
            // thread is not part of.
            handle.block_on(async move { tokio::time::sleep(delay).await });
            sink.reset()?;
        }
    }

    fn download_once(
        &self,
        handle: &Handle,
        url: &Url,
        digest: &Digest,
        raw: bool,
        sink: &mut dyn Sink,
    ) -> Result<u64, Interrupted> {
        let mut call = Call::new(Method::GET, url.clone()).accept(if raw {
            "application/octet-stream"
        } else {
            OBJECT_CONTENT_TYPE
        });
        // `download` repeats the whole transfer, so one try is one request.
        call.retry = false;
        let response = handle
            .block_on(self.client.open_once(&call))
            .map_err(|failure| Interrupted::Transfer(failure.error))?;

        let max = self.options.max_object_bytes;
        let limit = Cell::new(if raw {
            max
        } else {
            format::max_stored_len(max)
        });
        let failure = RefCell::new(None);
        let mut body = ChunkReader {
            response,
            handle,
            idle: self.client.options().stream_idle_timeout,
            current: Bytes::new(),
            received: 0,
            limit: &limit,
            failure: &failure,
        };

        let copied = if raw {
            let mut hasher = DigestWriter::new();
            copy(&mut body, sink, Some(&mut hasher)).and_then(|len| {
                let (actual, _) = hasher.finish();
                if actual == *digest {
                    Ok(len)
                } else {
                    Err(StoreError::DigestMismatch {
                        expected: digest.clone(),
                        actual,
                    })
                }
            })
        } else {
            format::decode(&mut body, digest)
                .map_err(StoreError::Io)
                .and_then(|(mut content, len)| {
                    if len > max {
                        return Err(StoreError::TooLarge { limit: max });
                    }
                    // Past this point the stream cannot be valid.
                    limit.set(format::max_stored_len(len));
                    // The digest and the length are checked by `content`
                    // when the copy reaches the end of the stream.
                    copy(&mut content, sink, None)
                })
        };
        match copied {
            Ok(len) => Ok(len),
            Err(error) => match failure.take() {
                // The decoder only saw the stream end; the cause was the
                // transfer.
                Some(transfer) => Err(Interrupted::Transfer(transfer)),
                None => Err(Interrupted::Store(error)),
            },
        }
    }
}

impl ObjectStore for HttpObjectStore {
    fn contains(&self, digest: &Digest) -> Result<bool, StoreError> {
        Ok(self.missing(std::slice::from_ref(digest))?.is_empty())
    }

    fn put(
        &self,
        reader: &mut dyn Read,
        expected: Option<&Digest>,
    ) -> Result<(Digest, u64), StoreError> {
        self.guard()?;
        let mut spool = self.spool();
        let encoded = format::encode(reader, &mut spool, self.options.max_object_bytes)?;
        if let Some(expected) = expected
            && *expected != encoded.digest
        {
            return Err(StoreError::DigestMismatch {
                expected: expected.clone(),
                actual: encoded.digest,
            });
        }
        if self.contains(&encoded.digest)? {
            return Ok((encoded.digest, encoded.len));
        }
        self.upload(&encoded.digest, encoded.stored_len, spool.into_content())?;
        Ok((encoded.digest, encoded.len))
    }

    fn open(&self, digest: &Digest) -> Result<Box<dyn Read + Send>, StoreError> {
        self.guard()?;
        let mut spool = self.spool();
        self.download(digest, false, &mut spool)?;
        spool.seek(SeekFrom::Start(0))?;
        Ok(Box::new(spool))
    }

    /// Uses `HEAD /objects/{digest}` and its [`OBJECT_LENGTH_HEADER`].
    fn size(&self, digest: &Digest) -> Result<Option<u64>, StoreError> {
        self.guard()?;
        let call = Call::new(Method::HEAD, self.object_url(digest)?);
        let response = match self.runtime.handle()?.block_on(self.client.open(&call)) {
            Ok(response) => response,
            Err(error) if is_not_found(&error) => return Ok(None),
            Err(error) => return Err(store_error(error, Some(digest))),
        };
        let length = response
            .headers()
            .get(HeaderName::from_static(OBJECT_LENGTH_HEADER))
            .and_then(|value| value.to_str().ok())
            .and_then(|text| text.trim().parse::<u64>().ok());
        match length {
            Some(length) => Ok(Some(length)),
            None => Err(StoreError::Unavailable(format!(
                "the controller did not report the length of object {digest} \
                 (no usable `{OBJECT_LENGTH_HEADER}` header)"
            ))),
        }
    }

    fn verifies_on_open(&self) -> bool {
        true
    }

    fn fetch_compressed_into(
        &self,
        digest: &Digest,
        sink: &mut (dyn FnMut(&mut dyn Read) -> Result<u64, StoreError> + Send),
    ) -> Result<Option<u64>, StoreError> {
        HttpObjectStore::fetch_compressed_into(self, digest, |reader| sink(reader)).map(Some)
    }

    fn fetch_compressed_batch_into(
        &self,
        digests: &[Digest],
        sink: &mut (dyn FnMut(&Digest, &[u8]) -> Result<(), StoreError> + Send),
    ) -> Result<Option<usize>, StoreError> {
        self.guard()?;
        if !self.batch_get_supported.load(Ordering::Acquire) {
            return Ok(None);
        }
        if digests.is_empty() {
            return Ok(Some(0));
        }
        let handle = self.runtime.handle()?;
        let chunks: Vec<Vec<Digest>> = digests
            .chunks(BATCH_GET_CHUNK)
            .map(|chunk| chunk.to_vec())
            .collect();
        let mut chunk_iter = chunks.into_iter().peekable();
        let mut fetched = 0usize;

        if !self.batch_get_probed.load(Ordering::Acquire)
            && let Some(first) = chunk_iter.next()
        {
            let req = MissingObjectsRequest { digests: first };
            match handle.block_on(self.client.batch_get_objects(&req)) {
                Ok(body) => {
                    self.batch_get_probed.store(true, Ordering::Release);
                    fetched += deliver_batch_response(&body, sink)?;
                }
                Err(error) if is_unsupported_batch_route(&error) => {
                    self.batch_get_supported.store(false, Ordering::Release);
                    return Ok(None);
                }
                Err(error) => return Err(store_error(error, None)),
            }
        }

        while chunk_iter.peek().is_some() {
            if !self.batch_get_supported.load(Ordering::Acquire) {
                return Ok(None);
            }
            let window: Vec<Vec<Digest>> =
                chunk_iter.by_ref().take(BATCH_GET_CONCURRENCY).collect();
            let client = self.client.clone();
            let responses: Vec<Result<Bytes, ClientError>> = handle.block_on(async move {
                use futures_util::stream::{self, StreamExt};
                stream::iter(window)
                    .map(|batch| {
                        let client = client.clone();
                        async move {
                            let req = MissingObjectsRequest { digests: batch };
                            client.batch_get_objects(&req).await
                        }
                    })
                    .buffer_unordered(BATCH_GET_CONCURRENCY)
                    .collect()
                    .await
            });
            for response in responses {
                match response {
                    Ok(body) => {
                        fetched += deliver_batch_response(&body, sink)?;
                    }
                    Err(error) if is_unsupported_batch_route(&error) => {
                        self.batch_get_supported.store(false, Ordering::Release);
                        return Ok(None);
                    }
                    Err(error) => return Err(store_error(error, None)),
                }
            }
        }
        Ok(Some(fetched))
    }
}

struct PendingBatch {
    buf: Vec<u8>,
    digests: Vec<Digest>,
    uncompressed_bytes: u64,
}

impl PendingBatch {
    fn new() -> Self {
        let mut buf = Vec::with_capacity(4096);
        batch::encode_batch_header(&mut buf, 0);
        Self {
            buf,
            digests: Vec::new(),
            uncompressed_bytes: 0,
        }
    }

    fn push(
        &mut self,
        digest: &Digest,
        payload: &[u8],
        uncompressed_len: u64,
    ) -> Result<(), StoreError> {
        batch::write_batch_entry(&mut self.buf, digest, payload).map_err(StoreError::Io)?;
        self.digests.push(digest.clone());
        self.uncompressed_bytes = self.uncompressed_bytes.saturating_add(uncompressed_len);
        Ok(())
    }

    fn finish(mut self) -> Result<Self, StoreError> {
        let count = u32::try_from(self.digests.len()).map_err(|_| {
            StoreError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "object batch count overflows u32",
            ))
        })?;
        batch::patch_batch_count(&mut self.buf, count).map_err(StoreError::Io)?;
        Ok(self)
    }
}

#[allow(clippy::type_complexity)]
fn deliver_batch_response(
    body: &[u8],
    sink: &mut (dyn FnMut(&Digest, &[u8]) -> Result<(), StoreError> + Send),
) -> Result<usize, StoreError> {
    let entries = batch::decode_batch(body, true).map_err(StoreError::Io)?;
    let mut delivered = 0usize;
    for (digest, payload) in entries {
        if payload.is_empty() {
            continue;
        }
        sink(&digest, payload)?;
        delivered += 1;
    }
    Ok(delivered)
}

async fn upload_source_async(
    client: &Client,
    url: &Url,
    digest: &Digest,
    stored_len: u64,
    source: &UploadSource,
) -> Result<(), ClientError> {
    let mut attempts = Attempts::new(&client.options().retry);
    loop {
        let call = Call::new(Method::PUT, url.clone())
            .header(CONTENT_TYPE, HeaderValue::from_static(OBJECT_CONTENT_TYPE))
            .header(CONTENT_LENGTH, HeaderValue::from(stored_len));
        let progress = Arc::new(Progress::new());
        let body = source.body(stored_len, progress.clone());
        let answer = tokio::select! {
            answer = client.upload_once(&call, body) => answer,
            () = progress.stalled(client.options().stream_idle_timeout, stored_len) => {
                Err(Failure::from(ClientError::Timeout))
            }
        };
        let failure = match answer {
            Ok(_) => return Ok(()),
            Err(failure) => failure,
        };
        if !failure.transient {
            return Err(failure.error);
        }
        let delay = attempts.next_delay();
        if let Some(delay) = delay {
            tracing::debug!(error = %failure.error, %digest, "repeating an object upload");
            tokio::time::sleep(delay).await;
        }
        if is_stored(client, digest).await {
            return Ok(());
        }
        if delay.is_none() {
            return Err(failure.error);
        }
    }
}

fn flush_file(file: &File) -> io::Result<()> {
    // Avoid F_FULLFSYNC stalls on macOS for downloaded build artifacts.
    file.sync_data()
}

/// Asks once whether the controller has the object. Any failure is `false`.
async fn is_stored(client: &Client, digest: &Digest) -> bool {
    let request = MissingObjectsRequest {
        digests: vec![digest.clone()],
    };
    let call = client
        .endpoint(&["objects", "missing"])
        .and_then(|url| Call::new(Method::POST, url).json(&request));
    let Ok(call) = call else {
        return false;
    };
    client
        .json_once::<MissingObjectsResponse>(&call)
        .await
        .is_ok_and(|response| !response.missing.contains(digest))
}

/// How far one upload has got, to notice one that stopped moving.
struct Progress {
    /// When the connection last asked for more of the body, and whether it
    /// has been given all of it.
    state: Mutex<(Instant, bool)>,
}

impl Progress {
    fn new() -> Self {
        Self {
            state: Mutex::new((Instant::now(), false)),
        }
    }

    fn advance(&self, complete: bool) {
        // The lock only guards a plain value, which is valid even if a
        // holder panicked.
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = (Instant::now(), complete);
    }

    /// Resolves once nothing has happened for `idle`. After the whole body
    /// has been handed over, the wait for the answer also allows for the
    /// controller verifying `len` bytes. Never resolves without `idle`.
    async fn stalled(&self, idle: Option<Duration>, len: u64) {
        let Some(idle) = idle else {
            return std::future::pending().await;
        };
        loop {
            let (last, complete) = *self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let allowed = if complete {
                idle.saturating_add(Duration::from_secs(len / VERIFY_BYTES_PER_SEC))
            } else {
                idle
            };
            let Some(left) = allowed.checked_sub(last.elapsed()) else {
                return;
            };
            tokio::time::sleep(left.max(Duration::from_millis(1))).await;
        }
    }
}

/// Where an upload reads its bytes from on every try.
enum UploadSource {
    Memory(Bytes),
    File(Arc<Mutex<File>>),
}

impl UploadSource {
    /// A fresh body over the first `len` bytes, reporting to `progress`.
    ///
    /// A file body reads at explicit offsets under the lock, one chunk per
    /// blocking task, so the body of an abandoned try that is still being
    /// torn down cannot move the position under a later try.
    fn body(&self, len: u64, progress: Arc<Progress>) -> reqwest::Body {
        if let UploadSource::Memory(bytes) = self
            && len <= UPLOAD_CHUNK as u64
            && bytes.len() as u64 >= len
        {
            progress.advance(true);
            return reqwest::Body::from(bytes.slice(..len as usize));
        }
        let source = match self {
            UploadSource::Memory(bytes) => UploadSource::Memory(bytes.clone()),
            UploadSource::File(file) => UploadSource::File(file.clone()),
        };
        let stream = futures_util::stream::unfold((source, 0u64), move |(source, offset)| {
            let progress = progress.clone();
            async move {
                if offset >= len {
                    return None;
                }
                let want = usize::try_from(len - offset)
                    .unwrap_or(UPLOAD_CHUNK)
                    .min(UPLOAD_CHUNK);
                match source.chunk(offset, want).await {
                    Ok(chunk) => {
                        let next = offset + chunk.len() as u64;
                        progress.advance(next >= len);
                        Some((Ok(chunk), (source, next)))
                    }
                    // Ends the stream after reporting the error.
                    Err(error) => Some((Err(error), (source, len))),
                }
            }
        });
        reqwest::Body::wrap_stream(stream)
    }

    /// Exactly `want` bytes starting at `offset`.
    async fn chunk(&self, offset: u64, want: usize) -> io::Result<Bytes> {
        match self {
            UploadSource::Memory(bytes) => usize::try_from(offset)
                .ok()
                .and_then(|start| Some(start..start.checked_add(want)?))
                .filter(|range| range.end <= bytes.len())
                .map(|range| bytes.slice(range))
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof)),
            UploadSource::File(file) => {
                let file = file.clone();
                tokio::task::spawn_blocking(move || read_at(&file, offset, want))
                    .await
                    .unwrap_or_else(|e| Err(io::Error::other(e)))
            }
        }
    }
}

/// Reads exactly `want` bytes at `offset`.
fn read_at(file: &Mutex<File>, offset: u64, want: usize) -> io::Result<Bytes> {
    let mut file = file
        .lock()
        .map_err(|_| io::Error::other("the spool file lock is poisoned"))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut chunk = vec![0u8; want];
    file.read_exact(&mut chunk)?;
    Ok(Bytes::from(chunk))
}

/// Why one download try ended.
enum Interrupted {
    /// The connection failed; another try may succeed.
    Transfer(ClientError),
    /// The object, or writing it locally, is the problem.
    Store(StoreError),
}

/// Destination of a download that can be emptied for another try.
trait Sink: Write {
    fn reset(&mut self) -> io::Result<()>;
}

impl Sink for Spool {
    fn reset(&mut self) -> io::Result<()> {
        Spool::reset(self)
    }
}

impl Sink for File {
    fn reset(&mut self) -> io::Result<()> {
        self.set_len(0)?;
        self.seek(SeekFrom::Start(0))?;
        Ok(())
    }
}

/// Copies `reader` to its end into `sink`, hashing on the way if asked.
fn copy(
    reader: &mut dyn Read,
    sink: &mut dyn Sink,
    mut hasher: Option<&mut DigestWriter>,
) -> Result<u64, StoreError> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => return Ok(total),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(StoreError::Io(error)),
        };
        if let Some(hasher) = hasher.as_deref_mut() {
            hasher.update(&buffer[..read]);
        }
        sink.write_all(&buffer[..read])?;
        total += read as u64;
    }
}

/// A response body as a blocking reader.
///
/// Each read waits for the next chunk on the runtime. A transfer failure is
/// recorded in `failure` (the `io::Error` it returns loses the detail), and
/// a body longer than `limit` is `InvalidData`.
struct ChunkReader<'a> {
    response: Response,
    handle: &'a Handle,
    idle: Option<Duration>,
    current: Bytes,
    received: u64,
    limit: &'a Cell<u64>,
    failure: &'a RefCell<Option<ClientError>>,
}

impl ChunkReader<'_> {
    fn next_chunk(&mut self) -> Result<Option<Bytes>, ClientError> {
        let idle = self.idle;
        let response = &mut self.response;
        self.handle.block_on(async move {
            let chunk = match idle {
                Some(idle) => tokio::time::timeout(idle, response.chunk())
                    .await
                    .map_err(|_| ClientError::Timeout)?,
                None => response.chunk().await,
            };
            chunk.map_err(ClientError::from_reqwest)
        })
    }
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.current.is_empty() {
            match self.next_chunk() {
                Ok(Some(chunk)) => {
                    self.received = self.received.saturating_add(chunk.len() as u64);
                    if self.received > self.limit.get() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "the object is longer than its announced or permitted length",
                        ));
                    }
                    self.current = chunk;
                }
                Ok(None) => return Ok(0),
                Err(error) => {
                    self.failure.replace(Some(error.clone()));
                    return Err(io::Error::other(error));
                }
            }
        }
        let take = buf.len().min(self.current.len());
        buf[..take].copy_from_slice(&self.current[..take]);
        self.current = self.current.slice(take..);
        Ok(take)
    }
}

fn is_not_found(error: &ClientError) -> bool {
    match error {
        ClientError::Api(api) => api.code == ErrorCode::NotFound,
        ClientError::Http { status, .. } => *status == 404,
        _ => false,
    }
}

fn is_unsupported_batch_route(error: &ClientError) -> bool {
    match error {
        ClientError::Api(api) => api.code == ErrorCode::NotFound,
        ClientError::Http { status, .. } => matches!(*status, 404 | 405),
        _ => false,
    }
}

/// Expresses a client failure in the vocabulary of the store interface.
fn store_error(error: ClientError, digest: Option<&Digest>) -> StoreError {
    match digest {
        Some(digest) if is_not_found(&error) => StoreError::NotFound(digest.clone()),
        _ => StoreError::Unavailable(error.to_string()),
    }
}
