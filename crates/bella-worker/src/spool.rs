//! The log spool: output of managed processes on local disk, and what of it
//! still has to reach the controller.
//!
//! Every `(step, stream)` of an attempt is a sequence of segment files
//! `spool/<attempt>/<step>.<stream>.<start offset>.log`. Offsets are byte
//! offsets within the stream, so a chunk is identified by where it starts
//! and resending it is idempotent. A segment is deleted once the controller
//! acknowledged everything in it.
//!
//! The spool is the source of truth for how much was produced. The journal
//! is told (`record_log_produced`) before bytes are handed to the
//! connection, never after.

use crate::b64;
use bella_core::defaults::LOG_CHUNK_BYTES;
use bella_core::protocol::{AttemptRef, LogChunk, LogStream};
use bella_core::{AttemptId, UnixMillis};
use bella_journal::Journal;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Bytes a pump reads from a pipe at a time.
const PUMP_BUFFER_BYTES: usize = 16 * 1024;

fn stream_name(stream: LogStream) -> &'static str {
    match stream {
        LogStream::Stdout => "stdout",
        LogStream::Stderr => "stderr",
        LogStream::System => "system",
    }
}

fn stream_from_name(name: &str) -> Option<LogStream> {
    match name {
        "stdout" => Some(LogStream::Stdout),
        "stderr" => Some(LogStream::Stderr),
        "system" => Some(LogStream::System),
        _ => None,
    }
}

type StreamKey = (String, LogStream);

struct Segment {
    start: u64,
    len: u64,
    path: PathBuf,
}

#[derive(Default)]
struct Stream {
    segments: VecDeque<Segment>,
    /// Open handle on the last segment.
    writer: Option<File>,
    /// Cached read handle for `(segment.start, File)` to avoid per-chunk open.
    reader: Option<(u64, File)>,
    /// End of the stream: bytes written to the spool so far.
    produced: u64,
    /// Total bytes received from the step pipe, including bytes discarded after
    /// log truncation (used for per-step silence detection).
    received: u64,
    /// Bytes the controller confirmed.
    acked: u64,
    /// Bytes handed to the current connection.
    sent: u64,
    /// A read or journal failure prevents sending this stream on this connection.
    unavailable: bool,
    /// The producer hit the allowance; `produced` is final.
    truncated: bool,
    /// The final, truncated chunk went out on the current connection.
    truncation_sent: bool,
    /// What the journal was told.
    journal_produced: u64,
    journal_truncated: bool,
    /// When the current unacknowledged in-flight bytes last made progress.
    /// Cleared whenever `sent == acked`.
    in_flight_since: Option<UnixMillis>,
    /// Monotonic time when this stream first accumulated unsent bytes since
    /// the last drain, used to coalesce tiny burst writes into larger chunks.
    /// `None` means either no bytes are buffered or the stream should flush
    /// immediately (for example after a rewind or reconnect).
    first_unsent_at: Option<Instant>,
    /// Coalesces bursts of duplicate gap-acknowledgements at the same `acked`
    /// offset so pipelined chunks past a gap trigger one rewind instead of
    /// multiplying resends.
    last_rewind: Option<(u64, UnixMillis)>,
}

impl Stream {
    fn has_unsent(&self) -> bool {
        !self.unavailable
            && (self.sent < self.produced || (self.truncated && !self.truncation_sent))
    }

    fn is_ready_to_send(
        &self,
        kind: LogStream,
        closed: bool,
        force_flush: bool,
        coalesce_bytes: u64,
        coalesce_window: Duration,
        now_mono: Instant,
    ) -> bool {
        if !self.has_unsent() {
            return false;
        }
        if force_flush
            || closed
            || self.truncated
            || kind == LogStream::System
            || coalesce_window.is_zero()
        {
            return true;
        }
        let unsent = self.produced.saturating_sub(self.sent);
        if unsent >= coalesce_bytes {
            return true;
        }
        match self.first_unsent_at {
            Some(since) => now_mono.saturating_duration_since(since) >= coalesce_window,
            None => true,
        }
    }

    fn coalesce_remaining(
        &self,
        kind: LogStream,
        closed: bool,
        force_flush: bool,
        coalesce_bytes: u64,
        coalesce_window: Duration,
        now_mono: Instant,
    ) -> Option<Duration> {
        if !self.has_unsent() {
            return None;
        }
        if self.is_ready_to_send(
            kind,
            closed,
            force_flush,
            coalesce_bytes,
            coalesce_window,
            now_mono,
        ) {
            return Some(Duration::ZERO);
        }
        let since = self.first_unsent_at?;
        Some(coalesce_window.saturating_sub(now_mono.saturating_duration_since(since)))
    }
}

struct Inner {
    streams: BTreeMap<StreamKey, Stream>,
    /// Captured output still allowed for the whole attempt.
    remaining: u64,
    /// The truncation notice was written.
    noticed: bool,
    /// No further output is accepted.
    closed: bool,
    /// The stream that was served last, so streams take turns.
    turn: Option<StreamKey>,
}

/// The spool of one attempt.
pub(crate) struct AttemptLogs {
    attempt: AttemptRef,
    dir: PathBuf,
    segment_bytes: u64,
    max_log_bytes: u64,
    coalesce_window: Duration,
    coalesce_bytes: u64,
    inner: Mutex<Inner>,
    wake: Arc<Notify>,
}

impl AttemptLogs {
    /// A new, empty spool in `dir` with `max_log_bytes` of captured output
    /// allowed across all its `Stdout` and `Stderr` streams.
    pub(crate) fn create(
        attempt: AttemptRef,
        dir: PathBuf,
        max_log_bytes: u64,
        segment_bytes: u64,
        coalesce_window: Duration,
        coalesce_bytes: u64,
        wake: Arc<Notify>,
    ) -> std::io::Result<Arc<Self>> {
        fs::create_dir_all(&dir)?;
        Ok(Arc::new(Self {
            attempt,
            dir,
            segment_bytes: segment_bytes.max(1),
            max_log_bytes,
            coalesce_window,
            coalesce_bytes: coalesce_bytes.max(1),
            inner: Mutex::new(Inner {
                streams: BTreeMap::new(),
                remaining: max_log_bytes,
                noticed: false,
                closed: false,
                turn: None,
            }),
            wake,
        }))
    }

