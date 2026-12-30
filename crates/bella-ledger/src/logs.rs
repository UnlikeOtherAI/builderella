//! Attempt logs: idempotent append by stream offset and bounded reads in
//! arrival order.
//!
//! SQLite holds the index. The bytes live in one append-only file per
//! attempt in the log directory, or inline in the index for an in-memory
//! ledger. A chunk's bytes are written and synced before the transaction
//! that indexes them commits, so an indexed chunk is always readable; a
//! crash in between leaves only unreferenced bytes at the end of a file.

use crate::db::{
    Ctx, all_rows, count, enum_text, enumeration, exec, flag, id, int, opt_row, opt_uint, text,
    uint, uint32,
};
use crate::events::emit;
use crate::evidence::Line;
use crate::{Ledger, LedgerError, LogAppend, LogAppendStatus, Result, jobs};
use bella_core::api::{EntityKind, LogEntry, LogPage, LogQuery};
use bella_core::ids::JobId;
use bella_core::job::JobPhase;
use bella_core::protocol::{LogChunk, LogStream};
use rusqlite::params;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::PoisonError;

const DEFAULT_PAGE_BYTES: u64 = 64 * 1024;
const MAX_PAGE_BYTES: u64 = 1024 * 1024;
/// Index rows fetched per query while assembling a page.
const INDEX_BATCH: i64 = 256;
/// Maximum cached open append handles for active attempt log files.
const MAX_OPEN_LOG_FILES: usize = 64;
/// Minimum uncompressed log chunk size before zstd compression is attempted.
const COMPRESS_MIN_BYTES: usize = 128;

struct OpenLogFile {
    file: File,
    pos: u64,
    last_used: u64,
}

#[derive(Default)]
pub(crate) struct LogFilePool {
    dir_ready: bool,
    tick: u64,
    files: HashMap<String, OpenLogFile>,
}

impl LogFilePool {
    fn append(
        &mut self,
        dir: &Path,
        attempt: &str,
        bytes: &[u8],
        flush_now: bool,
    ) -> std::io::Result<u64> {
        if !self.dir_ready {
            if !dir.is_dir() {
                fs::create_dir_all(dir)?;
                if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                    sync_dir(parent)?;
                }
            }
            self.dir_ready = true;
        }
        self.tick += 1;
        let now_tick = self.tick;
        if !self.files.contains_key(attempt) {
            if self.files.len() >= MAX_OPEN_LOG_FILES
                && let Some(oldest) = self
                    .files
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
            {
                self.files.remove(&oldest);
            }
            let path = log_file(dir, attempt);
            let is_new = !path.exists();
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            let pos = file.metadata()?.len();
            if is_new {
                sync_dir(dir)?;
            }
            self.files.insert(
                attempt.to_string(),
                OpenLogFile {
                    file,
                    pos,
                    last_used: now_tick,
                },
            );
        }
        let entry = self
            .files
            .get_mut(attempt)
            .expect("inserted log file handle");
        entry.last_used = now_tick;
        let position = entry.pos;
        entry.file.write_all(bytes)?;
        entry.pos = position + bytes.len() as u64;
        if flush_now {
            flush(&entry.file)?;
        }
        Ok(position)
    }

    fn flush_attempt(&mut self, attempt: &str) -> std::io::Result<()> {
        if let Some(entry) = self.files.get(attempt) {
            flush(&entry.file)?;
        }
        Ok(())
    }

    pub(crate) fn evict(&mut self, attempt: &str) {
        self.files.remove(attempt);
    }
}

/// Decode standard-alphabet base64, with or without `=` padding.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let body = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(bytes);
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() / 4 * 3 + 2);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for &byte in body {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    // Bits left over must be zero padding.
    (buffer == 0).then_some(out)
}

/// Length of an unfinished UTF-8 sequence at the end of `bytes`, if any.
fn incomplete_utf8_suffix(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let byte = bytes[len - back];
        if byte & 0b1100_0000 == 0b1000_0000 {
            continue;
        }
        let needed = match byte {
            0b1111_0000.. => 4,
            0b1110_0000.. => 3,
            0b1100_0000.. => 2,
            _ => 1,
        };
        return if needed > back { back } else { 0 };
    }
    0
}

fn log_file(dir: &Path, attempt: &str) -> std::path::PathBuf {
    dir.join(format!("{attempt}.log"))
}

/// Make a newly created entry of `dir` durable. On Apple systems, use plain
/// `fsync` (matching [`flush`] and SQLite's own commits) instead of
/// `sync_all` (`F_FULLFSYNC`), which stalls every other writer on the volume
/// while holding the ledger write lock. Where a directory cannot be opened for
/// syncing (Windows), the file system's own metadata journaling is what makes
/// the entry durable.
#[cfg(target_vendor = "apple")]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    flush(&File::open(dir)?)
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Write the file's data to the disk. On Apple systems `sync_data` asks the
/// drive to empty its whole cache (`F_FULLFSYNC`), which takes tens of
/// milliseconds and holds up every other write on the volume; the ledger's
/// own commits use a plain `fsync`, so the log bytes get the same.
#[cfg(target_vendor = "apple")]
fn flush(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `fsync` takes a file descriptor that `file` keeps open.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_vendor = "apple"))]
fn flush(file: &File) -> std::io::Result<()> {
    file.sync_data()
}

struct AttemptLogMeta {
    job_id: JobId,
    generation: u32,
    held: bool,
    log_bytes: u64,
    log_truncated: bool,
    max_log_bytes: u64,
}

fn load_attempt_log_meta(c: &Ctx<'_>, attempt_id: &str) -> Result<AttemptLogMeta> {
    opt_row(
        c.conn,
        "SELECT a.job_id, a.generation, a.held, a.log_bytes, a.log_truncated, j.max_log_bytes
         FROM attempts a JOIN jobs j ON j.id = a.job_id
         WHERE a.id = ?1",
        params![attempt_id],
        |row| {
            Ok(AttemptLogMeta {
                job_id: id(row, 0)?,
                generation: uint32(row, 1)?,
                held: flag(row, 2)?,
                log_bytes: uint(row, 3)?,
                log_truncated: flag(row, 4)?,
                max_log_bytes: uint(row, 5)?,
            })
        },
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("attempt {attempt_id}")))
}

