//! Compact binary framing (`BBAT` v1) for batched small-object transfers.
//!
//! ```text
//! offset  size  field
//!      0     4  magic, the ASCII bytes "BBAT"
//!      4     1  format version, 1
//!      5     4  item count, little-endian u32
//!
//! repeated `count` times:
//!     +0    32  raw SHA-256 digest bytes
//!    +32     4  stored_len, little-endian u32
//!    +36     …  stored_len bytes of the `BOBJ` stored-object encoding
//! ```
//!
//! In `POST /objects/batch-get` responses, `stored_len == 0` indicates an
//! omitted object (absent from the store, larger than [`MAX_BATCH_OBJECT_BYTES`],
//! or excluded to keep the response within [`MAX_BATCH_BODY_BYTES`]).
//! In `POST /objects/batch-put` requests, `stored_len == 0` is invalid.

use bella_core::Digest;
use std::io::{self, Read};

/// HTTP media type for `BBAT` v1 object batches.
pub const OBJECT_BATCH_CONTENT_TYPE: &str = "application/vnd.builderella.object-batch";
/// First four bytes of every object batch frame.
pub const BATCH_MAGIC: [u8; 4] = *b"BBAT";
/// Batch wire format version written and accepted by this crate.
pub const BATCH_VERSION: u8 = 1;
/// Size of the fixed batch header (`BBAT` + version + u32 count).
pub const BATCH_HEADER_LEN: usize = 9;
/// Size of each per-entry header (32-byte digest + u32 stored length).
pub const BATCH_ENTRY_HEADER_LEN: usize = 36;
/// Maximum objects allowed in a single batch request or response.
pub const MAX_BATCH_OBJECTS: usize = 512;
/// Maximum stored (`BOBJ`) size in bytes of an object eligible for batching.
pub const MAX_BATCH_OBJECT_BYTES: u64 = 256 * 1024;
/// Maximum total HTTP body size in bytes of a single batch request or response.
pub const MAX_BATCH_BODY_BYTES: usize = 16 * 1024 * 1024;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Append the 9-byte `BBAT` v1 header with `count` items to `out`.
pub fn encode_batch_header(out: &mut Vec<u8>, count: u32) {
    out.extend_from_slice(&BATCH_MAGIC);
    out.push(BATCH_VERSION);
    out.extend_from_slice(&count.to_le_bytes());
}

/// Overwrite the `u32` item count in a previously encoded `BBAT` v1 header.
pub fn patch_batch_count(buf: &mut [u8], count: u32) -> io::Result<()> {
    if buf.len() < BATCH_HEADER_LEN {
        return Err(invalid("object batch buffer is shorter than its header"));
    }
    if buf[..4] != BATCH_MAGIC || buf[4] != BATCH_VERSION {
        return Err(invalid("not a v1 object batch header"));
    }
    if count as usize > MAX_BATCH_OBJECTS {
        return Err(invalid(format!(
            "object batch count {count} exceeds limit {MAX_BATCH_OBJECTS}"
        )));
    }
    buf[5..9].copy_from_slice(&count.to_le_bytes());
    Ok(())
}

