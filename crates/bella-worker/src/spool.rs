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
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Bytes a pump reads from a pipe at a time.
const PUMP_BUFFER_BYTES: usize = 32 * 1024;

const ALL_STREAMS: [LogStream; 3] = [LogStream::Stdout, LogStream::Stderr, LogStream::System];

fn stream_index(stream: LogStream) -> usize {
    match stream {
        LogStream::Stdout => 0,
        LogStream::Stderr => 1,
        LogStream::System => 2,
    }
}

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
}

struct Inner {
    streams: BTreeMap<String, [Option<Stream>; 3]>,
    /// Captured output still allowed for the whole attempt.
    remaining: u64,
    /// The truncation notice was written.
    noticed: bool,
    /// No further output is accepted.
    closed: bool,
    /// The stream that was served last, so streams take turns.
    turn: Option<StreamKey>,
}

impl Inner {
    fn get_mut(&mut self, step: &str, stream: LogStream) -> Option<&mut Stream> {
        self.streams.get_mut(step)?[stream_index(stream)].as_mut()
    }

    fn get_or_insert_mut(&mut self, step: &str, stream: LogStream) -> &mut Stream {
        let idx = stream_index(stream);
        let slots = if self.streams.contains_key(step) {
            match self.streams.get_mut(step) {
                Some(slots) => slots,
                None => unreachable!("key was just found by contains_key"),
            }
        } else {
            self.streams.entry(step.to_string()).or_default()
        };
        slots[idx].get_or_insert_with(Stream::default)
    }