    /// Rebuild the spool of an attempt from an earlier worker process from
    /// its segment files and the journal's offsets. It accepts `System`
    /// lines but no further captured output.
    pub(crate) fn load(
        attempt: AttemptRef,
        dir: PathBuf,
        journal: &Journal,
        segment_bytes: u64,
        coalesce_window: Duration,
        coalesce_bytes: u64,
        wake: Arc<Notify>,
    ) -> Arc<Self> {
        let mut streams: BTreeMap<StreamKey, Stream> = BTreeMap::new();
        let mut files: Vec<(StreamKey, u64, PathBuf, u64)> = Vec::new();
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let mut parts = name.split('.');
            let (Some(step), Some(stream), Some(start), Some("log"), None) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                continue;
            };
            let (Some(stream), Ok(start)) = (stream_from_name(stream), start.parse::<u64>()) else {
                continue;
            };
            // Query the file handle's metadata rather than `DirEntry::metadata`
            // so NTFS returns the current byte length even if another handle
            // still has the segment open for writing.
            let len = File::open(&path)
                .and_then(|file| file.metadata())
                .map(|meta| meta.len())
                .unwrap_or(0);
            files.push(((step.to_string(), stream), start, path, len));
        }
        files.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        for (key, start, path, len) in files {
            let stream = streams.entry(key).or_default();
            // Segments are contiguous by construction; a hole means files
            // were lost, and only what follows the hole can still be read.
            if stream.produced != start {
                stream.segments.clear();
            }
            stream.segments.push_back(Segment { start, len, path });
            stream.produced = start + len;
        }
        for cursor in journal.log_cursors(&attempt.attempt_id).unwrap_or_default() {
            let stream = streams.entry((cursor.step, cursor.stream)).or_default();
            stream.acked = cursor.offsets.acked.min(stream.produced);
            stream.journal_produced = cursor.offsets.produced;
            stream.journal_truncated = cursor.offsets.truncated;
            stream.truncated = cursor.offsets.truncated;
        }
        for stream in streams.values_mut() {
            stream.sent = stream.acked;
        }
        Arc::new(Self {
            attempt,
            dir,
            segment_bytes: segment_bytes.max(1),
            max_log_bytes: 0,
            coalesce_window,
            coalesce_bytes: coalesce_bytes.max(1),
            inner: Mutex::new(Inner {
                streams,
                remaining: 0,
                noticed: true,
                closed: false,
                turn: None,
            }),
            wake,
        })
    }

    /// Rebuild the spool of a resumed attempt from its existing segment files
    /// and journal cursors, keeping it open for new live output tailed from
    /// surviving step shims.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn load_live(
        attempt: AttemptRef,
        dir: PathBuf,
        journal: &Journal,
        max_log_bytes: u64,
        segment_bytes: u64,
        coalesce_window: Duration,
        coalesce_bytes: u64,
        wake: Arc<Notify>,
    ) -> Arc<Self> {
        let loaded = Self::load(
            attempt,
            dir,
            journal,
            segment_bytes,
            coalesce_window,
            coalesce_bytes,
            wake,
        );
        let mut inner = loaded.lock();
        for cursor in journal
            .log_cursors(&loaded.attempt.attempt_id)
            .unwrap_or_default()
        {
            let stream = inner
                .streams
                .entry((cursor.step, cursor.stream))
                .or_default();
            // When all earlier segments were acknowledged and deleted, the
            // journal still records where the stream left off.
            if stream.segments.is_empty() && cursor.offsets.produced > stream.produced {
                stream.produced = cursor.offsets.produced;
                stream.acked = cursor.offsets.acked.min(stream.produced);
                stream.sent = stream.acked;
            }
            stream.received = stream.received.max(stream.produced);
        }
        let mut used = 0u64;
        let mut any_truncated = false;
        for ((_, kind), stream) in inner.streams.iter_mut() {
            stream.received = stream.received.max(stream.produced);
            if matches!(kind, LogStream::Stdout | LogStream::Stderr) {
                used = used.saturating_add(stream.produced);
                any_truncated |= stream.truncated;
            }
        }
        inner.remaining = max_log_bytes.saturating_sub(used);
        inner.noticed = any_truncated || inner.remaining == 0 && max_log_bytes > 0;
        inner.closed = false;
        drop(inner);
        Arc::new(Self {
            attempt: loaded.attempt.clone(),
            dir: loaded.dir.clone(),
            segment_bytes: loaded.segment_bytes,
            max_log_bytes,
            coalesce_window: loaded.coalesce_window,
            coalesce_bytes: loaded.coalesce_bytes,
            inner: Mutex::new(std::mem::replace(
                &mut *loaded.lock(),
                Inner {
                    streams: BTreeMap::new(),
                    remaining: 0,
                    noticed: true,
                    closed: true,
                    turn: None,
                },
            )),
            wake: loaded.wake.clone(),
        })
    }

    /// Bytes already spooled for `(step, stream)`. Used to resume tailing a
    /// shim's raw stream file from the exact byte offset without gaps or
    /// duplicates.
    pub(crate) fn stream_produced(&self, step: &str, stream: LogStream) -> u64 {
        self.lock()
            .streams
            .get(&(step.to_string(), stream))
            .map_or(0, |s| s.produced)
    }

    /// Remaining captured-output budget for this attempt.
    pub(crate) fn remaining_allowance(&self) -> u64 {
        self.lock().remaining
    }

    /// Record received-byte progress reported by an external shim (including
    /// bytes discarded after truncation) so silence detection stays accurate.
    pub(crate) fn note_external_received(&self, step: &str, stream: LogStream, received: u64) {
        let mut inner = self.lock();
        let entry = inner.streams.entry((step.to_string(), stream)).or_default();
        if received > entry.received {
            entry.received = received;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn segment_path(&self, key: &StreamKey, start: u64) -> PathBuf {
        self.dir
            .join(format!("{}.{}.{start:020}.log", key.0, stream_name(key.1)))
    }

    /// Append to one stream's spool. Returns `false` when the write failed.
    fn write(&self, key: &StreamKey, stream: &mut Stream, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let room = match stream.segments.back() {
                Some(last) if stream.writer.is_some() && last.len < self.segment_bytes => {
                    self.segment_bytes - last.len
                }
                _ => {
                    let path = self.segment_path(key, stream.produced);
                    let file = OpenOptions::new().create(true).append(true).open(&path);
                    let Ok(file) = file else {
                        return false;
                    };
                    stream.writer = Some(file);
                    stream.segments.push_back(Segment {
                        start: stream.produced,
                        len: 0,
                        path,
                    });
                    self.segment_bytes
                }
            };
            let take = data.len().min(usize::try_from(room).unwrap_or(usize::MAX));
            let (now, rest) = data.split_at(take);
            let written = stream
                .writer
                .as_mut()
                .is_some_and(|file| file.write_all(now).is_ok());
            if !written {
                return false;
            }
            if let Some(last) = stream.segments.back_mut() {
                last.len += take as u64;
            }
            stream.produced += take as u64;
            data = rest;
        }
        true
    }

    /// Append captured output of a step. Bytes beyond the attempt's
    /// allowance are discarded; the first time that happens a `System` line
    /// saying so is written for that step and the stream is marked
    /// truncated. The caller keeps reading its pipe either way.
    pub(crate) fn append(&self, step: &str, stream: LogStream, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut inner = self.lock();
        if inner.closed {
            return;
        }
        let key = (step.to_string(), stream);
        let take = data
            .len()
            .min(usize::try_from(inner.remaining).unwrap_or(usize::MAX));
        let mut entry = inner.streams.remove(&key).unwrap_or_default();
        let prev_unsent = entry.produced.saturating_sub(entry.sent);
        if stream != LogStream::System {
            entry.received = entry.received.saturating_add(data.len() as u64);
        }
        let mut failed = false;
        if take > 0 && !entry.truncated {
            failed = !self.write(&key, &mut entry, &data[..take]);
            inner.remaining -= take as u64;
        }
        let over = take < data.len() || failed;
        if over {
            entry.truncated = true;
        }
        let new_unsent = entry.produced.saturating_sub(entry.sent);
        if new_unsent > 0 && entry.first_unsent_at.is_none() {
            entry.first_unsent_at = Some(Instant::now());
        }
        let should_wake = self.coalesce_window.is_zero()
            || stream == LogStream::System
            || over
            || (prev_unsent == 0 && new_unsent > 0)
            || (prev_unsent < self.coalesce_bytes && new_unsent >= self.coalesce_bytes);
        inner.streams.insert(key, entry);
        if over && !inner.noticed {
            inner.noticed = true;
            let notice = if failed {
                "[builderella] log capture stopped: the log spool could not be written\n"
                    .to_string()
            } else {
                format!(
                    "[builderella] log truncated at {} bytes: the attempt reached its log allowance and further output is discarded\n",
                    self.max_log_bytes
                )
            };
            self.write_system(&mut inner, step, notice.as_bytes());
        }
        drop(inner);
        if should_wake {
            self.wake.notify_one();
        }
    }

    fn write_system(&self, inner: &mut Inner, step: &str, data: &[u8]) {
        let key = (step.to_string(), LogStream::System);
        let mut entry = inner.streams.remove(&key).unwrap_or_default();
        let _ = self.write(&key, &mut entry, data);
        inner.streams.insert(key, entry);
    }

    /// Append a line written by the worker itself. It does not count
    /// against the allowance. A newline is added.
    pub(crate) fn system(&self, step: &str, line: &str) {
        let mut inner = self.lock();
        if inner.closed {
            return;
        }
        let mut text = String::with_capacity(line.len() + 1);
        text.push_str(line);
        text.push('\n');
        self.write_system(&mut inner, step, text.as_bytes());
        drop(inner);
        self.wake.notify_one();
    }

    /// Was captured output discarded because the allowance was reached?
    pub(crate) fn truncated(&self) -> bool {
        self.lock().streams.values().any(|stream| stream.truncated)
    }

    /// Total stdout and stderr bytes received from `step` so far (including any
    /// bytes discarded after log truncation, and excluding `[builderella]` system notes).
    pub(crate) fn step_output_bytes(&self, step: &str) -> u64 {
        let inner = self.lock();
        let mut total = 0u64;
        for ((name, kind), stream) in &inner.streams {
            if name == step && matches!(kind, LogStream::Stdout | LogStream::Stderr) {
                total = total.saturating_add(stream.received);
            }
        }
        total
    }

    /// Stop accepting output and close the segment files.
    pub(crate) fn close(&self) {
        let mut inner = self.lock();
        inner.closed = true;
        for stream in inner.streams.values_mut() {
            stream.writer = None;
            stream.reader = None;
        }
        drop(inner);
        self.wake.notify_one();
    }

    /// Forget what was sent: the next connection resends from the
    /// acknowledged offsets.
    fn reset_sent(&self) {
        for stream in self.lock().streams.values_mut() {
            stream.sent = stream.acked;
            stream.unavailable = false;
            stream.truncation_sent = false;
            stream.in_flight_since = None;
            stream.first_unsent_at = None;
            stream.last_rewind = None;
        }
    }

    /// Rewind any stream whose unacknowledged bytes have sat in flight for at
    /// least `timeout` without acknowledgement progress.
    fn requeue_stalled(&self, now: UnixMillis, timeout: Duration) -> bool {
        let mut inner = self.lock();
        let mut requeued = false;
        for ((step, stream_kind), stream) in &mut inner.streams {
            if stream.unavailable || stream.acked >= stream.produced {
                stream.in_flight_since = None;
                continue;
            }
            if stream.sent <= stream.acked {
                continue;
            }
            match stream.in_flight_since {
                Some(since) if now.since(since) >= timeout => {
                    tracing::warn!(
                        attempt = %self.attempt.attempt_id,
                        step,
                        stream = ?stream_kind,
                        acked = stream.acked,
                        sent = stream.sent,
                        produced = stream.produced,
                        "resending unacknowledged log tail after acknowledgement timeout"
                    );
                    stream.sent = stream.acked;
                    stream.truncation_sent = false;
                    stream.in_flight_since = None;
                    stream.first_unsent_at = None;
                    stream.last_rewind = Some((stream.acked, now));
                    requeued = true;
                }
                None => {
                    stream.in_flight_since = Some(now);
                }
                Some(_) => {}
            }
        }
        requeued
    }

    pub(crate) fn awaiting_delivery(&self) -> bool {
        self.lock()
            .streams
            .values()
            .any(|s| !s.unavailable && (s.acked < s.produced || s.has_unsent()))
    }

    fn outstanding(&self) -> u64 {
        self.lock()
            .streams
            .values()
            .map(|stream| stream.sent.saturating_sub(stream.acked))
            .sum()
    }

    fn read_at(stream: &mut Stream, offset: u64, max: usize) -> Option<Vec<u8>> {
        let segment = stream
            .segments
            .iter()
            .find(|segment| segment.start <= offset && offset < segment.start + segment.len)?;
        let seg_start = segment.start;
        let within = offset - seg_start;
        let len = max.min(usize::try_from(segment.len - within).unwrap_or(usize::MAX));
        let path = segment.path.clone();

        let reuse = stream
            .reader
            .as_ref()
            .is_some_and(|(start, _)| *start == seg_start);
        if !reuse {
            let file = File::open(&path).ok()?;
            stream.reader = Some((seg_start, file));
        }
        let (_, file) = stream.reader.as_mut()?;
        file.seek(SeekFrom::Start(within)).ok()?;
        let mut data = vec![0u8; len];
        file.read_exact(&mut data).ok()?;
        Some(data)
    }

    /// Collect streams in this attempt that are ready to send and need their
    /// produced/truncated state committed to the journal before reading chunks.
    fn collect_pending_journal(
        &self,
        force_flush: bool,
        now_mono: Instant,
        out: &mut Vec<(AttemptId, StreamKey, Option<u64>, bool)>,
    ) {
        let inner = self.lock();
        let closed = inner.closed;
        for (key, stream) in &inner.streams {
            if !stream.is_ready_to_send(
                key.1,
                closed,
                force_flush,
                self.coalesce_bytes,
                self.coalesce_window,
                now_mono,
            ) {
                continue;
            }
            let need_produced =
                (stream.journal_produced < stream.produced).then_some(stream.produced);
            let need_truncated = stream.truncated && !stream.journal_truncated;
            if need_produced.is_some() || need_truncated {
                out.push((
                    self.attempt.attempt_id.clone(),
                    key.clone(),
                    need_produced,
                    need_truncated,
                ));
            }
        }
    }

    fn next_coalesce_delay(&self, force_flush: bool, now_mono: Instant) -> Option<Duration> {
        let inner = self.lock();
        let closed = inner.closed;
        let mut earliest: Option<Duration> = None;
        for (key, stream) in &inner.streams {
            if let Some(rem) = stream.coalesce_remaining(
                key.1,
                closed,
                force_flush,
                self.coalesce_bytes,
                self.coalesce_window,
                now_mono,
            ) {
                earliest = Some(match earliest {
                    Some(cur) => cur.min(rem),
                    None => rem,
                });
            }
        }
        earliest
    }

    fn apply_journaled(&self, key: &StreamKey, produced: Option<u64>, truncated: bool) {
        let mut inner = self.lock();
        if let Some(stream) = inner.streams.get_mut(key) {
            if let Some(p) = produced {
                stream.journal_produced = stream.journal_produced.max(p);
            }
            if truncated {
                stream.journal_truncated = true;
            }
        }
    }

    /// Read the next chunk from an already-journaled stream without touching SQLite.
    fn next_chunk_prepared(
        &self,
        max: usize,
        now: UnixMillis,
        now_mono: Instant,
        force_flush: bool,
    ) -> Option<(LogChunk, u64)> {
        let id = &self.attempt.attempt_id;
        let (key, offset, data, last) = {
            let mut inner = self.lock();
            let closed = inner.closed;
            let key = {
                let turn = inner.turn.as_ref();
                let later = inner.streams.iter().filter(|(key, stream)| {
                    turn.is_some_and(|turn| *key > turn)
                        && stream.is_ready_to_send(
                            key.1,
                            closed,
                            force_flush,
                            self.coalesce_bytes,
                            self.coalesce_window,
                            now_mono,
                        )
                });
                let wrapped = inner.streams.iter().filter(|(key, stream)| {
                    stream.is_ready_to_send(
                        key.1,
                        closed,
                        force_flush,
                        self.coalesce_bytes,
                        self.coalesce_window,
                        now_mono,
                    )
                });
                later.chain(wrapped).next().map(|(key, _)| key.clone())?
            };
            inner.turn = Some(key.clone());
            let stream = inner.streams.get_mut(&key)?;
            let readable_end = stream.journal_produced.min(stream.produced);
            let offset = stream.sent;
            let data = if offset < readable_end {
                let avail = usize::try_from(readable_end - offset).unwrap_or(usize::MAX);
                let want = max.min(avail);
                match Self::read_at(stream, offset, want) {
                    Some(data) => data,
                    None => {
                        tracing::warn!(attempt = %id, step = %key.0, offset, "log spool segment is unreadable");
                        stream.unavailable = true;
                        drop(inner);
                        self.wake.notify_one();
                        return None;
                    }
                }
            } else if stream.truncated && !stream.truncation_sent && stream.journal_truncated {
                Vec::new()
            } else {
                return None;
            };
            let len = data.len() as u64;
            stream.sent += len;
            if stream.sent >= stream.produced {
                stream.first_unsent_at = None;
            }
            let last = stream.truncated && stream.sent == stream.produced;
            if last {
                stream.truncation_sent = true;
            }
            if stream.sent > stream.acked && stream.in_flight_since.is_none() {
                stream.in_flight_since = Some(now);
            }
            (key, offset, data, last)
        };

        let len = data.len() as u64;
        let chunk = LogChunk {
            attempt: self.attempt.clone(),
            step: key.0,
            stream: key.1,
            offset,
            data_b64: b64::encode(&data),
            truncated: last,
        };
        Some((chunk, len))
    }

    /// Inspect an ack in memory: handle rewind-on-gap immediately, or return
    /// `(through, need_produced)` when the journal needs advancing.
    fn prepare_ack(
        &self,
        step: &str,
        stream: LogStream,
        through: u64,
        now: UnixMillis,
        stall_timeout: Duration,
    ) -> Option<(u64, Option<u64>)> {
        let id = &self.attempt.attempt_id;
        let key = (step.to_string(), stream);
        let mut inner = self.lock();
        let entry = inner.streams.get_mut(&key)?;
        let through = through.min(entry.produced);
        if through <= entry.acked {
            if entry.sent > entry.acked {
                let recently_rewound = entry.last_rewind.is_some_and(|(at_acked, at_time)| {
                    at_acked == entry.acked && now.since(at_time) < stall_timeout
                });
                if !recently_rewound {
                    tracing::warn!(
                        attempt = %id,
                        step,
                        ?stream,
                        acked = entry.acked,
                        sent = entry.sent,
                        through,
                        "rewinding log stream after gap acknowledgement"
                    );
                    entry.sent = entry.acked;
                    entry.truncation_sent = false;
                    entry.in_flight_since = None;
                    entry.first_unsent_at = None;
                    entry.last_rewind = Some((entry.acked, now));
                }
            }
            return None;
        }
        let need_produced = (entry.journal_produced < through).then_some(entry.produced);
        Some((through, need_produced))
    }

    fn apply_ack(
        &self,
        step: &str,
        stream: LogStream,
        through: u64,
        need_produced: Option<u64>,
        now: UnixMillis,
    ) {
        let key = (step.to_string(), stream);
        let mut to_remove = Vec::new();
        {
            let mut inner = self.lock();
            let closed = inner.closed;
            let Some(entry) = inner.streams.get_mut(&key) else {
                return;
            };
            if let Some(produced) = need_produced {
                entry.journal_produced = entry.journal_produced.max(produced);
            }
            entry.acked = entry.acked.max(through);
            entry.sent = entry.sent.max(entry.acked);
            entry.last_rewind = None;
            entry.in_flight_since = (entry.sent > entry.acked).then_some(now);
            while let Some(first) = entry.segments.front() {
                let end = first.start + first.len;
                let active = entry.segments.len() == 1 && entry.writer.is_some() && !closed;
                if end > entry.acked || active {
                    break;
                }
                if entry
                    .reader
                    .as_ref()
                    .is_some_and(|(start, _)| *start == first.start)
                {
                    entry.reader = None;
                }
                if let Some(seg) = entry.segments.pop_front() {
                    to_remove.push(seg.path);
                }
            }
        }
        for path in to_remove {
            let _ = fs::remove_file(&path);
        }
    }

    /// The next chunk to send, at most `max` bytes, from the stream after
    /// the one served last (in key order, wrapping) that has unsent bytes
    /// or an unsent truncation mark. The journal learns of the bytes
    /// first. Returns the chunk and the number of bytes it carries.
    fn next_chunk(
        &self,
        journal: &Journal,
        max: usize,
        now: UnixMillis,
        now_mono: Instant,
        force_flush: bool,
    ) -> Option<(LogChunk, u64)> {
        let id = &self.attempt.attempt_id;
        // Phase 1: select the next stream and check whether the journal needs updating.
        let (key, need_produced, need_truncated) = {
            let mut inner = self.lock();
            let closed = inner.closed;
            let key = {
                let turn = inner.turn.as_ref();
                let later = inner.streams.iter().filter(|(key, stream)| {
                    turn.is_some_and(|turn| *key > turn)
                        && stream.is_ready_to_send(
                            key.1,
                            closed,
                            force_flush,
                            self.coalesce_bytes,
                            self.coalesce_window,
                            now_mono,
                        )
                });
                let wrapped = inner.streams.iter().filter(|(key, stream)| {
                    stream.is_ready_to_send(
                        key.1,
                        closed,
                        force_flush,
                        self.coalesce_bytes,
                        self.coalesce_window,
                        now_mono,
                    )
                });
                later.chain(wrapped).next().map(|(key, _)| key.clone())?
            };
            inner.turn = Some(key.clone());
            let stream = inner.streams.get(&key)?;
            let need_produced =
                (stream.journal_produced < stream.produced).then_some(stream.produced);
            let need_truncated = stream.truncated && !stream.journal_truncated;
            (key, need_produced, need_truncated)
        };

        // Phase 2: commit journal updates WITHOUT holding `self.inner` so child
        // process pipe pumps (`append`) are never stalled by SQLite fsyncs.
        if need_produced.is_some() || need_truncated {
            let res = journal.with_transaction(|tx| {
                if let Some(produced) = need_produced {
                    tx.record_log_produced(id, &key.0, key.1, produced)?;
                }
                if need_truncated {
                    tx.mark_log_truncated(id, &key.0, key.1)?;
                }
                Ok(())
            });
            match res {
                Ok(()) => {
                    let mut inner = self.lock();
                    if let Some(stream) = inner.streams.get_mut(&key) {
                        if let Some(produced) = need_produced {
                            stream.journal_produced = stream.journal_produced.max(produced);
                        }
                        if need_truncated {
                            stream.journal_truncated = true;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(attempt = %id, %error, "could not journal a log offset");
                    let mut inner = self.lock();
                    if let Some(stream) = inner.streams.get_mut(&key) {
                        stream.unavailable = true;
                    }
                    drop(inner);
                    self.wake.notify_one();
                    return None;
                }
            }
        }

        // Phase 3: read chunk bytes under the lock (using the cached segment fd),
        // then base64-encode outside the lock.
        let (offset, data, last) = {
            let mut inner = self.lock();
            let stream = inner.streams.get_mut(&key)?;
            if !stream.has_unsent() {
                return None;
            }
            let readable_end = stream.journal_produced.min(stream.produced);
            let offset = stream.sent;
            let data = if offset < readable_end {
                let avail = usize::try_from(readable_end - offset).unwrap_or(usize::MAX);
                let want = max.min(avail);
                match Self::read_at(stream, offset, want) {
                    Some(data) => data,
                    None => {
                        tracing::warn!(attempt = %id, step = %key.0, offset, "log spool segment is unreadable");
                        stream.unavailable = true;
                        drop(inner);
                        self.wake.notify_one();
                        return None;
                    }
                }
            } else {
                Vec::new()
            };
            let len = data.len() as u64;
            stream.sent += len;
            if stream.sent >= stream.produced {
                stream.first_unsent_at = None;
            }
            let last = stream.truncated && stream.sent == stream.produced;
            if last {
                stream.truncation_sent = true;
            }
            if stream.sent > stream.acked && stream.in_flight_since.is_none() {
                stream.in_flight_since = Some(now);
            }
            (offset, data, last)
        };

        let len = data.len() as u64;
        let chunk = LogChunk {
            attempt: self.attempt.clone(),
            step: key.0,
            stream: key.1,
            offset,
            data_b64: b64::encode(&data),
            truncated: last,
        };
        Some((chunk, len))
    }

    /// Record an acknowledgement and delete the segments it covers.
    ///
    /// When the controller replies with `through <= acked` while bytes are in
    /// flight (`sent > acked`), the controller is reporting a log gap at
    /// `through` (or a duplicate). Rewind `sent` to `acked` (coalesced per
    /// `stall_timeout` so a burst of pipelined chunks triggers one rewind) so
    /// the missing bytes are resent on the same connection.
    fn ack(
        &self,
        journal: &Journal,
        step: &str,
        stream: LogStream,
        through: u64,
        now: UnixMillis,
        stall_timeout: Duration,
    ) {
        let id = &self.attempt.attempt_id;
        let key = (step.to_string(), stream);
        let (through, need_produced) = {
            let mut inner = self.lock();
            let Some(entry) = inner.streams.get_mut(&key) else {
                return;
            };
            let through = through.min(entry.produced);
            if through <= entry.acked {
                if entry.sent > entry.acked {
                    let recently_rewound = entry.last_rewind.is_some_and(|(at_acked, at_time)| {
                        at_acked == entry.acked && now.since(at_time) < stall_timeout
                    });
                    if !recently_rewound {
                        tracing::warn!(
                            attempt = %id,
                            step,
                            ?stream,
                            acked = entry.acked,
                            sent = entry.sent,
                            through,
                            "rewinding log stream after gap acknowledgement"
                        );
                        entry.sent = entry.acked;
                        entry.truncation_sent = false;
                        entry.in_flight_since = None;
                        entry.first_unsent_at = None;
                        entry.last_rewind = Some((entry.acked, now));
                    }
                }
                return;
            }
            let need_produced = (entry.journal_produced < through).then_some(entry.produced);
            (through, need_produced)
        };

        let res = journal.with_transaction(|tx| {
            if let Some(produced) = need_produced {
                tx.record_log_produced(id, step, stream, produced)?;
            }
            tx.ack_log(id, step, stream, through)?;
            Ok(())
        });
        if let Err(error) = res {
            tracing::warn!(attempt = %id, %error, "could not journal a log acknowledgement");
            return;
        }
        let mut to_remove = Vec::new();
        {
            let mut inner = self.lock();
            let closed = inner.closed;
            let Some(entry) = inner.streams.get_mut(&key) else {
                return;
            };
            if let Some(produced) = need_produced {
                entry.journal_produced = entry.journal_produced.max(produced);
            }
            entry.acked = entry.acked.max(through);
            entry.sent = entry.sent.max(entry.acked);
            entry.last_rewind = None;
            entry.in_flight_since = (entry.sent > entry.acked).then_some(now);
            while let Some(first) = entry.segments.front() {
                let end = first.start + first.len;
                let active = entry.segments.len() == 1 && entry.writer.is_some() && !closed;
                if end > entry.acked || active {
                    break;
                }
                if entry
                    .reader
                    .as_ref()
                    .is_some_and(|(start, _)| *start == first.start)
                {
                    entry.reader = None;
                }
                if let Some(seg) = entry.segments.pop_front() {
                    to_remove.push(seg.path);
                }
            }
        }
        for path in to_remove {
            let _ = fs::remove_file(&path);
        }
    }

    /// Delete the spool directory.
    fn remove(&self) {
        self.close();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Every attempt's spool, and the send window of the current connection.
pub(crate) struct LogHub {
    root: PathBuf,
    segment_bytes: u64,
    coalesce_window: Duration,
    coalesce_bytes: u64,
    attempts: Mutex<BTreeMap<AttemptId, Arc<AttemptLogs>>>,
    /// The attempt whose turn it is next, so attempts take turns.
    turn: Mutex<usize>,
    wake: Arc<Notify>,
}

impl LogHub {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(root: PathBuf, segment_bytes: u64, wake: Arc<Notify>) -> Self {
        Self::new_with_coalescing(
            root,
            segment_bytes,
            Duration::ZERO,
            LOG_CHUNK_BYTES as u64,
            wake,
        )
    }

    pub(crate) fn new_with_coalescing(
        root: PathBuf,
        segment_bytes: u64,
        coalesce_window: Duration,
        coalesce_bytes: u64,
        wake: Arc<Notify>,
    ) -> Self {
        Self {
            root,
            segment_bytes,
            coalesce_window,
            coalesce_bytes: coalesce_bytes.max(1),
            attempts: Mutex::new(BTreeMap::new()),
            turn: Mutex::new(0),
            wake,
        }
    }

    fn attempts(&self) -> MutexGuard<'_, BTreeMap<AttemptId, Arc<AttemptLogs>>> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn dir(&self, attempt: &AttemptId) -> PathBuf {
        self.root.join(attempt.as_str())
    }

    /// Start the spool of an attempt that is about to run.
    pub(crate) fn create(
        &self,
        attempt: &AttemptRef,
        max_log_bytes: u64,
    ) -> std::io::Result<Arc<AttemptLogs>> {
        let logs = AttemptLogs::create(
            attempt.clone(),
            self.dir(&attempt.attempt_id),
            max_log_bytes,
            self.segment_bytes,
            self.coalesce_window,
            self.coalesce_bytes,
            self.wake.clone(),
        )?;
        self.attempts()
            .insert(attempt.attempt_id.clone(), logs.clone());
        Ok(logs)
    }

    pub(crate) fn attempt_dir(&self, attempt: &AttemptId) -> PathBuf {
        self.dir(attempt)
    }

    /// The spool of a resumed attempt, loaded in live mode so surviving shims
    /// can continue appending captured output.
    pub(crate) fn open_live(
        &self,
        attempt: &AttemptRef,
        journal: &Journal,
        max_log_bytes: u64,
    ) -> Arc<AttemptLogs> {
        let mut attempts = self.attempts();
        if let Some(logs) = attempts.get(&attempt.attempt_id) {
            return logs.clone();
        }
        let dir = self.dir(&attempt.attempt_id);
        let _ = fs::create_dir_all(&dir);
        let logs = AttemptLogs::load_live(
            attempt.clone(),
            dir,
            journal,
            max_log_bytes,
            self.segment_bytes,
            self.coalesce_window,
            self.coalesce_bytes,
            self.wake.clone(),
        );
        attempts.insert(attempt.attempt_id.clone(), logs.clone());
        logs
    }

    /// The spool of an attempt, loading what an earlier worker process
    /// left on disk if this process has not seen it yet.
    pub(crate) fn open(&self, attempt: &AttemptRef, journal: &Journal) -> Arc<AttemptLogs> {
        let mut attempts = self.attempts();
        if let Some(logs) = attempts.get(&attempt.attempt_id) {
            return logs.clone();
        }
        let dir = self.dir(&attempt.attempt_id);
        let _ = fs::create_dir_all(&dir);
        let logs = AttemptLogs::load(
            attempt.clone(),
            dir,
            journal,
            self.segment_bytes,
            self.coalesce_window,
            self.coalesce_bytes,
            self.wake.clone(),
        );
        attempts.insert(attempt.attempt_id.clone(), logs.clone());
        logs
    }

    pub(crate) fn get(&self, attempt: &AttemptId) -> Option<Arc<AttemptLogs>> {
        self.attempts().get(attempt).cloned()
    }

    /// The controller disowned this locally released attempt. Preserve its
    /// files and offsets without counting them in the transport window.
    pub(crate) fn retire(&self, attempt: &AttemptId) {
        self.attempts().remove(attempt);
        self.wake.notify_one();
    }

    /// Drop an attempt's spool, files included.
    pub(crate) fn remove(&self, attempt: &AttemptId) {
        let logs = self.attempts().remove(attempt);
        match logs {
            Some(logs) => logs.remove(),
            None => {
                let _ = fs::remove_dir_all(self.dir(attempt));
            }
        }
    }

    /// Remove spool directories that belong to no attempt in `known`.
    pub(crate) fn remove_orphans(&self, known: &dyn Fn(&str) -> bool) {
        for entry in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if !name.to_str().is_some_and(known) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Whether any attempt currently has an active spool handle.
    pub(crate) fn has_any(&self) -> bool {
        !self.attempts().is_empty()
    }

    /// A new connection starts: everything unacknowledged is sent again.
    pub(crate) fn reset_sent(&self) {
        for logs in self.attempts().values() {
            logs.reset_sent();
        }
    }

    /// Rewind any stream whose unacknowledged bytes have stalled past `timeout`
    /// and wake the writer when anything was requeued.
    pub(crate) fn requeue_stalled(&self, now: UnixMillis, timeout: Duration) -> bool {
        let attempts: Vec<Arc<AttemptLogs>> = self.attempts().values().cloned().collect();
        let mut requeued = false;
        for logs in attempts {
            if logs.requeue_stalled(now, timeout) {
                requeued = true;
            }
        }
        if requeued {
            self.wake.notify_one();
        }
        requeued
    }

    /// The next log chunks for the connection, at most `limit`, keeping the
    /// bytes sent and not yet acknowledged at or below `window`. Attempts
    /// take turns, and within an attempt its streams do.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn next_chunks(
        &self,
        journal: &Journal,
        window: u64,
        limit: usize,
        now: UnixMillis,
    ) -> Vec<LogChunk> {
        let empty = HashSet::new();
        self.next_chunks_with_coalescing(journal, window, limit, now, Instant::now(), &empty)
            .0
    }

    /// Like [`Self::next_chunks`], applying per-stream burst coalescing unless
    /// an attempt is in `force_flush`. Returns the ready chunks plus an
    /// optional delay until the earliest buffered stream's coalesce window
    /// expires (when the in-flight window still has room).
    pub(crate) fn next_chunks_with_coalescing(
        &self,
        journal: &Journal,
        window: u64,
        limit: usize,
        now: UnixMillis,
        now_mono: Instant,
        force_flush: &HashSet<AttemptId>,
    ) -> (Vec<LogChunk>, Option<Duration>) {
        let attempts: Vec<Arc<AttemptLogs>> = self.attempts().values().cloned().collect();
        if attempts.is_empty() {
            return (Vec::new(), None);
        }
        let mut outstanding: u64 = attempts.iter().map(|logs| logs.outstanding()).sum();
        if outstanding >= window {
            return (Vec::new(), None);
        }
        // Batch all pending produced/truncated journal updates across ready
        // streams into a single durable commit before reading chunks.
        let mut pending_journal = Vec::new();
        for logs in &attempts {
            let flush = force_flush.contains(&logs.attempt.attempt_id);
            logs.collect_pending_journal(flush, now_mono, &mut pending_journal);
        }
        let mut batch_ok = true;
        if !pending_journal.is_empty() {
            let res = journal.with_transaction(|tx| {
                let produced_entries: Vec<(&AttemptId, &str, LogStream, u64)> = pending_journal
                    .iter()
                    .filter_map(|(id, key, prod, _)| prod.map(|p| (id, key.0.as_str(), key.1, p)))
                    .collect();
                if !produced_entries.is_empty() {
                    tx.record_log_produced_batch(&produced_entries)?;
                }
                for (id, key, _, trunc) in &pending_journal {
                    if *trunc {
                        tx.mark_log_truncated(id, &key.0, key.1)?;
                    }
                }
                Ok(())
            });
            match res {
                Ok(()) => {
                    for (id, key, prod, trunc) in &pending_journal {
                        if let Some(logs) = attempts.iter().find(|l| l.attempt.attempt_id == *id) {
                            logs.apply_journaled(key, *prod, *trunc);
                        }
                    }
                }
                Err(_) => {
                    // Fall back to per-stream journaling so a fault on one
                    // attempt does not block healthy sibling attempts.
                    batch_ok = false;
                }
            }
        }
        let mut turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let mut chunks = Vec::new();
        let mut idle = 0usize;
        while chunks.len() < limit && idle < attempts.len() && outstanding < window {
            let room = window - outstanding;
            let max = LOG_CHUNK_BYTES.min(usize::try_from(room).unwrap_or(usize::MAX));
            let logs = &attempts[*turn % attempts.len()];
            *turn = (*turn % attempts.len()) + 1;
            let flush = force_flush.contains(&logs.attempt.attempt_id);
            let next = if batch_ok {
                logs.next_chunk_prepared(max, now, now_mono, flush)
            } else {
                logs.next_chunk(journal, max, now, now_mono, flush)
            };
            match next {
                Some((chunk, len)) => {
                    outstanding = outstanding.saturating_add(len);
                    chunks.push(chunk);
                    idle = 0;
                }
                None => idle += 1,
            }
        }
        let next_delay = if outstanding < window {
            let mut earliest: Option<Duration> = None;
            for logs in &attempts {
                let flush = force_flush.contains(&logs.attempt.attempt_id);
                if let Some(rem) = logs.next_coalesce_delay(flush, now_mono) {
                    earliest = Some(match earliest {
                        Some(cur) => cur.min(rem),
                        None => rem,
                    });
                }
            }
            earliest
        } else {
            None
        };
        (chunks, next_delay)
    }

    /// The controller confirmed a batch of log offsets. Coalesces duplicate
    /// acks for the same stream and commits all advancing streams in one
    /// journal transaction.
    pub(crate) fn ack_batch(
        &self,
        journal: &Journal,
        acks: &[(AttemptId, String, LogStream, u64)],
        now: UnixMillis,
        stall_timeout: Duration,
    ) {
        if acks.is_empty() {
            return;
        }
        // Coalesce multiple acks for the same `(attempt, step, stream)` keeping
        // the highest `through_offset`, while still passing any non-advancing
        // gap acks through `prepare_ack`.
        let mut coalesced: BTreeMap<(&AttemptId, &str, LogStream), u64> = BTreeMap::new();
        for (attempt, step, stream, through) in acks {
            let entry = coalesced
                .entry((attempt, step.as_str(), *stream))
                .or_insert(*through);
            if *through > *entry {
                *entry = *through;
            }
        }
        struct AckCommit<'a> {
            logs: Arc<AttemptLogs>,
            attempt: &'a AttemptId,
            step: &'a str,
            stream: LogStream,
            through: u64,
            need_produced: Option<u64>,
        }
        let mut to_commit: Vec<AckCommit<'_>> = Vec::new();
        for ((attempt, step, stream), through) in coalesced {
            let Some(logs) = self.get(attempt) else {
                continue;
            };
            if let Some((clamped, need_produced)) =
                logs.prepare_ack(step, stream, through, now, stall_timeout)
            {
                to_commit.push(AckCommit {
                    logs,
                    attempt,
                    step,
                    stream,
                    through: clamped,
                    need_produced,
                });
            }
        }
        if !to_commit.is_empty() {
            let res = journal.with_transaction(|tx| {
                let produced_entries: Vec<(&AttemptId, &str, LogStream, u64)> = to_commit
                    .iter()
                    .filter_map(|c| c.need_produced.map(|p| (c.attempt, c.step, c.stream, p)))
                    .collect();
                if !produced_entries.is_empty() {
                    tx.record_log_produced_batch(&produced_entries)?;
                }
                let ack_entries: Vec<(&AttemptId, &str, LogStream, u64)> = to_commit
                    .iter()
                    .map(|c| (c.attempt, c.step, c.stream, c.through))
                    .collect();
                tx.ack_log_batch(&ack_entries)?;
                Ok(())
            });
            match res {
                Ok(()) => {
                    for c in to_commit {
                        c.logs
                            .apply_ack(c.step, c.stream, c.through, c.need_produced, now);
                    }
                }
                Err(_) => {
                    // Fall back individually so one invalid attempt doesn't
                    // drop acknowledgements for healthy attempts.
                    for c in to_commit {
                        c.logs
                            .ack(journal, c.step, c.stream, c.through, now, stall_timeout);
                    }
                }
            }
        }
        self.wake.notify_one();
    }

    /// The controller confirmed a stream up to `through`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ack(
        &self,
        journal: &Journal,
        attempt: &AttemptId,
        step: &str,
        stream: LogStream,
        through: u64,
        now: UnixMillis,
        stall_timeout: Duration,
    ) {
        if let Some(logs) = self.get(attempt) {
            logs.ack(journal, step, stream, through, now, stall_timeout);
        }
        self.wake.notify_one();
    }
}

/// Looks for a text in a stream of output, across read boundaries.
pub(crate) struct LogWatch {
    needle: Vec<u8>,
    found: Arc<AtomicBool>,
    tail: Vec<u8>,
}

impl LogWatch {
    /// A watch for `needle` that sets `found` on the first match.
    pub(crate) fn new(needle: &str, found: Arc<AtomicBool>) -> Self {
        Self {
            needle: needle.as_bytes().to_vec(),
            found,
            tail: Vec::new(),
        }
    }

    fn scan(&mut self, data: &[u8]) {
        if self.needle.is_empty() {
            self.found.store(true, Ordering::SeqCst);
            return;
        }
        if self.found.load(Ordering::SeqCst) {
            return;
        }
        self.tail.extend_from_slice(data);
        if self
            .tail
            .windows(self.needle.len())
            .any(|window| window == self.needle.as_slice())
        {
            self.found.store(true, Ordering::SeqCst);
            self.tail.clear();
            return;
        }
        let keep = self.needle.len() - 1;
        if self.tail.len() > keep {
            let cut = self.tail.len() - keep;
            self.tail.drain(..cut);
        }
    }
}

struct TailControl {
    detach: AtomicBool,
    /// `None` while the shim is still running; `Some(None)` to drain to current
    /// EOF (shim vanished); `Some(Some(target))` to drain until `offset >= target`.
    finish: Mutex<Option<Option<u64>>>,
    wake: Condvar,
}

/// A thread that reads one pipe or tails one shim log file of a managed process.
pub(crate) struct Pump {
    done: Arc<(Mutex<bool>, Condvar)>,
    tail: Option<Arc<TailControl>>,
}

impl Pump {
    /// Read `reader` until end-of-file into the `(step, stream)` spool of
    /// `logs`, or into nothing when `logs` is `None`. The thread ends when
    /// the last process holding the pipe's write end has exited.
    pub(crate) fn spawn(
        logs: Option<Arc<AttemptLogs>>,
        step: &str,
        stream: LogStream,
        mut reader: Box<dyn Read + Send>,
        mut watch: Option<LogWatch>,
    ) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let signal = done.clone();
        let step = step.to_string();
        let spawned = std::thread::Builder::new()
            .name(format!("bella-log-{step}"))
            .spawn(move || {
                let mut buffer = vec![0u8; PUMP_BUFFER_BYTES];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Some(watch) = watch.as_mut() {
                                watch.scan(&buffer[..n]);
                            }
                            if let Some(logs) = &logs {
                                logs.append(&step, stream, &buffer[..n]);
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let (flag, condvar) = &*signal;
                *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
                condvar.notify_all();
            });
        if spawned.is_err() {
            // Without a thread nothing reads the pipe; the reader was
            // dropped with the closure, which closes it.
            let (flag, _) = &*done;
            *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        }
        Self { done, tail: None }
    }

    /// Tail a shim-written stream file from `start_offset` into `logs`.
    pub(crate) fn tail_file(
        logs: Option<Arc<AttemptLogs>>,
        step: &str,
        stream: LogStream,
        path: PathBuf,
        start_offset: u64,
        mut watch: Option<LogWatch>,
    ) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let control = Arc::new(TailControl {
            detach: AtomicBool::new(false),
            finish: Mutex::new(None),
            wake: Condvar::new(),
        });
        let signal = done.clone();
        let tail = control.clone();
        let step = step.to_string();
        let spawned = std::thread::Builder::new()
            .name(format!("bella-tail-{step}"))
            .spawn(move || {
                let mut file: Option<File> = None;
                let mut offset = start_offset;
                let mut buffer = vec![0u8; PUMP_BUFFER_BYTES];
                let mut last_progress = Instant::now();
                loop {
                    if tail.detach.load(Ordering::Acquire) {
                        break;
                    }
                    if file.is_none()
                        && let Ok(mut opened) = File::open(&path)
                    {
                        if offset > 0 && opened.seek(SeekFrom::Start(offset)).is_err() {
                            offset = 0;
                            let _ = opened.seek(SeekFrom::Start(0));
                        }
                        file = Some(opened);
                    }
                    let mut progressed = false;
                    if let Some(handle) = file.as_mut() {
                        // On Windows/NTFS, reading past the previous EOF after
                        // another process appended works directly on the open
                        // handle once the file grows.
                        loop {
                            match handle.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(n) => {
                                    progressed = true;
                                    last_progress = Instant::now();
                                    offset = offset.saturating_add(n as u64);
                                    if let Some(watch) = watch.as_mut() {
                                        watch.scan(&buffer[..n]);
                                    }
                                    if let Some(logs) = &logs {
                                        logs.append(&step, stream, &buffer[..n]);
                                    }
                                }
                                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                                Err(_) => break,
                            }
                        }
                    }
                    if tail.detach.load(Ordering::Acquire) {
                        break;
                    }
                    let finish_guard = tail.finish.lock().unwrap_or_else(PoisonError::into_inner);
                    match *finish_guard {
                        Some(None) => {
                            // Shim exited without an exact byte target: one
                            // empty read pass means we drained everything.
                            if !progressed {
                                break;
                            }
                        }
                        Some(Some(target)) if offset >= target => break,
                        Some(Some(_)) => {
                            if !progressed {
                                let _ = tail
                                    .wake
                                    .wait_timeout(finish_guard, Duration::from_millis(10))
                                    .unwrap_or_else(PoisonError::into_inner);
                            }
                        }
                        None => {
                            if !progressed {
                                let poll_wait = if last_progress.elapsed() >= Duration::from_secs(1)
                                {
                                    Duration::from_millis(100)
                                } else {
                                    Duration::from_millis(25)
                                };
                                let _ = tail
                                    .wake
                                    .wait_timeout(finish_guard, poll_wait)
                                    .unwrap_or_else(PoisonError::into_inner);
                            }
                        }
                    }
                }
                let (flag, condvar) = &*signal;
                *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
                condvar.notify_all();
            });
        if spawned.is_err() {
            let (flag, _) = &*done;
            *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        }
        Self {
            done,
            tail: Some(control),
        }
    }

    /// Tell a file-tailing pump that the shim has finished writing at
    /// `target_bytes` (or `None` if the shim vanished and current EOF is final).
    pub(crate) fn finish_tail(&self, target_bytes: Option<u64>) {
        if let Some(tail) = &self.tail {
            *tail.finish.lock().unwrap_or_else(PoisonError::into_inner) = Some(target_bytes);
            tail.wake.notify_all();
        }
    }

    /// Stop a file-tailing pump immediately during worker detach without
    /// waiting for the shim to finish.
    pub(crate) fn detach(&self) {
        if let Some(tail) = &self.tail {
            tail.detach.store(true, Ordering::Release);
            tail.wake.notify_all();
        }
    }

    /// Wait until the pipe reached end-of-file, at most until `deadline`.
    /// Returns whether it did.
    pub(crate) fn wait_until(&self, deadline: Instant) -> bool {
        let (flag, condvar) = &*self.done;
        let mut finished = flag.lock().unwrap_or_else(PoisonError::into_inner);
        while !*finished {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = condvar
                .wait_timeout(finished, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            finished = guard;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::protocol::Offer;
    use bella_core::{BootId, Clock, SystemClock};

    fn fixture(max: u64, segment: u64) -> (tempfile::TempDir, Journal, LogHub, Arc<AttemptLogs>) {
        let dir = tempfile::tempdir().unwrap();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let journal = Journal::open_in_memory(clock).unwrap();
        journal.recover(&BootId::derive(b"boot")).unwrap();
        let offer: Offer = crate::core::tests_support::offer("spool");
        journal.hold_offer(&offer).unwrap();
        let hub = LogHub::new(dir.path().to_path_buf(), segment, Arc::new(Notify::new()));
        let logs = hub.create(&offer.attempt, max).unwrap();
        (dir, journal, hub, logs)
    }

    fn decode(text: &str) -> Vec<u8> {
        crate::core::tests_support::b64_decode(text)
    }

    #[test]
    fn chunks_carry_contiguous_offsets_and_acks_trim_segments() {
        let (dir, journal, hub, logs) = fixture(1 << 20, 10);
        let t0 = UnixMillis(1_000_000);
        let stall = Duration::from_secs(15);
        logs.append("build", LogStream::Stdout, b"0123456789abcdefghij-tail");
        let attempt_dir = dir.path().join(logs.attempt.attempt_id.as_str());
        assert_eq!(fs::read_dir(&attempt_dir).unwrap().count(), 3);

        let chunks = hub.next_chunks(&journal, 1 << 20, 16, t0);
        let mut joined = Vec::new();
        let mut expected_offset = 0;
        for chunk in &chunks {
            assert_eq!(chunk.offset, expected_offset);
            let data = decode(&chunk.data_b64);
            expected_offset += data.len() as u64;
            joined.extend(data);
        }
        assert_eq!(joined, b"0123456789abcdefghij-tail");
        assert!(hub.next_chunks(&journal, 1 << 20, 16, t0).is_empty());

        hub.ack(
            &journal,
            &logs.attempt.attempt_id,
            "build",
            LogStream::Stdout,
            20,
            t0,
            stall,
        );
        assert_eq!(fs::read_dir(&attempt_dir).unwrap().count(), 1);
        let offsets = journal
            .log_offsets(&logs.attempt.attempt_id, "build", LogStream::Stdout)
            .unwrap();
        assert_eq!((offsets.produced, offsets.acked), (25, 20));

        // A new connection resends only what was not acknowledged.
        hub.reset_sent();
        let again = hub.next_chunks(&journal, 1 << 20, 16, t0);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].offset, 20);
        assert_eq!(decode(&again[0].data_b64), b"-tail");
    }

    #[test]
    fn the_window_bounds_unacknowledged_bytes() {
        let (_dir, journal, hub, logs) = fixture(1 << 20, 1 << 20);
        let t0 = UnixMillis(1_000_000);
        let stall = Duration::from_secs(15);
        logs.append("build", LogStream::Stdout, &[b'x'; 100]);
        let first = hub.next_chunks(&journal, 40, 16, t0);
        let sent: usize = first.iter().map(|c| decode(&c.data_b64).len()).sum();
        assert_eq!(sent, 40);
        assert!(hub.next_chunks(&journal, 40, 16, t0).is_empty());
        hub.ack(
            &journal,
            &logs.attempt.attempt_id,
            "build",
            LogStream::Stdout,
            40,
            t0,
            stall,
        );
        let second = hub.next_chunks(&journal, 40, 16, t0);
        assert_eq!(second[0].offset, 40);
    }

    #[test]
    fn the_allowance_truncates_with_a_system_notice() {
        let (_dir, journal, hub, logs) = fixture(8, 1 << 20);
        let t0 = UnixMillis(1_000_000);
        logs.append("build", LogStream::Stdout, b"12345");
        logs.append("build", LogStream::Stderr, b"abcdef");
        logs.append("build", LogStream::Stdout, b"dropped");
        assert!(logs.truncated());
        let chunks = hub.next_chunks(&journal, 1 << 20, 16, t0);
        let text = |stream: LogStream| -> Vec<u8> {
            chunks
                .iter()
                .filter(|c| c.stream == stream)
                .flat_map(|c| decode(&c.data_b64))
                .collect()
        };
        assert_eq!(text(LogStream::Stdout), b"12345");
        assert_eq!(text(LogStream::Stderr), b"abc");
        let notice = String::from_utf8(text(LogStream::System)).unwrap();
        assert!(notice.contains("log truncated at 8 bytes"), "{notice}");
        assert!(
            chunks
                .iter()
                .any(|c| c.stream == LogStream::Stderr && c.truncated)
        );
        assert!(
            chunks
                .iter()
                .any(|c| c.stream == LogStream::Stdout && c.truncated)
        );
        let offsets = journal
            .log_offsets(&logs.attempt.attempt_id, "build", LogStream::Stderr)
            .unwrap();
        assert!(offsets.truncated);
    }

    #[test]
    fn a_spool_is_rebuilt_from_disk_and_the_journal() {
        let (dir, journal, hub, logs) = fixture(1 << 20, 8);
        let t0 = UnixMillis(1_000_000);
        let stall = Duration::from_secs(15);
        logs.append("build", LogStream::Stdout, b"0123456789abcdef-rest");
        hub.next_chunks(&journal, 1 << 20, 16, t0);
        hub.ack(
            &journal,
            &logs.attempt.attempt_id,
            "build",
            LogStream::Stdout,
            16,
            t0,
            stall,
        );
        let attempt = logs.attempt.clone();
        drop(logs);

        let fresh = LogHub::new(dir.path().to_path_buf(), 8, Arc::new(Notify::new()));
        let loaded = fresh.open(&attempt, &journal);
        drop(loaded);
        let chunks = fresh.next_chunks(&journal, 1 << 20, 16, t0);
        assert_eq!(chunks[0].offset, 16);
        assert_eq!(decode(&chunks[0].data_b64), b"-rest");
        fresh.remove(&attempt.attempt_id);
        assert!(!dir.path().join(attempt.attempt_id.as_str()).exists());
    }

    #[test]
    fn gap_ack_rewinds_sent_and_coalesces_duplicate_burst() {
        let (_dir, journal, hub, logs) = fixture(1 << 20, 10);
        let t0 = UnixMillis(1_000_000);
        let stall = Duration::from_secs(15);
        logs.append("build", LogStream::Stdout, b"0123456789abcdefghij-tail");
        let sent = hub.next_chunks(&journal, 1 << 20, 16, t0);
        assert_eq!(sent.len(), 3);
        hub.ack(
            &journal,
            &logs.attempt.attempt_id,
            "build",
            LogStream::Stdout,
            10,
            t0,
            stall,
        );
        // Simulate a LogGap reply for offset 10 while bytes 10..25 are in flight.
        assert!(hub.next_chunks(&journal, 1 << 20, 16, t0).is_empty());
        hub.ack(
            &journal,
            &logs.attempt.attempt_id,
            "build",
            LogStream::Stdout,
            10,
            UnixMillis(t0.0 + 100),
            stall,
        );
        // Rewound back to 10; next_chunks resends 10..25.
        let resent = hub.next_chunks(&journal, 1 << 20, 16, UnixMillis(t0.0 + 100));
        assert_eq!(resent.len(), 2);
        assert_eq!(resent[0].offset, 10);
        let joined: Vec<u8> = resent.iter().flat_map(|c| decode(&c.data_b64)).collect();
        assert_eq!(joined, b"abcdefghij-tail");

        // A second gap ack in the same burst within stall_timeout is coalesced.
        hub.ack(
            &journal,
            &logs.attempt.attempt_id,
            "build",
            LogStream::Stdout,
            10,
            UnixMillis(t0.0 + 200),
            stall,
        );
        assert!(
            hub.next_chunks(&journal, 1 << 20, 16, UnixMillis(t0.0 + 200))
                .is_empty()
        );
    }

    #[test]
    fn stalled_unacked_tail_requeues_after_timeout() {
        let (_dir, journal, hub, logs) = fixture(1 << 20, 1 << 20);
        let t0 = UnixMillis(1_000_000);
        let stall = Duration::from_secs(15);
        logs.append("build", LogStream::Stdout, b"final-tail");
        let first = hub.next_chunks(&journal, 1 << 20, 16, t0);
        assert_eq!(first.len(), 1);
        assert!(logs.awaiting_delivery());
        assert!(hub.next_chunks(&journal, 1 << 20, 16, t0).is_empty());

        // Before the stall timeout nothing is requeued.
        assert!(!hub.requeue_stalled(UnixMillis(t0.0 + 14_999), stall));
        assert!(
            hub.next_chunks(&journal, 1 << 20, 16, UnixMillis(t0.0 + 14_999))
                .is_empty()
        );

        // Once the stall timeout elapses with no ack, the tail is resent.
        assert!(hub.requeue_stalled(UnixMillis(t0.0 + 15_000), stall));
        let resent = hub.next_chunks(&journal, 1 << 20, 16, UnixMillis(t0.0 + 15_000));
        assert_eq!(resent.len(), 1);
        assert_eq!(resent[0].offset, 0);
        assert_eq!(decode(&resent[0].data_b64), b"final-tail");
    }

    #[test]
    fn a_watch_finds_text_split_across_reads() {
        let found = Arc::new(AtomicBool::new(false));
        let mut watch = LogWatch::new("ready to accept", found.clone());
        watch.scan(b"starting\nready to ");
        assert!(!found.load(Ordering::SeqCst));
        watch.scan(b"accept connections\n");
        assert!(found.load(Ordering::SeqCst));
    }

    #[test]
    fn coalescing_batches_small_bursts_and_flushes_on_threshold_window_close_or_event() {
        let dir = tempfile::tempdir().unwrap();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let journal = Journal::open_in_memory(clock).unwrap();
        journal.recover(&BootId::derive(b"boot")).unwrap();
        let offer: Offer = crate::core::tests_support::offer("coalesce");
        journal.hold_offer(&offer).unwrap();

        let window = Duration::from_millis(50);
        let hub = LogHub::new_with_coalescing(
            dir.path().to_path_buf(),
            1 << 20,
            window,
            64,
            Arc::new(Notify::new()),
        );
        let logs = hub.create(&offer.attempt, 1 << 20).unwrap();
        let t0 = UnixMillis(1_000_000);
        let empty = HashSet::new();

        // Small appends below 64B stay held within the 50ms window.
        logs.append("build", LogStream::Stdout, b"line-1\n");
        logs.append("build", LogStream::Stdout, b"line-2\n");
        let now_mono = Instant::now();
        let (chunks, delay) =
            hub.next_chunks_with_coalescing(&journal, 1 << 20, 16, t0, now_mono, &empty);
        assert!(
            chunks.is_empty(),
            "small burst should wait for coalesce window"
        );
        assert!(delay.is_some_and(|d| d <= window && !d.is_zero()));

        // System stream flushes immediately without disturbing held stdout.
        logs.system("build", "starting");
        let (sys_chunks, delay) =
            hub.next_chunks_with_coalescing(&journal, 1 << 20, 16, t0, now_mono, &empty);
        assert_eq!(sys_chunks.len(), 1);
        assert_eq!(sys_chunks[0].stream, LogStream::System);
        assert!(delay.is_some());

        // Advancing past the coalesce window flushes both lines as ONE chunk.
        let (flushed, delay) =
            hub.next_chunks_with_coalescing(&journal, 1 << 20, 16, t0, now_mono + window, &empty);
        assert_eq!(flushed.len(), 1);
        assert_eq!(decode(&flushed[0].data_b64), b"line-1\nline-2\n");
        assert_eq!(delay, None);

        // Crossing the byte threshold (64B) flushes immediately (0ms delay).
        let big = vec![b'a'; 70];
        logs.append("build", LogStream::Stdout, &big);
        let (imm, delay) =
            hub.next_chunks_with_coalescing(&journal, 1 << 20, 16, t0, Instant::now(), &empty);
        assert_eq!(imm.len(), 1);
        assert_eq!(decode(&imm[0].data_b64), big);
        assert_eq!(delay, None);

        // Force-flush (e.g. pending AttemptEvent) flushes small tail immediately.
        logs.append("build", LogStream::Stdout, b"step-done\n");
        let mut forced = HashSet::new();
        forced.insert(offer.attempt.attempt_id.clone());
        let (forced_chunks, delay) =
            hub.next_chunks_with_coalescing(&journal, 1 << 20, 16, t0, Instant::now(), &forced);
        assert_eq!(forced_chunks.len(), 1);
        assert_eq!(decode(&forced_chunks[0].data_b64), b"step-done\n");
        assert_eq!(delay, None);

        // Closing the spool flushes small tail immediately without force_flush.
        logs.append("build", LogStream::Stdout, b"eof\n");
        logs.close();
        let (closed_chunks, delay) =
            hub.next_chunks_with_coalescing(&journal, 1 << 20, 16, t0, Instant::now(), &empty);
        assert_eq!(closed_chunks.len(), 1);
        assert_eq!(decode(&closed_chunks[0].data_b64), b"eof\n");
        assert_eq!(delay, None);
    }
}
