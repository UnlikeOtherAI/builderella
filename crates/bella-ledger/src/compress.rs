//! Fast thread-local zstd compression/decompression for deduplicated specs and
//! log chunks.

use crate::{LedgerError, Result};
use std::cell::RefCell;

const LEVEL: i32 = 1;
const MAX_DECOMPRESSED_SPEC: usize = 32 * 1024 * 1024;
const MAX_DECOMPRESSED_LOG: usize = 16 * 1024 * 1024;

thread_local! {
    static COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> = const { RefCell::new(None) };
    static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

pub(crate) fn compress(input: &[u8]) -> Result<Vec<u8>> {
    COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(
                zstd::bulk::Compressor::new(LEVEL)
                    .map_err(|e| LedgerError::Corrupt(format!("zstd compressor init: {e}")))?,
            );
        }
        slot.as_mut()
            .expect("compressor initialized")
            .compress(input)
            .map_err(|e| LedgerError::Corrupt(format!("zstd compress failed: {e}")))
    })
}

pub(crate) fn decompress_with_limit(input: &[u8], limit: usize) -> Result<Vec<u8>> {
    DECOMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(
                zstd::bulk::Decompressor::new()
                    .map_err(|e| LedgerError::Corrupt(format!("zstd decompressor init: {e}")))?,
            );
        }
        slot.as_mut()
            .expect("decompressor initialized")
            .decompress(input, limit)
            .map_err(|e| LedgerError::Corrupt(format!("zstd decompress failed: {e}")))
    })
}

pub(crate) fn decompress_spec(input: &[u8]) -> Result<Vec<u8>> {
    decompress_with_limit(input, MAX_DECOMPRESSED_SPEC)
}

pub(crate) fn decompress_log(input: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let limit = expected_len.clamp(64, MAX_DECOMPRESSED_LOG);
    decompress_with_limit(input, limit)
}