fn compress_payload(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    if bytes.len() >= COMPRESS_MIN_BYTES {
        let z = crate::compress::compress(bytes)?;
        Ok((z.len() < bytes.len()).then_some(z))
    } else {
        Ok(None)
    }
}

/// Bytes already compressed, written to the attempt's append-only log file,
/// and synced before taking the SQLite writer mutex.
#[derive(Clone, Copy)]
struct PrewrittenLog {
    file_offset: u64,
    stored_len: u64,
    compressed: bool,
    kept_len: u64,
}

#[allow(clippy::too_many_arguments)]
fn insert_log_chunk(
    c: &Ctx<'_>,
    job_id: &JobId,
    attempt_id: &str,
    step: &str,
    stream: &str,
    stream_offset: u64,
    uncompressed_len: u64,
    file_offset: Option<i64>,
    inline: Option<&[u8]>,
    stored_len: u64,
    compressed: bool,
) -> Result<()> {
    exec(
        c.conn,
        "INSERT INTO log_chunks
             (job_id, attempt_id, step, stream, stream_offset, len, file_offset, data, stored_len, compressed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            job_id.as_str(),
            attempt_id,
            step,
            stream,
            int(stream_offset)?,
            int(uncompressed_len)?,
            file_offset,
            inline,
            int(stored_len)?,
            compressed
        ],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn store(
    c: &Ctx<'_>,
    pool: &mut LogFilePool,
    job_id: &JobId,
    attempt_id: &str,
    step: &str,
    stream: &str,
    stream_offset: u64,
    bytes: &[u8],
    flush_now: bool,
) -> Result<()> {
    let compressed_buf = compress_payload(bytes)?;
    let (payload, compressed) = match &compressed_buf {
        Some(z) => (z.as_slice(), true),
        None => (bytes, false),
    };
    let (file_offset, inline) = match c.log_dir {
        Some(dir) => {
            let position = pool.append(dir, attempt_id, payload, flush_now)?;
            (Some(int(position)?), None)
        }
        None => (None, Some(payload)),
    };
    insert_log_chunk(
        c,
        job_id,
        attempt_id,
        step,
        stream,
        stream_offset,
        bytes.len() as u64,
        file_offset,
        inline,
        payload.len() as u64,
        compressed,
    )
}

fn append_decoded(
    c: &Ctx<'_>,
    log_files: &std::sync::Mutex<LogFilePool>,
    chunk: &LogChunk,
    bytes: &[u8],
    flush_now: bool,
    prewritten: Option<PrewrittenLog>,
) -> Result<(LogAppend, bool)> {
    let attempt_str = chunk.attempt.attempt_id.as_str();
    let meta = load_attempt_log_meta(c, attempt_str)?;
    if chunk.attempt.generation != meta.generation {
        return Err(LedgerError::StaleGeneration {
            attempt: chunk.attempt.attempt_id.clone(),
            got: chunk.attempt.generation,
            current: meta.generation,
        });
    }
    if chunk.step.is_empty() {
        return Err(LedgerError::Invalid("a log chunk needs a step name".into()));
    }
    let stream = enum_text(&chunk.stream)?;
    let (next_offset, stream_truncated) = opt_row(
        c.conn,
        "SELECT next_offset, truncated FROM log_streams
         WHERE attempt_id = ?1 AND step = ?2 AND stream = ?3",
        params![attempt_str, chunk.step, stream],
        |row| Ok((uint(row, 0)?, flag(row, 1)?)),
    )?
    .unwrap_or((0, false));

    if !meta.held {
        return Ok((
            LogAppend {
                through_offset: next_offset,
                status: LogAppendStatus::Sealed,
            },
            false,
        ));
    }
    if chunk.offset > next_offset {
        return Err(LedgerError::LogGap {
            expected: next_offset,
            got: chunk.offset,
        });
    }
    if chunk.offset < next_offset {
        return Ok((
            LogAppend {
                through_offset: next_offset,
                status: LogAppendStatus::Duplicate,
            },
            false,
        ));
    }

    let len = bytes.len() as u64;
    let end = next_offset
        .checked_add(len)
        .ok_or_else(|| LedgerError::Invalid("log offset overflow".into()))?;
    let allowance = meta.max_log_bytes.saturating_sub(meta.log_bytes);
    let keep = len.min(allowance);
    let mut needs_flush = false;
    if keep > 0 {
        if let (Some(_), Some(pw)) = (c.log_dir, prewritten)
            && pw.kept_len == keep
        {
            insert_log_chunk(
                c,
                &meta.job_id,
                attempt_str,
                &chunk.step,
                &stream,
                next_offset,
                keep,
                Some(int(pw.file_offset)?),
                None,
                pw.stored_len,
                pw.compressed,
            )?;
        } else {
            let mut pool = log_files.lock().unwrap_or_else(PoisonError::into_inner);
            store(
                c,
                &mut pool,
                &meta.job_id,
                attempt_str,
                &chunk.step,
                &stream,
                next_offset,
                &bytes[..keep as usize],
                flush_now,
            )?;
            needs_flush = !flush_now && c.log_dir.is_some();
        }
    }

    let child_output = len > 0
        && matches!(
            chunk.stream,
            bella_core::protocol::LogStream::Stdout | bella_core::protocol::LogStream::Stderr
        );
    let over_allowance = keep < len;
    let newly_truncated = (over_allowance || chunk.truncated) && !meta.log_truncated;
    if keep > 0 || child_output || newly_truncated {
        exec(
            c.conn,
            "UPDATE attempts
             SET log_bytes = log_bytes + ?1,
                 last_child_output_at = CASE WHEN ?2 THEN ?3 ELSE last_child_output_at END,
                 log_truncated = CASE WHEN ?4 THEN 1 ELSE log_truncated END
             WHERE id = ?5",
            params![
                int(keep)?,
                child_output,
                crate::db::ms(c.now),
                newly_truncated,
                attempt_str
            ],
        )?;
    }
    if newly_truncated {
        emit(
            c,
            EntityKind::Attempt,
            attempt_str,
            Some(&meta.job_id),
            "attempt.log_truncated",
            json!({
                "step": chunk.step,
                "stream": chunk.stream,
                "max_log_bytes": meta.max_log_bytes,
                "by_producer": chunk.truncated,
            }),
        )?;
    }
    exec(
        c.conn,
        "INSERT INTO log_streams (attempt_id, step, stream, next_offset, truncated)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (attempt_id, step, stream)
         DO UPDATE SET next_offset = excluded.next_offset, truncated = excluded.truncated",
        params![
            attempt_str,
            chunk.step,
            stream,
            int(end)?,
            stream_truncated || chunk.truncated || over_allowance
        ],
    )?;
    Ok((
        LogAppend {
            through_offset: end,
            status: if over_allowance {
                LogAppendStatus::Truncated
            } else {
                LogAppendStatus::Appended
            },
        },
        needs_flush,
    ))
}

/// Where a page starts: the first index row to read, and how many of its
/// bytes earlier pages already returned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cursor {
    chunk: u64,
    skip: u64,
}

impl Cursor {
    fn parse(text: &str) -> Result<Self> {
        let parsed = text
            .split_once('.')
            .and_then(|(chunk, skip)| Some((chunk.parse().ok()?, skip.parse().ok()?)));
        match parsed {
            Some((chunk, skip)) => Ok(Self { chunk, skip }),
            None => Err(LedgerError::Invalid(format!(
                "malformed log cursor `{text}`"
            ))),
        }
    }

    fn encode(self) -> String {
        format!("{}.{}", self.chunk, self.skip)
    }
}

struct IndexRow {
    id: u64,
    attempt_id: String,
    step: String,
    stream: LogStream,
    len: u64,
    file_offset: Option<u64>,
    data: Option<Vec<u8>>,
    stored_len: Option<u64>,
    compressed: bool,
}

fn map_index_row(row: &rusqlite::Row<'_>) -> Result<IndexRow> {
    Ok(IndexRow {
        id: uint(row, 0)?,
        attempt_id: text(row, 1)?,
        step: text(row, 2)?,
        stream: enumeration(row, 3)?,
        len: uint(row, 4)?,
        file_offset: opt_uint(row, 5)?,
        data: row.get::<_, Option<Vec<u8>>>(6)?,
        stored_len: opt_uint(row, 7)?,
        compressed: flag(row, 8)?,
    })
}

fn index_rows(c: &Ctx<'_>, job: &JobId, step: Option<&str>, from: u64) -> Result<Vec<IndexRow>> {
    match step {
        Some(step) => all_rows(
            c.conn,
            "SELECT id, attempt_id, step, stream, len, file_offset, data, stored_len, compressed
             FROM log_chunks
             WHERE job_id = ?1 AND step = ?2 AND id >= ?3
             ORDER BY id LIMIT ?4",
            params![job.as_str(), step, int(from)?, INDEX_BATCH],
            map_index_row,
        ),
        None => all_rows(
            c.conn,
            "SELECT id, attempt_id, step, stream, len, file_offset, data, stored_len, compressed
             FROM log_chunks
             WHERE job_id = ?1 AND id >= ?2
             ORDER BY id LIMIT ?3",
            params![job.as_str(), int(from)?, INDEX_BATCH],
            map_index_row,
        ),
    }
}

fn has_more_chunks(c: &Ctx<'_>, job: &JobId, step: Option<&str>, from: u64) -> Result<bool> {
    let found = match step {
        Some(step) => opt_row(
            c.conn,
            "SELECT 1 FROM log_chunks WHERE job_id = ?1 AND step = ?2 AND id >= ?3 LIMIT 1",
            params![job.as_str(), step, int(from)?],
            |_| Ok(()),
        )?,
        None => opt_row(
            c.conn,
            "SELECT 1 FROM log_chunks WHERE job_id = ?1 AND id >= ?2 LIMIT 1",
            params![job.as_str(), int(from)?],
            |_| Ok(()),
        )?,
    };
    Ok(found.is_some())
}

/// The cursor that leaves about `limit` bytes before the end of the log.
fn tail_start(c: &Ctx<'_>, job: &JobId, step: Option<&str>, limit: u64) -> Result<Cursor> {
    let mut stmt = c.conn.prepare_cached(match step {
        Some(_) => {
            "SELECT id, len FROM log_chunks
             WHERE job_id = ?1 AND step = ?2 ORDER BY id DESC"
        }
        None => "SELECT id, len FROM log_chunks WHERE job_id = ?1 ORDER BY id DESC",
    })?;
    let mut rows = match step {
        Some(step) => stmt.query(params![job.as_str(), step])?,
        None => stmt.query(params![job.as_str()])?,
    };
    let mut start = Cursor::default();
    let mut total = 0u64;
    while let Some(row) = rows.next()? {
        let (chunk, len) = (uint(row, 0)?, uint(row, 1)?);
        total = total.saturating_add(len);
        start = Cursor {
            chunk,
            skip: total.saturating_sub(limit),
        };
        if total >= limit {
            break;
        }
    }
    Ok(start)
}

fn read_slice(
    c: &Ctx<'_>,
    files: &mut BTreeMap<String, File>,
    row: &IndexRow,
    skip: u64,
    take: u64,
) -> Result<Vec<u8>> {
    let corrupt = || LedgerError::Corrupt(format!("log chunk {} has no readable bytes", row.id));
    let start = usize::try_from(skip).map_err(|_| corrupt())?;
    let take_usize = usize::try_from(take).map_err(|_| corrupt())?;
    if row.compressed {
        let compressed: Vec<u8> = if let Some(data) = &row.data {
            data.clone()
        } else {
            let (Some(dir), Some(offset), Some(stored)) =
                (c.log_dir, row.file_offset, row.stored_len)
            else {
                return Err(corrupt());
            };
            if !files.contains_key(&row.attempt_id) {
                let file = File::open(log_file(dir, &row.attempt_id))?;
                files.insert(row.attempt_id.clone(), file);
            }
            let file = files.get_mut(&row.attempt_id).ok_or_else(corrupt)?;
            file.seek(SeekFrom::Start(offset))?;
            let stored_usize = usize::try_from(stored).map_err(|_| corrupt())?;
            let mut buf = vec![0u8; stored_usize];
            file.read_exact(&mut buf)?;
            buf
        };
        let expected = usize::try_from(row.len).map_err(|_| corrupt())?;
        let plain = crate::compress::decompress_log(&compressed, expected)?;
        if start == 0 && take_usize == plain.len() {
            return Ok(plain);
        }
        return plain
            .get(start..start + take_usize)
            .map(<[u8]>::to_vec)
            .ok_or_else(corrupt);
    }
    if let Some(data) = &row.data {
        return data
            .get(start..start + take_usize)
            .map(<[u8]>::to_vec)
            .ok_or_else(corrupt);
    }
    let (Some(dir), Some(offset)) = (c.log_dir, row.file_offset) else {
        return Err(corrupt());
    };
    if !files.contains_key(&row.attempt_id) {
        let file = File::open(log_file(dir, &row.attempt_id))?;
        files.insert(row.attempt_id.clone(), file);
    }
    let file = files.get_mut(&row.attempt_id).ok_or_else(corrupt)?;
    file.seek(SeekFrom::Start(offset + skip))?;
    let mut buffer = vec![0u8; take_usize];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn read(c: &Ctx<'_>, job: &JobId, query: &LogQuery) -> Result<LogPage> {
    let job_row = jobs::load_row(c, job)?;
    let limit = query
        .limit_bytes
        .unwrap_or(DEFAULT_PAGE_BYTES)
        .clamp(1, MAX_PAGE_BYTES);
    let step = query.step.as_deref();
    let mut cursor = match (&query.cursor, query.tail) {
        (Some(text), _) => Cursor::parse(text)?,
        (None, Some(true)) => tail_start(c, job, step, limit)?,
        (None, _) => Cursor::default(),
    };

    let mut entries: Vec<(String, LogStream, Vec<u8>)> = Vec::new();
    // The slices that make up the last entry: index row, offset within it
    // and length. Used to move the cursor back over an unfinished character.
    let mut last_entry_slices: Vec<(u64, u64, u64)> = Vec::new();
    let mut files = BTreeMap::new();
    let mut produced = 0u64;
    let mut reached_end = false;
    'page: loop {
        let rows = index_rows(c, job, step, cursor.chunk)?;
        if rows.is_empty() {
            reached_end = true;
            break;
        }
        for row in &rows {
            let skip = if row.id == cursor.chunk {
                cursor.skip.min(row.len)
            } else {
                0
            };
            let available = row.len - skip;
            let take = available.min(limit - produced);
            if take > 0 {
                let bytes = read_slice(c, &mut files, row, skip, take)?;
                match entries.last_mut() {
                    Some((last_step, last_stream, buffer))
                        if *last_step == row.step && *last_stream == row.stream =>
                    {
                        buffer.extend_from_slice(&bytes);
                    }
                    _ => {
                        entries.push((row.step.clone(), row.stream, bytes));
                        last_entry_slices.clear();
                    }
                }
                last_entry_slices.push((row.id, skip, take));
                produced += take;
            }
            cursor = if take == available {
                Cursor {
                    chunk: row.id + 1,
                    skip: 0,
                }
            } else {
                Cursor {
                    chunk: row.id,
                    skip: skip + take,
                }
            };
            if produced >= limit {
                break 'page;
            }
        }
    }
    let more = !reached_end && (cursor.skip > 0 || has_more_chunks(c, job, step, cursor.chunk)?);
    let complete = !more && job_row.phase == JobPhase::Finished;

    // Do not cut a multi-byte character in half at the end of a page while
    // the rest of it may still follow: give those bytes back and let the
    // next page start with them. A page always keeps at least one byte.
    if !complete && let Some((_, _, buffer)) = entries.last_mut() {
        let dangling = incomplete_utf8_suffix(buffer);
        if dangling > 0 && (dangling as u64) < produced {
            buffer.truncate(buffer.len() - dangling);
            let mut to_return = dangling as u64;
            while let Some((chunk, skip, take)) = last_entry_slices.pop() {
                if take > to_return {
                    cursor = Cursor {
                        chunk,
                        skip: skip + take - to_return,
                    };
                    break;
                }
                cursor = Cursor { chunk, skip };
                to_return -= take;
                if to_return == 0 {
                    break;
                }
            }
        }
    }
    entries.retain(|(_, _, buffer)| !buffer.is_empty());

    let truncated = count(
        c.conn,
        "SELECT COUNT(*) FROM attempts WHERE job_id = ?1 AND log_truncated = 1",
        params![job.as_str()],
    )? > 0;
    Ok(LogPage {
        entries: entries
            .into_iter()
            .map(|(step, stream, bytes)| LogEntry {
                step,
                stream,
                text: String::from_utf8_lossy(&bytes).into_owned(),
            })
            .collect(),
        next_cursor: cursor.encode(),
        truncated,
        complete,
    })
}

impl Ledger {
    /// Store a slice of one log stream. Idempotent by
    /// `(attempt, step, stream, offset)`:
    ///
    /// * a chunk that starts at the stream's next expected offset is stored;
    /// * a chunk that starts before it, duplicate or overlapping, is
    ///   ignored and `through_offset` says where to continue;
    /// * a chunk that starts after it is [`LedgerError::LogGap`] carrying
    ///   the expected offset.
    ///
    /// At most the job's `outputs.max_log_bytes` are kept per attempt.
    /// Bytes beyond that are dropped but acknowledged, and the truncation
    /// is recorded. Once the attempt's reservation is released its log is
    /// sealed: later chunks are dropped (`Sealed`), so a completed log
    /// never grows. Stored bytes are durable when this returns.
    pub fn append_log(&self, chunk: &LogChunk) -> Result<LogAppend> {
        let bytes = decode_base64(&chunk.data_b64)
            .ok_or_else(|| LedgerError::Invalid("log chunk data is not valid base64".into()))?;
        let mut prewritten: Option<PrewrittenLog> = None;
        if let Some(dir) = self.log_dir.as_deref()
            && !chunk.step.is_empty()
            && !bytes.is_empty()
            && let Ok(stream_str) = enum_text(&chunk.stream)
        {
            let attempt_str = chunk.attempt.attempt_id.as_str();
            // Pre-check attempt/stream state on a pooled reader so zstd
            // compression, directory sync, write, and fsync run completely off
            // the global SQLite writer mutex.
            let keep_hint = self
                .read_single(|c| {
                    let meta = match load_attempt_log_meta(c, attempt_str) {
                        Ok(m) => m,
                        Err(LedgerError::NotFound(_)) => return Ok(0u64),
                        Err(e) => return Err(e),
                    };
                    if !meta.held || chunk.attempt.generation != meta.generation {
                        return Ok(0u64);
                    }
                    let next_offset = opt_row(
                        c.conn,
                        "SELECT next_offset FROM log_streams
                         WHERE attempt_id = ?1 AND step = ?2 AND stream = ?3",
                        params![attempt_str, chunk.step, stream_str],
                        |row| uint(row, 0),
                    )?
                    .unwrap_or(0);
                    if chunk.offset != next_offset {
                        return Ok(0u64);
                    }
                    Ok((bytes.len() as u64).min(meta.max_log_bytes.saturating_sub(meta.log_bytes)))
                })
                .unwrap_or(0);
            if keep_hint > 0 {
                let slice = &bytes[..keep_hint as usize];
                let compressed_buf = compress_payload(slice)?;
                let (payload, compressed) = match &compressed_buf {
                    Some(z) => (z.as_slice(), true),
                    None => (slice, false),
                };
                let file_offset = {
                    let mut pool = self
                        .log_files
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    pool.append(dir, attempt_str, payload, true)?
                };
                prewritten = Some(PrewrittenLog {
                    file_offset,
                    stored_len: payload.len() as u64,
                    compressed,
                    kept_len: keep_hint,
                });
            }
        }
        self.write(|c| {
            let (out, _) = append_decoded(c, &self.log_files, chunk, &bytes, true, prewritten)?;
            Ok(out)
        })
    }

    /// Append a batch of log chunks in one durable commit, coalescing
    /// contiguous chunks of the same `(attempt, step, stream)` into one
    /// compressed row/write and flushing each touched attempt log file once
    /// before the SQLite transaction commits.
    pub fn append_logs_batch(&self, chunks: &[LogChunk]) -> Result<Vec<Result<LogAppend>>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        // Decode all base64 payloads before taking the database writer lock.
        let decoded: Vec<Option<Vec<u8>>> = chunks
            .iter()
            .map(|chunk| decode_base64(&chunk.data_b64))
            .collect();
        let max_coalesce = bella_core::defaults::LOG_CHUNK_BYTES;

        // Pre-write and fsync file-backed log runs off the SQLite writer mutex.
        // Map key is `(first_index, run_len)` so any fallback that un-consumes a
        // run falls back cleanly without reusing mismatched bytes.
        let mut prewritten_runs: HashMap<(usize, usize), PrewrittenLog> = HashMap::new();
        if let Some(dir) = self.log_dir.as_deref() {
            let mut planned_runs: Vec<Vec<usize>> = Vec::new();
            let mut pre_consumed = vec![false; chunks.len()];
            for i in 0..chunks.len() {
                if pre_consumed[i] {
                    continue;
                }
                pre_consumed[i] = true;
                let first = &chunks[i];
                let Some(first_bytes) = decoded[i].as_deref() else {
                    continue;
                };
                let mut run = vec![i];
                let mut expected_next = first.offset.checked_add(first_bytes.len() as u64);
                let mut run_bytes = first_bytes.len();
                let mut prev_truncated = first.truncated;
                for j in (i + 1)..chunks.len() {
                    if pre_consumed[j] {
                        continue;
                    }
                    let next = &chunks[j];
                    if next.attempt.attempt_id != first.attempt.attempt_id {
                        continue;
                    }
                    if !prev_truncated
                        && next.attempt.generation == first.attempt.generation
                        && next.step == first.step
                        && next.stream == first.stream
                        && let (Some(exp), Some(next_bytes)) =
                            (expected_next, decoded[j].as_deref())
                        && next.offset == exp
                        && run_bytes.saturating_add(next_bytes.len()) <= max_coalesce
                    {
                        run.push(j);
                        pre_consumed[j] = true;
                        expected_next = exp.checked_add(next_bytes.len() as u64);
                        run_bytes += next_bytes.len();
                        prev_truncated = next.truncated;
                    } else {
                        break;
                    }
                }
                planned_runs.push(run);
            }

            // Load initial attempt metadata and stream offsets on a pooled reader.
            let mut metas: HashMap<String, Option<(u32, bool, u64, u64)>> = HashMap::new();
            let mut offsets: HashMap<(String, String, String), u64> = HashMap::new();
            let _ = self.read_single(|c| {
                for run in &planned_runs {
                    let first = &chunks[run[0]];
                    if first.step.is_empty() {
                        continue;
                    }
                    let attempt_str = first.attempt.attempt_id.as_str();
                    if !metas.contains_key(attempt_str) {
                        let entry = match load_attempt_log_meta(c, attempt_str) {
                            Ok(m) => Some((m.generation, m.held, m.log_bytes, m.max_log_bytes)),
                            Err(LedgerError::NotFound(_)) => None,
                            Err(e) => return Err(e),
                        };
                        metas.insert(attempt_str.to_string(), entry);
                    }
                    if let Ok(stream_str) = enum_text(&first.stream) {
                        let key = (attempt_str.to_string(), first.step.clone(), stream_str);
                        if let std::collections::hash_map::Entry::Vacant(e) = offsets.entry(key) {
                            let next_offset = opt_row(
                                c.conn,
                                "SELECT next_offset FROM log_streams
                                 WHERE attempt_id = ?1 AND step = ?2 AND stream = ?3",
                                params![&e.key().0, &e.key().1, &e.key().2],
                                |row| uint(row, 0),
                            )?
                            .unwrap_or(0);
                            e.insert(next_offset);
                        }
                    }
                }
                Ok(())
            });

            // Assemble and compress each eligible run outside any lock.
            struct PreparedWrite {
                key: (usize, usize),
                attempt: String,
                payload: Vec<u8>,
                compressed: bool,
                kept_len: u64,
            }
            let mut prepared: Vec<PreparedWrite> = Vec::new();
            for run in &planned_runs {
                let first = &chunks[run[0]];
                if first.step.is_empty() {
                    continue;
                }
                let attempt_str = first.attempt.attempt_id.as_str();
                let Some(Some((generation, held, log_bytes, max_log_bytes))) =
                    metas.get_mut(attempt_str)
                else {
                    continue;
                };
                if !*held || first.attempt.generation != *generation {
                    continue;
                }
                let Ok(stream_str) = enum_text(&first.stream) else {
                    continue;
                };
                let stream_key = (attempt_str.to_string(), first.step.clone(), stream_str);
                let Some(sim_offset) = offsets.get_mut(&stream_key) else {
                    continue;
                };
                if first.offset != *sim_offset {
                    continue;
                }
                let mut remaining = max_log_bytes.saturating_sub(*log_bytes);
                let mut cur = *sim_offset;
                let mut combined = Vec::new();
                for &k in run {
                    let b = decoded[k].as_deref().unwrap_or(&[]);
                    let len = b.len() as u64;
                    let Some(next_end) = cur.checked_add(len) else {
                        break;
                    };
                    let keep = len.min(remaining);
                    if keep > 0 {
                        combined.extend_from_slice(&b[..keep as usize]);
                        remaining -= keep;
                    }
                    cur = next_end;
                }
                let kept_len = combined.len() as u64;
                *log_bytes = log_bytes.saturating_add(kept_len);
                *sim_offset = cur;
                if kept_len == 0 {
                    continue;
                }
                let compressed_buf = compress_payload(&combined)?;
                let (payload, compressed) = match compressed_buf {
                    Some(z) => (z, true),
                    None => (combined, false),
                };
                prepared.push(PreparedWrite {
                    key: (run[0], run.len()),
                    attempt: attempt_str.to_string(),
                    payload,
                    compressed,
                    kept_len,
                });
            }

            if !prepared.is_empty() {
                let mut pool = self
                    .log_files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut pre_touched: HashSet<String> = HashSet::new();
                for item in prepared {
                    let file_offset = pool.append(dir, &item.attempt, &item.payload, false)?;
                    pre_touched.insert(item.attempt);
                    prewritten_runs.insert(
                        item.key,
                        PrewrittenLog {
                            file_offset,
                            stored_len: item.payload.len() as u64,
                            compressed: item.compressed,
                            kept_len: item.kept_len,
                        },
                    );
                }
                for attempt in &pre_touched {
                    pool.flush_attempt(attempt)?;
                }
            }
        }

        self.write(|c| {
            let mut results: Vec<Option<Result<LogAppend>>> =
                (0..chunks.len()).map(|_| None).collect();
            let mut consumed = vec![false; chunks.len()];
            let mut fallback_touched: HashSet<String> = HashSet::new();
            for i in 0..chunks.len() {
                if consumed[i] {
                    continue;
                }
                consumed[i] = true;
                let first = &chunks[i];
                let Some(first_bytes) = decoded[i].as_deref() else {
                    results[i] = Some(Err(LedgerError::Invalid(
                        "log chunk data is not valid base64".into(),
                    )));
                    continue;
                };
                // Find the maximal contiguous run of valid chunks targeting the
                // same `(attempt, generation, step, stream)`. Intervening chunks
                // for *other* attempts do not share a job log and may be skipped,
                // whereas any chunk for the *same* attempt on a different step or
                // stream ends the run so intra-attempt arrival order stays exact.
                let mut run: Vec<usize> = vec![i];
                let mut expected_next = first.offset.checked_add(first_bytes.len() as u64);
                let mut run_bytes = first_bytes.len();
                let mut prev_truncated = first.truncated;
                for j in (i + 1)..chunks.len() {
                    if consumed[j] {
                        continue;
                    }
                    let next = &chunks[j];
                    if next.attempt.attempt_id != first.attempt.attempt_id {
                        continue;
                    }
                    if !prev_truncated
                        && next.attempt.generation == first.attempt.generation
                        && next.step == first.step
                        && next.stream == first.stream
                        && let (Some(exp), Some(next_bytes)) =
                            (expected_next, decoded[j].as_deref())
                        && next.offset == exp
                        && run_bytes.saturating_add(next_bytes.len()) <= max_coalesce
                    {
                        run.push(j);
                        consumed[j] = true;
                        expected_next = exp.checked_add(next_bytes.len() as u64);
                        run_bytes += next_bytes.len();
                        prev_truncated = next.truncated;
                    } else {
                        break;
                    }
                }
                let run_prewritten = prewritten_runs.get(&(i, run.len())).copied();
                if run.len() == 1 {
                    match append_decoded(c, &self.log_files, first, first_bytes, false, run_prewritten)
                    {
                        Ok((res, needs_flush)) => {
                            if needs_flush {
                                fallback_touched.insert(first.attempt.attempt_id.as_str().to_string());
                            }
                            results[i] = Some(Ok(res));
                        }
                        Err(e) => results[i] = Some(Err(e)),
                    }
                    continue;
                }

                // Try coalesced fast path for `run`.
                let attempt_str = first.attempt.attempt_id.as_str();
                let meta = match load_attempt_log_meta(c, attempt_str) {
                    Ok(m) => m,
                    Err(e) => {
                        for &idx in &run[1..] {
                            consumed[idx] = false;
                        }
                        results[i] = Some(Err(e));
                        continue;
                    }
                };
                if first.attempt.generation != meta.generation
                    || first.step.is_empty()
                    || !meta.held
                {
                    for &idx in &run[1..] {
                        consumed[idx] = false;
                    }
                    match append_decoded(c, &self.log_files, first, first_bytes, false, None) {
                        Ok((res, needs_flush)) => {
                            if needs_flush {
                                fallback_touched.insert(attempt_str.to_string());
                            }
                            results[i] = Some(Ok(res));
                        }
                        Err(e) => results[i] = Some(Err(e)),
                    }
                    continue;
                }
                let stream = enum_text(&first.stream)?;
                let (next_offset, stream_truncated) = opt_row(
                    c.conn,
                    "SELECT next_offset, truncated FROM log_streams
                     WHERE attempt_id = ?1 AND step = ?2 AND stream = ?3",
                    params![attempt_str, first.step, stream],
                    |row| Ok((uint(row, 0)?, flag(row, 1)?)),
                )?
                .unwrap_or((0, false));
                if first.offset != next_offset {
                    for &idx in &run[1..] {
                        consumed[idx] = false;
                    }
                    match append_decoded(c, &self.log_files, first, first_bytes, false, None) {
                        Ok((res, needs_flush)) => {
                            if needs_flush {
                                fallback_touched.insert(attempt_str.to_string());
                            }
                            results[i] = Some(Ok(res));
                        }
                        Err(e) => results[i] = Some(Err(e)),
                    }
                    continue;
                }

                // All chunks in `run` are valid, held, matching generation,
                // and strictly contiguous starting at `next_offset`.
                let mut cur_offset = next_offset;
                let mut remaining_allowance = meta.max_log_bytes.saturating_sub(meta.log_bytes);
                let mut combined = Vec::with_capacity(
                    run_bytes.min(usize::try_from(remaining_allowance).unwrap_or(run_bytes)),
                );
                let mut any_child_output = false;
                let mut any_over_allowance = false;
                let mut any_producer_truncated = false;
                let mut first_trunc_producer = false;
                let mut overflow_at: Option<usize> = None;
                let mut committed_count = 0usize;

                for (pos, &k) in run.iter().enumerate() {
                    let chunk = &chunks[k];
                    let bytes = decoded[k].as_deref().unwrap_or(&[]);
                    let len = bytes.len() as u64;
                    let Some(next_end) = cur_offset.checked_add(len) else {
                        overflow_at = Some(pos);
                        break;
                    };
                    let keep = len.min(remaining_allowance);
                    if keep > 0 {
                        combined.extend_from_slice(&bytes[..keep as usize]);
                        remaining_allowance -= keep;
                    }
                    let over = keep < len;
                    if over && !any_over_allowance && !any_producer_truncated {
                        first_trunc_producer = chunk.truncated;
                    } else if chunk.truncated && !any_over_allowance && !any_producer_truncated {
                        first_trunc_producer = true;
                    }
                    any_over_allowance |= over;
                    any_producer_truncated |= chunk.truncated;
                    if len > 0
                        && matches!(
                            chunk.stream,
                            bella_core::protocol::LogStream::Stdout
                                | bella_core::protocol::LogStream::Stderr
                        )
                    {
                        any_child_output = true;
                    }
                    cur_offset = next_end;
                    results[k] = Some(Ok(LogAppend {
                        through_offset: next_end,
                        status: if over {
                            LogAppendStatus::Truncated
                        } else {
                            LogAppendStatus::Appended
                        },
                    }));
                    committed_count = pos + 1;
                }

                if committed_count > 0 {
                    let kept_len = combined.len() as u64;
                    if kept_len > 0 {
                        if let (Some(_), Some(pw)) = (c.log_dir, run_prewritten)
                            && pw.kept_len == kept_len
                        {
                            insert_log_chunk(
                                c,
                                &meta.job_id,
                                attempt_str,
                                &first.step,
                                &stream,
                                next_offset,
                                kept_len,
                                Some(int(pw.file_offset)?),
                                None,
                                pw.stored_len,
                                pw.compressed,
                            )?;
                        } else {
                            let mut pool = self
                                .log_files
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            store(
                                c,
                                &mut pool,
                                &meta.job_id,
                                attempt_str,
                                &first.step,
                                &stream,
                                next_offset,
                                &combined,
                                false,
                            )?;
                            if c.log_dir.is_some() {
                                fallback_touched.insert(attempt_str.to_string());
                            }
                        }
                    }
                    let newly_truncated =
                        (any_over_allowance || any_producer_truncated) && !meta.log_truncated;
                    if kept_len > 0 || any_child_output || newly_truncated {
                        exec(
                            c.conn,
                            "UPDATE attempts
                             SET log_bytes = log_bytes + ?1,
                                 last_child_output_at = CASE WHEN ?2 THEN ?3 ELSE last_child_output_at END,
                                 log_truncated = CASE WHEN ?4 THEN 1 ELSE log_truncated END
                             WHERE id = ?5",
                            params![
                                int(kept_len)?,
                                any_child_output,
                                crate::db::ms(c.now),
                                newly_truncated,
                                attempt_str
                            ],
                        )?;
                    }
                    if newly_truncated {
                        emit(
                            c,
                            EntityKind::Attempt,
                            attempt_str,
                            Some(&meta.job_id),
                            "attempt.log_truncated",
                            json!({
                                "step": first.step,
                                "stream": first.stream,
                                "max_log_bytes": meta.max_log_bytes,
                                "by_producer": first_trunc_producer,
                            }),
                        )?;
                    }
                    exec(
                        c.conn,
                        "INSERT INTO log_streams (attempt_id, step, stream, next_offset, truncated)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT (attempt_id, step, stream)
                         DO UPDATE SET next_offset = excluded.next_offset, truncated = excluded.truncated",
                        params![
                            attempt_str,
                            first.step,
                            stream,
                            int(cur_offset)?,
                            stream_truncated || any_producer_truncated || any_over_allowance
                        ],
                    )?;
                }
                if let Some(pos) = overflow_at {
                    results[run[pos]] = Some(Err(LedgerError::Invalid("log offset overflow".into())));
                    for &idx in &run[pos + 1..] {
                        consumed[idx] = false;
                    }
                }
            }
            if c.log_dir.is_some() && !fallback_touched.is_empty() {
                let mut pool = self
                    .log_files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for attempt in &fallback_touched {
                    pool.flush_attempt(attempt)?;
                }
            }
            Ok(results
                .into_iter()
                .map(|r| {
                    r.unwrap_or_else(|| {
                        Err(LedgerError::Corrupt(
                            "missing batch log append result".into(),
                        ))
                    })
                })
                .collect())
        })
    }

    /// A bounded page of a job's log output, across its attempts, in the
    /// order the ledger received it.
    ///
    /// The page holds at most `limit_bytes` (default 64 KiB, capped at
    /// 1 MiB). `next_cursor` continues after it and is always present, so a
    /// reader can poll. `complete` is set once the job has finished and the
    /// page reaches the end: no further output will arrive. `truncated`
    /// says an attempt exceeded its log allowance. Text is lossy UTF-8;
    /// treat it as untrusted.
    pub fn read_logs(&self, job: &JobId, query: &LogQuery) -> Result<LogPage> {
        self.read(|c| read(c, job, query))
    }
}

