//! Streaming decompression of a single ZIP entry. The central-directory
//! parsing that locates the entry lives in the parent [`super`] module; this
//! one only turns a located entry into decompressed bytes, one bounded step at
//! a time.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::AsyncStorage;
use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use super::{ZipError, IN_CHUNK, METHOD_DEFLATE, OUT_CHUNK};
use crate::book::inflate::InflatePool;

/// A resumable decoder for one ZIP entry. Each [`pump`](EntryReader::pump)
/// advances the decode by one bounded step and hands the freshly produced bytes
/// to a sink, so the driver can flush them (e.g. to the block cache on the same
/// SD card) before the next step. Holds ~44 KB for the DEFLATE window while it
/// lives — one at a time, and dropped as soon as the section is done.
pub struct EntryReader {
    path: String,
    /// `Some` for DEFLATE, `None` for STORE (bytes are copied through).
    inflate: Option<Box<InflateState>>,
    comp_left: u64, // compressed bytes not yet read from storage
    comp_size: u64, // the entry's whole compressed size (progress denominator)
    src: u64,       // next compressed byte offset in the file
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    in_have: usize, // valid bytes in `in_buf`
    in_pos: usize,  // consumed bytes of `in_buf`
    done: bool,
}

impl EntryReader {
    /// Build a reader for an entry whose method and data location have already
    /// been resolved from the central directory. `method` must be STORE or
    /// DEFLATE (the caller rejects everything else). Allocates the decode
    /// buffers — and, for DEFLATE, probes that the ~44 KB inflate window fits —
    /// fallibly, so an out-of-memory book is an error, not a panic.
    pub fn new(
        path: String,
        method: u16,
        comp_size: u64,
        data_start: u64,
        pool: &mut InflatePool,
    ) -> Result<Self, ZipError> {
        // The DEFLATE window is the decode's largest allocation (~44 KB) —
        // borrowed from the build's pool so back-to-back sections reuse one
        // window instead of re-carving the heap (see `book::inflate`).
        let inflate = if method == METHOD_DEFLATE {
            Some(pool.take(DataFormat::Raw).ok_or(ZipError::OutOfMemory)?)
        } else {
            None
        };
        // Decode buffers come from the pool too: re-carving them per section
        // open needed a fresh contiguous 8 KB from a heap the build has
        // already fragmented, which deterministically failed mid-book.
        let (in_buf, out_buf) = pool
            .take_bufs(IN_CHUNK, OUT_CHUNK)
            .ok_or(ZipError::OutOfMemory)?;
        Ok(EntryReader {
            path,
            inflate,
            comp_left: comp_size,
            comp_size,
            src: data_start,
            in_buf,
            out_buf,
            in_have: 0,
            in_pos: 0,
            done: false,
        })
    }

    /// How far the entry's *compressed input* has been consumed, as
    /// `(consumed, total)` bytes — DEFLATE consumption tracks output closely
    /// enough to drive a smooth progress percentage.
    pub fn progress(&self) -> (u64, u64) {
        (self.comp_size - self.comp_left, self.comp_size)
    }

    /// Hand the DEFLATE window and decode buffers back to the pool for the
    /// next reader (a STOREd entry's reader has no window to give).
    /// Deliberately consuming: a reclaimed reader cannot pump again.
    pub fn reclaim(self, pool: &mut InflatePool) {
        if let Some(state) = self.inflate {
            pool.give(state);
        }
        pool.give_bufs(self.in_buf, self.out_buf);
    }

    /// Advance one step. Returns `Ok(true)` while more output remains,
    /// `Ok(false)` at end of entry or once `sink` returns `false`. `sink`
    /// receives the bytes produced this step (empty steps are possible while
    /// the decoder consumes input).
    pub async fn pump(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        sink: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<bool, ZipError> {
        if self.done {
            return Ok(false);
        }
        // Refill the compressed input when the current chunk is spent.
        if self.in_pos == self.in_have && self.comp_left > 0 {
            let want = self.comp_left.min(self.in_buf.len() as u64) as usize;
            // `want <= in_buf.len()`, so this is the whole prefix; `.get_mut`
            // keeps the read in bounds.
            let Some(dst) = self.in_buf.get_mut(..want) else {
                return Err(ZipError::Corrupt);
            };
            let n = storage.read_at(&self.path, self.src, dst).await?;
            if n == 0 {
                return Err(ZipError::Corrupt); // truncated compressed data
            }
            self.in_have = n;
            self.in_pos = 0;
            self.src += n as u64;
            self.comp_left -= n as u64;
        }

        let Some(state) = self.inflate.as_mut() else {
            // STORE: copy the input chunk straight through. `in_pos <= in_have <=
            // in_buf.len()`, so an empty fallback can't happen; it never panics.
            let chunk = self.in_buf.get(self.in_pos..self.in_have).unwrap_or(&[]);
            self.in_pos = self.in_have;
            self.done = self.comp_left == 0 && self.in_pos == self.in_have;
            let keep_going = sink(chunk);
            return Ok(keep_going && !self.done);
        };

        // Always `None`, never `Finish`: `Finish` on the first call switches
        // miniz into a one-shot mode that needs the *whole* decompressed entry
        // to fit in `out_buf` (it doesn't here — chapters dwarf 8 KB), which
        // fails and poisons the state. `None` runs the streaming path, which
        // signals `StreamEnd` from the DEFLATE end-of-stream marker in the data.
        let result = inflate(
            state,
            self.in_buf.get(self.in_pos..self.in_have).unwrap_or(&[]),
            &mut self.out_buf,
            MZFlush::None,
        );
        self.in_pos += result.bytes_consumed;
        let produced = result.bytes_written;
        if produced > 0 && !sink(self.out_buf.get(..produced).unwrap_or(&[])) {
            self.done = true; // downstream asked to stop
            return Ok(false);
        }

        match result.status {
            Ok(MZStatus::StreamEnd) => {
                self.done = true;
                return Ok(false);
            }
            // `Ok` and `Buf` (needs more input or output room) are both served
            // by the next pump: output was drained above, input refills at the
            // top. A hard error means the stream is broken.
            Ok(_) | Err(MZError::Buf) => {}
            Err(_) => return Err(ZipError::Corrupt),
        }

        // No forward progress this step. If there is unconsumed input, or no
        // more input will ever come, the stream is broken/truncated — bail
        // rather than spin. (Consuming all input with more still to read is not
        // a stall: the next pump refills.)
        let stalled = result.bytes_consumed == 0 && produced == 0;
        if stalled && !(self.in_pos == self.in_have && self.comp_left > 0) {
            return Err(ZipError::Corrupt);
        }
        Ok(true)
    }
}