    fn iter(&self) -> impl Iterator<Item = (&str, LogStream, &Stream)> {
        self.streams.iter().flat_map(|(step, slots)| {
            ALL_STREAMS.into_iter().filter_map(move |kind| {
                slots[stream_index(kind)]
                    .as_ref()
                    .map(|stream| (step.as_str(), kind, stream))
            })
        })
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = (&str, LogStream, &mut Stream)> {
        self.streams.iter_mut().flat_map(|(step, slots)| {
            let step = step.as_str();
            let [stdout, stderr, system] = slots;
            [
                (LogStream::Stdout, stdout.as_mut()),
                (LogStream::Stderr, stderr.as_mut()),
                (LogStream::System, system.as_mut()),
            ]
            .into_iter()
            .filter_map(move |(kind, opt)| opt.map(|stream| (step, kind, stream)))
        })
    }

    fn values(&self) -> impl Iterator<Item = &Stream> {
        self.streams
            .values()
            .flat_map(|slots| slots.iter().flatten())
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut Stream> {
        self.streams
            .values_mut()
            .flat_map(|slots| slots.iter_mut().flatten())
    }
}

/// The spool of one attempt.
pub(crate) struct AttemptLogs {
    attempt: AttemptRef,
    dir: PathBuf,
    segment_bytes: u64,
    max_log_bytes: u64,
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
        wake: Arc<Notify>,
    ) -> std::io::Result<Arc<Self>> {
        fs::create_dir_all(&dir)?;
        Ok(Arc::new(Self {
            attempt,
            dir,
            segment_bytes: segment_bytes.max(1),
            max_log_bytes,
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
        wake: Arc<Notify>,
    ) -> Arc<Self> {
        let mut streams: BTreeMap<String, [Option<Stream>; 3]> = BTreeMap::new();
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
        for ((step, kind), start, path, len) in files {
            let slots = streams.entry(step).or_default();
            let stream = slots[stream_index(kind)].get_or_insert_with(Stream::default);
            // Segments are contiguous by construction; a hole means files
            // were lost, and only what follows the hole can still be read.
            if stream.produced != start {
                stream.segments.clear();
            }
            stream.segments.push_back(Segment { start, len, path });
            stream.produced = start + len;
        }
        for cursor in journal.log_cursors(&attempt.attempt_id).unwrap_or_default() {
            let slots = streams.entry(cursor.step).or_default();
            let stream = slots[stream_index(cursor.stream)].get_or_insert_with(Stream::default);
            stream.acked = cursor.offsets.acked.min(stream.produced);
            stream.journal_produced = cursor.offsets.produced;
            stream.journal_truncated = cursor.offsets.truncated;
            stream.truncated = cursor.offsets.truncated;
        }
        for slots in streams.values_mut() {
            for stream in slots.iter_mut().flatten() {
                stream.sent = stream.acked;
            }
        }
        Arc::new(Self {
            attempt,
            dir,
            segment_bytes: segment_bytes.max(1),
            max_log_bytes: 0,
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

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn segment_path(&self, step: &str, stream: LogStream, start: u64) -> PathBuf {
        self.dir
            .join(format!("{step}.{}.{start:020}.log", stream_name(stream)))
    }

    /// Append to one stream's spool. Returns `false` when the write failed.
    fn write(&self, step: &str, kind: LogStream, stream: &mut Stream, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let room = match stream.segments.back() {
                Some(last) if stream.writer.is_some() && last.len < self.segment_bytes => {
                    self.segment_bytes - last.len
                }
                _ => {
                    let path = self.segment_path(step, kind, stream.produced);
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
        let take = data
            .len()
            .min(usize::try_from(inner.remaining).unwrap_or(usize::MAX));
        let mut failed = false;
        let mut consumed = 0u64;
        {
            let entry = inner.get_or_insert_mut(step, stream);
            if stream != LogStream::System {
                entry.received = entry.received.saturating_add(data.len() as u64);
            }
            if take > 0 && !entry.truncated {
                failed = !self.write(step, stream, entry, &data[..take]);
                consumed = take as u64;
            }
            let over = take < data.len() || failed;
            if over {
                entry.truncated = true;
            }
        }
        inner.remaining -= consumed;
        let over = take < data.len() || failed;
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
        self.wake.notify_one();
    }

    fn write_system(&self, inner: &mut Inner, step: &str, data: &[u8]) {
        let entry = inner.get_or_insert_mut(step, LogStream::System);
        let _ = self.write(step, LogStream::System, entry, data);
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
        self.lock().values().any(|stream| stream.truncated)
    }

    /// Total stdout and stderr bytes received from `step` so far (including any
    /// bytes discarded after log truncation, and excluding `[builderella]` system notes).
    pub(crate) fn step_output_bytes(&self, step: &str) -> u64 {
        let inner = self.lock();
        let Some(slots) = inner.streams.get(step) else {
            return 0;
        };
        let stdout = slots[stream_index(LogStream::Stdout)]
            .as_ref()
            .map_or(0, |stream| stream.received);
        let stderr = slots[stream_index(LogStream::Stderr)]
            .as_ref()
            .map_or(0, |stream| stream.received);
        stdout.saturating_add(stderr)
    }

    /// Stop accepting output and close the segment files.
    pub(crate) fn close(&self) {
        let mut inner = self.lock();
        inner.closed = true;
        for stream in inner.values_mut() {
            stream.writer = None;
            stream.reader = None;
        }
    }

    /// Whether this attempt is closed and every produced stream has been
    /// acknowledged (so no further spool delivery will ever be needed).
    fn is_drained(&self) -> bool {
        let inner = self.lock();
        inner.closed
            && inner
                .values()
                .all(|s| s.unavailable || (s.acked >= s.produced && !s.has_unsent()))
    }

    /// Forget what was sent: the next connection resends from the
    /// acknowledged offsets.
    fn reset_sent(&self) {
        for stream in self.lock().values_mut() {
            stream.sent = stream.acked;
            stream.unavailable = false;
            stream.truncation_sent = false;
            stream.in_flight_since = None;
            stream.last_rewind = None;
        }
    }

    /// Rewind any stream whose unacknowledged bytes have sat in flight for at
    /// least `timeout` without acknowledgement progress.
    fn requeue_stalled(&self, now: UnixMillis, timeout: Duration) -> bool {
        let mut inner = self.lock();
        let mut requeued = false;
        for (step, stream_kind, stream) in inner.iter_mut() {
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
            .values()
            .any(|s| !s.unavailable && (s.acked < s.produced || s.has_unsent()))
    }

    fn outstanding(&self) -> u64 {
        self.lock()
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

    /// Collect all streams of this attempt that have unsent data whose
    /// `produced` offset or truncation flag has not yet been journaled.
    fn collect_pending_journal(&self, out: &mut Vec<PendingJournalUpdate>) {
        let inner = self.lock();
        for (step, kind, stream) in inner.iter() {
            if !stream.has_unsent() {
                continue;
            }
            let need_produced =
                (stream.journal_produced < stream.produced).then_some(stream.produced);
            let need_truncated = stream.truncated && !stream.journal_truncated;
            if need_produced.is_some() || need_truncated {
                out.push(PendingJournalUpdate {
                    attempt_id: self.attempt.attempt_id.clone(),
                    step: step.to_string(),
                    stream: kind,
                    produced: need_produced,
                    truncated: need_truncated,
                });
            }
        }
    }

    fn apply_journal_update(
        &self,
        step: &str,
        kind: LogStream,
        produced: Option<u64>,
        truncated: bool,
    ) {
        let mut inner = self.lock();
        if let Some(stream) = inner.get_mut(step, kind) {
            if let Some(produced) = produced {
                stream.journal_produced = stream.journal_produced.max(produced);
            }
            if truncated {
                stream.journal_truncated = true;
            }
        }
    }

    fn mark_unavailable(&self, step: &str, kind: LogStream) {
        let mut inner = self.lock();
        if let Some(stream) = inner.get_mut(step, kind) {
            stream.unavailable = true;
        }
        drop(inner);
        self.wake.notify_one();
    }

    /// The next chunk to send, at most `max` bytes, from the stream after
    /// the one served last (in key order, wrapping) that has already-journaled
    /// unsent bytes or an unsent truncation mark.
    fn next_chunk_prepared(&self, max: usize, now: UnixMillis) -> Option<(LogChunk, u64)> {
        let id = &self.attempt.attempt_id;
        let (step, kind, offset, data, last) = {
            let mut inner = self.lock();
            let ready = |stream: &Stream| -> bool {
                if stream.unavailable {
                    return false;
                }
                let readable_end = stream.journal_produced.min(stream.produced);
                stream.sent < readable_end
                    || (stream.truncated && stream.journal_truncated && !stream.truncation_sent)
            };
            let selected = {
                let turn = inner.turn.as_ref();
                let later = inner.iter().filter(|&(step, kind, stream)| {
                    turn.is_some_and(|(t_step, t_kind)| (step, kind) > (t_step.as_str(), *t_kind))
                        && ready(stream)
                });
                let wrapped = inner.iter().filter(|&(_, _, stream)| ready(stream));
                later
                    .chain(wrapped)
                    .next()
                    .map(|(step, kind, _)| (step.to_string(), kind))?
            };
            inner.turn = Some(selected.clone());
            let stream = inner.get_mut(&selected.0, selected.1)?;
            let readable_end = stream.journal_produced.min(stream.produced);
            let offset = stream.sent;
            let data = if offset < readable_end {
                let avail = usize::try_from(readable_end - offset).unwrap_or(usize::MAX);
                let want = max.min(avail);
                match Self::read_at(stream, offset, want) {
                    Some(data) => data,
                    None => {
                        tracing::warn!(attempt = %id, step = %selected.0, offset, "log spool segment is unreadable");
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
            let last = stream.truncated && stream.sent == stream.produced;
            if last {
                stream.truncation_sent = true;
            }
            if stream.sent > stream.acked && stream.in_flight_since.is_none() {
                stream.in_flight_since = Some(now);
            }
            (selected.0, selected.1, offset, data, last)
        };

        let len = data.len() as u64;
        let chunk = LogChunk {
            attempt: self.attempt.clone(),
            step,
            stream: kind,
            offset,
            data_b64: b64::encode(&data),
            truncated: last,
        };
        Some((chunk, len))
    }

    /// Inspect an acknowledgement against current state. Handles gap rewinds
    /// immediately; returns `Some((through, need_produced))` when the journal
    /// needs to advance `acked`.
    fn prepare_ack(
        &self,
        step: &str,
        stream: LogStream,
        through: u64,
        now: UnixMillis,
        stall_timeout: Duration,
    ) -> Option<(u64, Option<u64>)> {
        let id = &self.attempt.attempt_id;
        let mut inner = self.lock();
        let entry = inner.get_mut(step, stream)?;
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
                    entry.last_rewind = Some((entry.acked, now));
                }
            }
            return None;
        }
        let need_produced = (entry.journal_produced < through).then_some(entry.produced);
        Some((through, need_produced))
    }

    fn finish_ack(
        &self,
        step: &str,
        stream: LogStream,
        through: u64,
        need_produced: Option<u64>,
        now: UnixMillis,
    ) {
        let mut to_remove = Vec::new();
        {
            let mut inner = self.lock();
            let closed = inner.closed;
            let Some(entry) = inner.get_mut(step, stream) else {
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

struct PendingJournalUpdate {
    attempt_id: AttemptId,
    step: String,
    stream: LogStream,
    produced: Option<u64>,
    truncated: bool,
}

/// Every attempt's spool, and the send window of the current connection.
pub(crate) struct LogHub {
    root: PathBuf,
    segment_bytes: u64,
    attempts: Mutex<BTreeMap<AttemptId, Arc<AttemptLogs>>>,
    /// The attempt whose turn it is next, so attempts take turns.
    turn: Mutex<usize>,
    wake: Arc<Notify>,
}

impl LogHub {
    pub(crate) fn new(root: PathBuf, segment_bytes: u64, wake: Arc<Notify>) -> Self {
        Self {
            root,
            segment_bytes,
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
            self.wake.clone(),
        )?;
        self.attempts()
            .insert(attempt.attempt_id.clone(), logs.clone());
        Ok(logs)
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
            self.wake.clone(),
        );
        attempts.insert(attempt.attempt_id.clone(), logs.clone());
        logs
    }

    pub(crate) fn get(&self, attempt: &AttemptId) -> Option<Arc<AttemptLogs>> {
        self.attempts().get(attempt).cloned()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.attempts().is_empty()
    }

    /// Drop a closed attempt from the active map once all of its streams are
    /// acknowledged.
    pub(crate) fn prune_if_drained(&self, attempt: &AttemptId) {
        let mut attempts = self.attempts();
        if attempts.get(attempt).is_some_and(|logs| logs.is_drained()) {
            attempts.remove(attempt);
        }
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
    pub(crate) fn next_chunks(
        &self,
        journal: &Journal,
        window: u64,
        limit: usize,
        now: UnixMillis,
    ) -> Vec<LogChunk> {
        let attempts: Vec<Arc<AttemptLogs>> = self.attempts().values().cloned().collect();
        if attempts.is_empty() {
            return Vec::new();
        }
        let mut outstanding: u64 = attempts.iter().map(|logs| logs.outstanding()).sum();
        if outstanding >= window {
            return Vec::new();
        }

        // Batch all pending journal offset/truncation updates across all
        // attempts into a single durable SQLite commit instead of up to `limit`
        // separate fsyncs per outbound pass.
        let mut updates = Vec::new();
        for logs in &attempts {
            logs.collect_pending_journal(&mut updates);
        }
        if !updates.is_empty() {
            let batch_res = journal.with_transaction(|tx| {
                for u in &updates {
                    if let Some(produced) = u.produced {
                        tx.record_log_produced(&u.attempt_id, &u.step, u.stream, produced)?;
                    }
                    if u.truncated {
                        tx.mark_log_truncated(&u.attempt_id, &u.step, u.stream)?;
                    }
                }
                Ok(())
            });
            match batch_res {
                Ok(()) => {
                    for u in &updates {
                        if let Some(logs) = attempts
                            .iter()
                            .find(|logs| logs.attempt.attempt_id == u.attempt_id)
                        {
                            logs.apply_journal_update(&u.step, u.stream, u.produced, u.truncated);
                        }
                    }
                }
                Err(_) => {
                    // Isolate any failing attempt/stream so healthy streams
                    // continue making progress.
                    for u in &updates {
                        let Some(logs) = attempts
                            .iter()
                            .find(|logs| logs.attempt.attempt_id == u.attempt_id)
                        else {
                            continue;
                        };
                        let res = journal.with_transaction(|tx| {
                            if let Some(produced) = u.produced {
                                tx.record_log_produced(&u.attempt_id, &u.step, u.stream, produced)?;
                            }
                            if u.truncated {
                                tx.mark_log_truncated(&u.attempt_id, &u.step, u.stream)?;
                            }
                            Ok(())
                        });
                        match res {
                            Ok(()) => logs.apply_journal_update(
                                &u.step,
                                u.stream,
                                u.produced,
                                u.truncated,
                            ),
                            Err(error) => {
                                tracing::warn!(attempt = %u.attempt_id, %error, "could not journal a log offset");
                                logs.mark_unavailable(&u.step, u.stream);
                            }
                        }
                    }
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
            match logs.next_chunk_prepared(max, now) {
                Some((chunk, len)) => {
                    outstanding = outstanding.saturating_add(len);
                    chunks.push(chunk);
                    idle = 0;
                }
                None => idle += 1,
            }
        }
        chunks
    }

    /// Commit a batch of controller log acknowledgements in one durable
    /// journal transaction, delete covered spool segments, and prune closed
    /// attempts whose spools are fully drained.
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
        // Collapse duplicate/out-of-order acks in the same burst to the highest
        // acknowledged offset per (attempt, step, stream).
        let mut collapsed: BTreeMap<(AttemptId, String, LogStream), u64> = BTreeMap::new();
        for (attempt_id, step, stream, through) in acks {
            collapsed
                .entry((attempt_id.clone(), step.clone(), *stream))
                .and_modify(|prev| *prev = (*prev).max(*through))
                .or_insert(*through);
        }

        struct PendingAck {
            logs: Arc<AttemptLogs>,
            attempt_id: AttemptId,
            step: String,
            stream: LogStream,
            through: u64,
            need_produced: Option<u64>,
        }

        let mut pending = Vec::with_capacity(collapsed.len());
        let mut touched: Vec<(AttemptId, Arc<AttemptLogs>)> = Vec::new();
        for ((attempt_id, step, stream), through) in collapsed {
            let Some(logs) = self.get(&attempt_id) else {
                continue;
            };
            if let Some((clamped, need_produced)) =
                logs.prepare_ack(&step, stream, through, now, stall_timeout)
            {
                pending.push(PendingAck {
                    logs: logs.clone(),
                    attempt_id: attempt_id.clone(),
                    step,
                    stream,
                    through: clamped,
                    need_produced,
                });
                if !touched.iter().any(|(id, _)| id == &attempt_id) {
                    touched.push((attempt_id, logs));
                }
            }
        }

        if !pending.is_empty() {
            let batch_res = journal.with_transaction(|tx| {
                for p in &pending {
                    if let Some(produced) = p.need_produced {
                        tx.record_log_produced(&p.attempt_id, &p.step, p.stream, produced)?;
                    }
                    tx.ack_log(&p.attempt_id, &p.step, p.stream, p.through)?;
                }
                Ok(())
            });
            match batch_res {
                Ok(()) => {
                    for p in &pending {
                        p.logs
                            .finish_ack(&p.step, p.stream, p.through, p.need_produced, now);
                    }
                }
                Err(_) => {
                    for p in &pending {
                        let res = journal.with_transaction(|tx| {
                            if let Some(produced) = p.need_produced {
                                tx.record_log_produced(&p.attempt_id, &p.step, p.stream, produced)?;
                            }
                            tx.ack_log(&p.attempt_id, &p.step, p.stream, p.through)?;
                            Ok(())
                        });
                        match res {
                            Ok(()) => p.logs.finish_ack(
                                &p.step,
                                p.stream,
                                p.through,
                                p.need_produced,
                                now,
                            ),
                            Err(error) => {
                                tracing::warn!(attempt = %p.attempt_id, %error, "could not journal a log acknowledgement");
                            }
                        }
                    }
                }
            }
        }

        // Drop fully drained closed attempts from the active hub map so idle
        // sweeps and send loops do not retain or scan completed attempts.
        for (attempt_id, logs) in touched {
            if logs.is_drained() {
                let mut attempts = self.attempts();
                if attempts
                    .get(&attempt_id)
                    .is_some_and(|current| Arc::ptr_eq(current, &logs))
                {
                    attempts.remove(&attempt_id);
                }
            }
        }
        self.wake.notify_one();
    }

    /// The controller confirmed a stream up to `through`.
    #[cfg(test)]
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
        self.ack_batch(
            journal,
            &[(attempt.clone(), step.to_string(), stream, through)],
            now,
            stall_timeout,
        );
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

/// A thread that reads one pipe of a managed process to its end.
pub(crate) struct Pump {
    done: Arc<(Mutex<bool>, Condvar)>,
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
        Self { done }
    }

    /// Whether the pipe has already reached end-of-file.
    pub(crate) fn is_finished(&self) -> bool {
        let (flag, _) = &*self.done;
        *flag.lock().unwrap_or_else(PoisonError::into_inner)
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
}