/// Bytes of one step's output that a search reads: this many from the
/// start and as many from the end.
const SEARCH_BYTES: u64 = 8 * 1024 * 1024;

/// The last step one attempt printed anything in.
pub(crate) fn last_step(c: &Ctx<'_>, job: &JobId, attempt: &str) -> Result<Option<String>> {
    opt_row(
        c.conn,
        "SELECT step FROM log_chunks WHERE job_id = ?1 AND attempt_id = ?2
         ORDER BY id DESC LIMIT 1",
        params![job.as_str(), attempt],
        |row| text(row, 0),
    )
}

/// One step's output of one attempt as cleaned lines, in the order the
/// lines ended, and how many bytes in the middle were passed over.
pub(crate) fn step_lines(
    c: &Ctx<'_>,
    job: &JobId,
    attempt: &str,
    step: &str,
) -> Result<(Vec<Line>, u64)> {
    let rows = all_rows(
        c.conn,
        "SELECT id, attempt_id, step, stream, len, file_offset, data, stored_len, compressed
         FROM log_chunks
         WHERE job_id = ?1 AND step = ?2 AND attempt_id = ?3 ORDER BY id",
        params![job.as_str(), step, attempt],
        map_index_row,
    )?;
    let total: u64 = rows.iter().map(|row| row.len).sum();
    let mut files = BTreeMap::new();
    let mut lines = Vec::new();
    // An unfinished line of each stream and where it starts.
    let mut open: Vec<(LogStream, Cursor, Vec<u8>)> = Vec::new();
    let (mut position, mut skipped) = (0u64, 0u64);
    for row in &rows {
        let middle =
            position + row.len > SEARCH_BYTES && total.saturating_sub(position) > SEARCH_BYTES;
        position += row.len;
        if middle {
            skipped += row.len;
            // What follows the gap does not continue these lines.
            for (stream, cursor, bytes) in open.drain(..) {
                lines.push(line(stream, cursor, &bytes));
            }
            continue;
        }
        let bytes = read_slice(c, &mut files, row, 0, row.len)?;
        let slot = match open.iter().position(|(stream, ..)| *stream == row.stream) {
            Some(slot) => slot,
            None => {
                open.push((row.stream, Cursor::default(), Vec::new()));
                open.len() - 1
            }
        };
        let (stream, cursor, pending) = &mut open[slot];
        let mut start = 0;
        for (index, _) in bytes.iter().enumerate().filter(|(_, b)| **b == b'\n') {
            if pending.is_empty() {
                *cursor = Cursor {
                    chunk: row.id,
                    skip: start as u64,
                };
            }
            pending.extend_from_slice(&bytes[start..index]);
            lines.push(line(*stream, *cursor, pending));
            pending.clear();
            start = index + 1;
        }
        if start < bytes.len() {
            if pending.is_empty() {
                *cursor = Cursor {
                    chunk: row.id,
                    skip: start as u64,
                };
            }
            pending.extend_from_slice(&bytes[start..]);
        }
    }
    for (stream, cursor, bytes) in open {
        if !bytes.is_empty() {
            lines.push(line(stream, cursor, &bytes));
        }
    }
    Ok((lines, skipped))
}