/// Append one `(digest, payload)` entry to a `BBAT` v1 buffer.
///
/// An empty `payload` writes `stored_len == 0` (used for omitted entries in
/// `batch-get` responses).
pub fn write_batch_entry(out: &mut Vec<u8>, digest: &Digest, payload: &[u8]) -> io::Result<()> {
    let payload_len = payload.len();
    if payload_len as u64 > MAX_BATCH_OBJECT_BYTES {
        return Err(invalid(format!(
            "object batch entry length {payload_len} exceeds limit {MAX_BATCH_OBJECT_BYTES}"
        )));
    }
    let stored_len = u32::try_from(payload_len)
        .map_err(|_| invalid("object batch entry length overflows u32"))?;
    let next_len = out
        .len()
        .checked_add(BATCH_ENTRY_HEADER_LEN)
        .and_then(|n| n.checked_add(payload_len))
        .ok_or_else(|| invalid("object batch size overflow"))?;
    if next_len > MAX_BATCH_BODY_BYTES {
        return Err(invalid(format!(
            "object batch body exceeds {MAX_BATCH_BODY_BYTES}-byte limit"
        )));
    }
    out.extend_from_slice(&digest.to_bytes());
    out.extend_from_slice(&stored_len.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Append one entry by reading exactly `stored_len` bytes from `reader` directly
/// into `out` without an intermediate allocation.
///
/// On error `out` is truncated back to its original length.
pub fn write_batch_entry_from_reader<R: Read>(
    out: &mut Vec<u8>,
    digest: &Digest,
    stored_len: u32,
    reader: &mut R,
) -> io::Result<()> {
    let payload_len = stored_len as usize;
    if u64::from(stored_len) > MAX_BATCH_OBJECT_BYTES {
        return Err(invalid(format!(
            "object batch entry length {stored_len} exceeds limit {MAX_BATCH_OBJECT_BYTES}"
        )));
    }
    let start = out.len();
    let next_len = start
        .checked_add(BATCH_ENTRY_HEADER_LEN)
        .and_then(|n| n.checked_add(payload_len))
        .ok_or_else(|| invalid("object batch size overflow"))?;
    if next_len > MAX_BATCH_BODY_BYTES {
        return Err(invalid(format!(
            "object batch body exceeds {MAX_BATCH_BODY_BYTES}-byte limit"
        )));
    }
    out.reserve(BATCH_ENTRY_HEADER_LEN + payload_len);
    out.extend_from_slice(&digest.to_bytes());
    out.extend_from_slice(&stored_len.to_le_bytes());
    let payload_start = out.len();
    out.resize(payload_start + payload_len, 0);
    if let Err(err) = reader.read_exact(&mut out[payload_start..]) {
        out.truncate(start);
        return Err(err);
    }
    Ok(())
}

/// Zero-copy decoder over a `BBAT` v1 object-batch frame.
pub struct BatchDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    remaining: usize,
    allow_empty: bool,
}

impl<'a> BatchDecoder<'a> {
    /// Parse and validate the `BBAT` v1 header at the start of `data`.
    ///
    /// When `allow_empty` is `false` (for `batch-put`), any entry with
    /// `stored_len == 0` is rejected with `InvalidData`.
    pub fn new(data: &'a [u8], allow_empty: bool) -> io::Result<Self> {
        if data.len() > MAX_BATCH_BODY_BYTES {
            return Err(invalid(format!(
                "object batch body {} bytes exceeds limit {MAX_BATCH_BODY_BYTES}",
                data.len()
            )));
        }
        if data.len() < BATCH_HEADER_LEN {
            return Err(invalid("object batch is shorter than its header"));
        }
        if data[..4] != BATCH_MAGIC {
            return Err(invalid("not an object batch: bad magic"));
        }
        if data[4] != BATCH_VERSION {
            return Err(invalid(format!(
                "unsupported object batch version {}",
                data[4]
            )));
        }
        let count = u32::from_le_bytes([data[5], data[6], data[7], data[8]]) as usize;
        if count > MAX_BATCH_OBJECTS {
            return Err(invalid(format!(
                "object batch has {count} entries, limit is {MAX_BATCH_OBJECTS}"
            )));
        }
        Ok(Self {
            data,
            pos: BATCH_HEADER_LEN,
            remaining: count,
            allow_empty,
        })
    }

    /// Number of entries still to be decoded.
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Decode the next `(digest, payload)` entry, or `Ok(None)` at a clean end
    /// of frame. Trailing bytes after the last declared entry are rejected.
    pub fn next_entry(&mut self) -> io::Result<Option<(Digest, &'a [u8])>> {
        if self.remaining == 0 {
            if self.pos != self.data.len() {
                return Err(invalid("unexpected trailing bytes after object batch"));
            }
            return Ok(None);
        }
        let header_end = self
            .pos
            .checked_add(BATCH_ENTRY_HEADER_LEN)
            .ok_or_else(|| invalid("object batch entry offset overflow"))?;
        if header_end > self.data.len() {
            return Err(invalid("object batch is truncated inside an entry header"));
        }
        let mut digest_bytes = [0u8; 32];
        digest_bytes.copy_from_slice(&self.data[self.pos..self.pos + 32]);
        let stored_len = u32::from_le_bytes([
            self.data[self.pos + 32],
            self.data[self.pos + 33],
            self.data[self.pos + 34],
            self.data[self.pos + 35],
        ]);
        if stored_len == 0 && !self.allow_empty {
            return Err(invalid("object batch entry has zero length"));
        }
        if u64::from(stored_len) > MAX_BATCH_OBJECT_BYTES {
            return Err(invalid(format!(
                "object batch entry length {stored_len} exceeds limit {MAX_BATCH_OBJECT_BYTES}"
            )));
        }
        let payload_end = header_end
            .checked_add(stored_len as usize)
            .ok_or_else(|| invalid("object batch entry length overflow"))?;
        if payload_end > self.data.len() {
            return Err(invalid("object batch is truncated inside an entry payload"));
        }
        let payload = &self.data[header_end..payload_end];
        self.pos = payload_end;
        self.remaining -= 1;
        Ok(Some((Digest::from_bytes(&digest_bytes), payload)))
    }
}

/// Validate and decode an entire `BBAT` v1 frame into zero-copy `(Digest, &[u8])` entries.
pub fn decode_batch(data: &[u8], allow_empty: bool) -> io::Result<Vec<(Digest, &[u8])>> {
    let mut decoder = BatchDecoder::new(data, allow_empty)?;
    let mut entries = Vec::with_capacity(decoder.remaining());
    while let Some(entry) = decoder.next_entry()? {
        entries.push(entry);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format;
    use std::io::Cursor;

    fn bobj(content: &[u8]) -> (Digest, Vec<u8>) {
        let mut out = Cursor::new(Vec::new());
        let encoded = format::encode(&mut &content[..], &mut out, u64::MAX).unwrap();
        (encoded.digest, out.into_inner())
    }

    #[test]
    fn round_trip_valid_and_empty_batches() {
        let mut empty = Vec::new();
        encode_batch_header(&mut empty, 0);
        assert!(decode_batch(&empty, false).unwrap().is_empty());
        assert!(decode_batch(&empty, true).unwrap().is_empty());

        let (d1, p1) = bobj(b"alpha");
        let (d2, p2) = bobj(b"beta payload");
        let d3 = Digest::of_bytes(b"omitted");

        let mut buf = Vec::new();
        encode_batch_header(&mut buf, 0);
        write_batch_entry(&mut buf, &d1, &p1).unwrap();
        write_batch_entry(&mut buf, &d3, &[]).unwrap();
        write_batch_entry_from_reader(&mut buf, &d2, p2.len() as u32, &mut Cursor::new(&p2))
            .unwrap();
        patch_batch_count(&mut buf, 3).unwrap();

        let decoded = decode_batch(&buf, true).unwrap();
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], (d1, p1.as_slice()));
        assert_eq!(decoded[1], (d3, &[][..]));
        assert_eq!(decoded[2], (d2, p2.as_slice()));

        // Empty entries are rejected when `allow_empty` is false (`batch-put`).
        let err = decode_batch(&buf, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_corrupt_headers_truncation_and_trailing_bytes() {
        // Short header.
        assert_eq!(
            decode_batch(b"BBAT", true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Bad magic.
        assert_eq!(
            decode_batch(b"NOPE\x01\0\0\0\0", true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Bad version.
        assert_eq!(
            decode_batch(b"BBAT\x02\0\0\0\0", true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Trailing bytes on empty batch.
        assert_eq!(
            decode_batch(b"BBAT\x01\0\0\0\0x", true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let (d1, p1) = bobj(b"hello world");
        let mut buf = Vec::new();
        encode_batch_header(&mut buf, 1);
        write_batch_entry(&mut buf, &d1, &p1).unwrap();

        // Trailing bytes after entry.
        let mut trailing = buf.clone();
        trailing.push(0xAA);
        assert_eq!(
            decode_batch(&trailing, false).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Truncated inside payload.
        assert_eq!(
            decode_batch(&buf[..buf.len() - 1], false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Truncated inside entry header.
        assert_eq!(
            decode_batch(&buf[..BATCH_HEADER_LEN + 10], false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Declared more items than present.
        let mut wrong_count = buf.clone();
        patch_batch_count(&mut wrong_count, 2).unwrap();
        assert_eq!(
            decode_batch(&wrong_count, false).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn enforces_count_object_and_body_limits() {
        // Count above MAX_BATCH_OBJECTS.
        let mut too_many = Vec::new();
        encode_batch_header(&mut too_many, (MAX_BATCH_OBJECTS + 1) as u32);
        assert_eq!(
            decode_batch(&too_many, true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Single entry above MAX_BATCH_OBJECT_BYTES.
        let digest = Digest::of_bytes(b"oversize");
        let oversized = vec![0u8; MAX_BATCH_OBJECT_BYTES as usize + 1];
        let mut buf = Vec::new();
        encode_batch_header(&mut buf, 1);
        assert_eq!(
            write_batch_entry(&mut buf, &digest, &oversized)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        // Hand-crafted entry claiming stored_len > MAX_BATCH_OBJECT_BYTES.
        buf.extend_from_slice(&digest.to_bytes());
        buf.extend_from_slice(&(MAX_BATCH_OBJECT_BYTES as u32 + 1).to_le_bytes());
        assert_eq!(
            decode_batch(&buf, true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Body exceeding MAX_BATCH_BODY_BYTES on encode.
        let mut big = Vec::with_capacity(MAX_BATCH_BODY_BYTES);
        encode_batch_header(&mut big, 0);
        let chunk = vec![0x5Au8; MAX_BATCH_OBJECT_BYTES as usize];
        let mut count = 0u32;
        while write_batch_entry(&mut big, &digest, &chunk).is_ok() {
            count += 1;
        }
        assert!(count > 0);
        assert!(big.len() <= MAX_BATCH_BODY_BYTES);
        patch_batch_count(&mut big, count).unwrap();
        assert_eq!(decode_batch(&big, false).unwrap().len(), count as usize);

        // Body exceeding MAX_BATCH_BODY_BYTES on decode.
        let mut over_body = vec![0u8; MAX_BATCH_BODY_BYTES + 1];
        over_body[..4].copy_from_slice(&BATCH_MAGIC);
        over_body[4] = BATCH_VERSION;
        assert_eq!(
            decode_batch(&over_body, true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn write_entry_from_reader_rolls_back_on_short_read() {
        let digest = Digest::of_bytes(b"short");
        let mut buf = Vec::new();
        encode_batch_header(&mut buf, 1);
        let before = buf.len();
        let err = write_batch_entry_from_reader(&mut buf, &digest, 32, &mut Cursor::new(b"short"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(buf.len(), before);
    }
}