fn line(stream: LogStream, cursor: Cursor, bytes: &[u8]) -> Line {
    Line {
        cursor: (cursor.chunk, cursor.skip),
        stream,
        text: crate::evidence::clean(&String::from_utf8_lossy(bytes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_known_vectors() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64("Zm9vYg").unwrap(), b"foob");
        assert_eq!(decode_base64("Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(decode_base64("/+8=").unwrap(), [0xff, 0xef]);
        assert_eq!(decode_base64("AAECAwQF").unwrap(), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn base64_rejects_garbage() {
        assert!(decode_base64("Zm9v!").is_none());
        assert!(decode_base64("Z").is_none());
        assert!(decode_base64("Zh==").is_none(), "non-zero padding bits");
        assert!(decode_base64("Zm 9v").is_none());
    }

    #[test]
    fn finds_unfinished_utf8_at_the_end() {
        assert_eq!(incomplete_utf8_suffix(b"abc"), 0);
        assert_eq!(incomplete_utf8_suffix("é".as_bytes()), 0);
        assert_eq!(incomplete_utf8_suffix(&"é".as_bytes()[..1]), 1);
        assert_eq!(incomplete_utf8_suffix(&"€".as_bytes()[..2]), 2);
        assert_eq!(incomplete_utf8_suffix(&"😀".as_bytes()[..3]), 3);
        assert_eq!(incomplete_utf8_suffix("😀".as_bytes()), 0);
        assert_eq!(incomplete_utf8_suffix(&[0x80, 0x80, 0x80, 0x80]), 0);
        assert_eq!(incomplete_utf8_suffix(b""), 0);
    }

    #[test]
    fn cursors_round_trip() {
        let cursor = Cursor { chunk: 42, skip: 7 };
        assert_eq!(Cursor::parse(&cursor.encode()).unwrap(), cursor);
        assert!(Cursor::parse("nope").is_err());
        assert!(Cursor::parse("1.x").is_err());
    }
}
