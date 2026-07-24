//! Streaming decompression of a single ZIP entry. The central-directory
//! parsing that locates the entry lives in the parent [`super`] module; this
//! one only turns a located entry into decompressed bytes, one bounded step at
//! a time.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::{pin, Pin};
use core::task::Poll;

use ferris_hal::AsyncStorage;
use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use super::{ZipError, IN_CHUNK, METHOD_DEFLATE, OUT_CHUNK};
use crate::book::inflate::InflatePool;

/// A resumable decoder for one ZIP entry. Each [`pump`](EntryReader::pump)
/// advances the decode by one bounded step and hands the freshly produced bytes
/// to a sink, so the driver can flush them (e.g. to the block cache on the same
/// SD card) before the next step. Holds ~44 KB for the DEFLATE window while it
/// lives — one at a time, and dropped as soon as the section is done — plus a
/// second input chunk for the #62 read-ahead.
pub struct EntryReader {
    path: String,
    /// `Some` for DEFLATE, `None` for STORE (bytes are copied through).
    inflate: Option<Box<InflateState>>,
    comp_left: u64, // compressed bytes not yet read from storage
    comp_size: u64, // the entry's whole compressed size (progress denominator)
    src: u64,       // next compressed byte offset in the file
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    out_have: u16, // valid decompressed bytes retained in `out_buf`
    out_pos: u16,  // bytes already accepted by a pausing sink
    /// Read-ahead target (#62): while the current chunk inflates, the next
    /// chunk's transfer fills this buffer; the refill then just swaps it in.
    /// Empty when the reader runs degraded (no pool buffer) or for STORE.
    ahead_buf: Vec<u8>,
    /// Valid bytes parked in `ahead_buf` (0 = nothing parked).
    ahead_have: u16,
    in_have: u16, // valid bytes in `in_buf`
    in_pos: u16,  // consumed bytes of `in_buf`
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
        // The read-ahead buffer (#62) is an optimization, not a requirement: a
        // heap too tight for the second input chunk degrades to serial
        // read-then-inflate instead of failing the book. STORE copies straight
        // through — no inflate work to hide a transfer under — so it skips the
        // buffer entirely.
        let ahead_buf = if method == METHOD_DEFLATE {
            pool.take_ahead(IN_CHUNK).unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(EntryReader {
            path,
            inflate,
            comp_left: comp_size,
            comp_size,
            src: data_start,
            in_buf,
            out_buf,
            out_have: 0,
            out_pos: 0,
            ahead_buf,
            ahead_have: 0,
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
        if !self.ahead_buf.is_empty() {
            pool.give_ahead(self.ahead_buf);
        }
    }

    /// Advance one step. Returns `Ok(true)` while more output remains,
    /// `Ok(false)` at end of entry or once `sink` returns `false`. `sink`
    /// receives the bytes produced this step (empty steps are possible while
    /// the decoder consumes input).
    ///
    /// For DEFLATE the step overlaps the *next* chunk's transfer with this
    /// chunk's inflate (#62): the read future is polled between bounded
    /// inflate sub-steps, so the SD card and DMA engine move bytes while the
    /// CPU decompresses, and a step costs ~max(transfer, inflate) instead of
    /// their sum. On a sync storage backend (the emulator) every read
    /// completes on its first poll, so the step stays deterministic.
    pub async fn pump(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        sink: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<bool, ZipError> {
        let mut stopped = false;
        let more = self
            .pump_partial(storage, &mut |chunk| {
                if sink(chunk) {
                    chunk.len()
                } else {
                    stopped = true;
                    0
                }
            })
            .await?;
        if stopped {
            self.done = true;
            self.out_pos = self.out_have;
            return Ok(false);
        }
        Ok(more)
    }

    /// Like [`pump`](Self::pump), but a sink may accept only a prefix. The
    /// untouched suffix remains borrowed from `out_buf` and is replayed on the
    /// next call, avoiding an owned copy when a parser pauses at an image.
    pub async fn pump_partial(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        sink: &mut dyn FnMut(&[u8]) -> usize,
    ) -> Result<bool, ZipError> {
        if self.out_pos < self.out_have {
            let chunk = self
                .out_buf
                .get(usize::from(self.out_pos)..usize::from(self.out_have))
                .unwrap_or(&[]);
            self.out_pos = self
                .out_pos
                .saturating_add(sink(chunk).min(chunk.len()) as u16);
            if self.out_pos < self.out_have {
                return Ok(true);
            }
            self.out_pos = 0;
            self.out_have = 0;
            return Ok(!self.done);
        }
        if self.done {
            return Ok(false);
        }
        // Refill the compressed input when the current chunk is spent: swap in
        // the chunk a previous step read ahead, or — the first chunk, a
        // degraded reader, STORE — read it directly.
        if self.in_pos == self.in_have {
            if self.ahead_have > 0 {
                core::mem::swap(&mut self.in_buf, &mut self.ahead_buf);
                self.in_have = self.ahead_have;
                self.in_pos = 0;
                self.ahead_have = 0;
            } else if self.comp_left > 0 {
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
                self.in_have = n.min(u16::MAX as usize) as u16;
                self.in_pos = 0;
                self.src += n as u64;
                self.comp_left -= n as u64;
            }
        }

        let Some(state) = self.inflate.as_mut() else {
            // STORE: hand the input chunk straight through. A pausing sink
            // leaves its suffix in place for the next call.
            let chunk = self
                .in_buf
                .get(usize::from(self.in_pos)..usize::from(self.in_have))
                .unwrap_or(&[]);
            self.in_pos = self
                .in_pos
                .saturating_add(sink(chunk).min(chunk.len()) as u16);
            if self.in_pos < self.in_have {
                return Ok(true);
            }
            self.done = self.comp_left == 0 && self.in_pos == self.in_have;
            return Ok(!self.done);
        };

        // Launch the next chunk's read before inflating this one (#62). The
        // future is polled in the loop below and *always* driven to completion
        // before this function returns — a dropped mid-transfer future is the
        // one cancellation the SD stack must not see from here.
        let want_ahead = if self.ahead_have == 0 {
            self.comp_left.min(self.ahead_buf.len() as u64) as usize
        } else {
            0 // a chunk is already parked; nowhere to put another
        };
        let ahead_dst = self.ahead_buf.get_mut(..want_ahead).unwrap_or(&mut []);
        let ahead_at = self.src;
        let path = self.path.as_str();
        let mut read_ahead = pin!(async move {
            if ahead_dst.is_empty() {
                return Ok(0); // nothing to read ahead: complete on first poll
            }
            storage.read_at(path, ahead_at, ahead_dst).await
        });
        let mut landed: Option<usize> = None;

        let mut produced = 0usize;
        let mut consumed = 0usize;
        let mut stream_end = false;
        let mut broken = false;
        loop {
            // Advance the in-flight read to its next transfer, then inflate
            // while the hardware moves bytes. (A single launch poll would only
            // start the first SPI transfer — the SD stack has many await
            // points per chunk, so it needs re-polling to keep the bus busy.)
            if landed.is_none() {
                if let Poll::Ready(n) = poll_once(read_ahead.as_mut()).await {
                    landed = Some(n?);
                }
            }
            let Some(out_room) = self.out_buf.get_mut(produced..) else {
                break; // can't happen (`produced` never exceeds the buffer)
            };
            if out_room.is_empty() {
                break; // output chunk full — the next pump drains further
            }
            // While the read is in flight, feed the decompressor a small
            // sub-slice so it comes back for the next poll quickly; once the
            // read has landed, hand over everything left in one call.
            let in_end = if landed.is_some() {
                usize::from(self.in_have)
            } else {
                usize::from(self.in_have).min(usize::from(self.in_pos) + SUB_STEP)
            };
            // Always `None`, never `Finish`: `Finish` on the first call
            // switches miniz into a one-shot mode that needs the *whole*
            // decompressed entry to fit in `out_buf` (it doesn't here —
            // chapters dwarf 8 KB), which fails and poisons the state. `None`
            // runs the streaming path, which signals `StreamEnd` from the
            // DEFLATE end-of-stream marker in the data.
            let result = inflate(
                state,
                self.in_buf
                    .get(usize::from(self.in_pos)..in_end)
                    .unwrap_or(&[]),
                out_room,
                MZFlush::None,
            );
            self.in_pos = self
                .in_pos
                .saturating_add(result.bytes_consumed.min(u16::MAX as usize) as u16);
            consumed += result.bytes_consumed;
            produced += result.bytes_written;
            match result.status {
                Ok(MZStatus::StreamEnd) => {
                    stream_end = true;
                    break;
                }
                // `Ok` and `Buf` (needs more input or output room) are both
                // served by the next iteration or the next pump. A hard error
                // means the stream is broken.
                Ok(_) | Err(MZError::Buf) => {}
                Err(_) => {
                    broken = true;
                    break;
                }
            }
            if result.bytes_consumed == 0 && result.bytes_written == 0 {
                break; // no forward progress from this input/output state
            }
            if self.in_pos == self.in_have {
                break; // chunk spent; the next pump refills
            }
        }

        // Feed this step's bytes downstream before waiting out the read — the
        // in-flight transfer keeps moving while the sink runs. A rejected
        // suffix stays in this same buffer until the next call.
        self.out_have = produced.min(u16::MAX as usize) as u16;
        self.out_pos = if produced == 0 {
            0
        } else {
            sink(self.out_buf.get(..produced).unwrap_or(&[])).min(produced) as u16
        };

        // Land the read-ahead before any return (see above). An error here is
        // a *completed* future — safe to propagate.
        let n_ahead = match landed {
            Some(n) => n,
            None => read_ahead.await?,
        };
        if want_ahead > 0 {
            // A short (or empty) landing is not an error here: `comp_left`
            // absorbs it, and a genuinely truncated file surfaces as the next
            // direct read's zero-byte `Corrupt`.
            self.ahead_have = n_ahead.min(u16::MAX as usize) as u16;
            self.src += n_ahead as u64;
            self.comp_left -= n_ahead as u64;
        }

        if stream_end {
            self.done = true;
        }
        if broken {
            return Err(ZipError::Corrupt);
        }
        // No forward progress this step. If there is unconsumed input, or no
        // more input will ever come, the stream is broken/truncated — bail
        // rather than spin. (Consuming all input with more still to read —
        // from storage or parked in the read-ahead buffer — is not a stall:
        // the next pump refills.)
        let stalled = consumed == 0 && produced == 0;
        if stalled && !(self.in_pos == self.in_have && (self.comp_left > 0 || self.ahead_have > 0))
        {
            return Err(ZipError::Corrupt);
        }
        Ok(self.out_pos < self.out_have || !self.done)
    }
}

/// Compressed bytes fed to one `inflate` call while a read is in flight —
/// small enough that the transfer gets re-polled every few hundred
/// microseconds of CPU work, large enough that per-call overhead stays noise.
const SUB_STEP: usize = 512;

/// Poll `fut` exactly once with the ambient waker, without suspending — the
/// bridge that lets [`EntryReader::pump`] advance an in-flight read between
/// inflate sub-steps. (The `poll_fn` returns `Ready` immediately, so the
/// enclosing future never parks here.)
async fn poll_once<F: Future>(mut fut: Pin<&mut F>) -> Poll<F::Output> {
    core::future::poll_fn(move |cx| Poll::Ready(fut.as_mut().poll(cx))).await
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use core::task::{Context, Waker};

    use ferris_hal::{Storage, StorageError};

    use super::super::tests::build_zip;
    use super::super::Archive;
    use super::*;
    use crate::test_support::MemStorage;

    /// Poll to completion with a noop waker: the pending-storage tests below
    /// suspend mid-op, which the one-shot `book::drive` treats as a bug.
    fn drive_async<F: Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..1_000_000 {
            if let Poll::Ready(out) = f.as_mut().poll(&mut cx) {
                return out;
            }
        }
        panic!("future did not complete");
    }

    /// Returns `Pending` `n` times before completing — makes every storage op
    /// suspend like a real SD transfer does.
    struct YieldN(u32);

    impl Future for YieldN {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 == 0 {
                Poll::Ready(())
            } else {
                self.0 -= 1;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    /// An async storage whose every op suspends `yields` times before
    /// delegating to the in-memory backend — exercises the read-ahead's
    /// in-flight polling, which the sync blanket impl (always ready on the
    /// first poll) never reaches.
    struct SlowStorage {
        inner: MemStorage,
        yields: u32,
    }

    impl AsyncStorage for SlowStorage {
        async fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
            YieldN(self.yields).await;
            Storage::read_file(&mut self.inner, path, buf)
        }

        async fn read_at(
            &mut self,
            path: &str,
            offset: u64,
            buf: &mut [u8],
        ) -> Result<usize, StorageError> {
            YieldN(self.yields).await;
            Storage::read_at(&mut self.inner, path, offset, buf)
        }

        async fn len(&mut self, path: &str) -> Result<u64, StorageError> {
            YieldN(self.yields).await;
            Storage::len(&mut self.inner, path)
        }

        async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
            YieldN(self.yields).await;
            Storage::write_file(&mut self.inner, path, bytes)
        }

        async fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
            YieldN(self.yields).await;
            Storage::append_file(&mut self.inner, path, bytes)
        }

        async fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
            YieldN(self.yields).await;
            Storage::create_dir(&mut self.inner, path)
        }

        async fn exists(&mut self, path: &str) -> bool {
            YieldN(self.yields).await;
            Storage::exists(&mut self.inner, path)
        }
    }

    /// Incompressible pseudorandom bytes, so the DEFLATE stream spans many
    /// `IN_CHUNK` reads (compressible test data collapses into one chunk and
    /// never exercises the read-ahead swap).
    fn noise(len: usize) -> Vec<u8> {
        let mut x: u32 = 0x1234_5678;
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect()
    }

    /// `build_zip` deflates odd-indexed entries; entry 1 is the target.
    fn seed_deflated(data: &[u8]) -> MemStorage {
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &build_zip(&[("pad.txt", b"x"), ("big.xhtml", data)]),
        );
        storage
    }

    fn pump_all(
        reader: &mut EntryReader,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<Vec<u8>, ZipError> {
        let mut out = Vec::new();
        loop {
            let more = drive_async(reader.pump(storage, &mut |chunk| {
                out.extend_from_slice(chunk);
                true
            }))?;
            if !more {
                return Ok(out);
            }
        }
    }

    #[test]
    fn overlapped_decode_matches_source_when_reads_land_mid_inflate() {
        // Few yields: the read-ahead lands *during* the sub-step loop, so the
        // swap path promotes a chunk that arrived while inflating.
        let data = noise(40_000);
        let mut storage = SlowStorage {
            inner: seed_deflated(&data),
            yields: 3,
        };
        let mut pool = InflatePool::new();
        let archive = drive_async(Archive::open("/book.epub", &mut storage)).expect("open");
        let mut reader =
            drive_async(archive.open_entry("big.xhtml", &mut storage, &mut pool)).expect("entry");
        assert_eq!(pump_all(&mut reader, &mut storage).expect("decode"), data);
        reader.reclaim(&mut pool);
    }

    #[test]
    fn overlapped_decode_matches_source_when_reads_outlast_inflate() {
        // Many yields: the chunk is always spent before the read lands, so
        // every step exits through the final await on the in-flight future.
        let data = noise(40_000);
        let mut storage = SlowStorage {
            inner: seed_deflated(&data),
            yields: 200,
        };
        let mut pool = InflatePool::new();
        let archive = drive_async(Archive::open("/book.epub", &mut storage)).expect("open");
        let mut reader =
            drive_async(archive.open_entry("big.xhtml", &mut storage, &mut pool)).expect("entry");
        assert_eq!(pump_all(&mut reader, &mut storage).expect("decode"), data);
        reader.reclaim(&mut pool);
    }

    #[test]
    fn degraded_reader_without_ahead_buffer_decodes_serially() {
        // A heap too tight for the second input buffer leaves `ahead_buf`
        // empty; the reader must fall back to the pre-#62 serial reads.
        let data = noise(40_000);
        let mut storage = seed_deflated(&data);
        let mut pool = InflatePool::new();
        let archive = drive_async(Archive::open("/book.epub", &mut storage)).expect("open");
        let mut reader =
            drive_async(archive.open_entry("big.xhtml", &mut storage, &mut pool)).expect("entry");
        reader.ahead_buf = Vec::new(); // simulate the failed carve
        assert_eq!(pump_all(&mut reader, &mut storage).expect("decode"), data);
        reader.reclaim(&mut pool);
    }

    #[test]
    fn truncated_file_reports_corrupt_not_hang() {
        // Cut the file mid-entry after opening: the read-ahead lands zero
        // bytes, and the next direct read must surface `Corrupt` (the ahead
        // path itself stays silent — `comp_left` absorbs the short landing).
        let data = noise(40_000);
        let mut storage = seed_deflated(&data);
        let full = {
            let mut buf = std::vec![0u8; 100_000];
            let n = Storage::read_at(&mut storage, "/book.epub", 0, &mut buf).expect("read");
            buf.truncate(n);
            buf
        };
        let mut pool = InflatePool::new();
        let archive = drive_async(Archive::open("/book.epub", &mut storage)).expect("open");
        let mut reader =
            drive_async(archive.open_entry("big.xhtml", &mut storage, &mut pool)).expect("entry");
        // Entry 1's data sits after entry 0's ~40-byte record; cutting at 6 KB
        // leaves roughly one whole chunk of it, then EOF.
        storage.seed("/book.epub", full.get(..6_000).expect("cut"));
        assert_eq!(
            pump_all(&mut reader, &mut storage).expect_err("truncated"),
            ZipError::Corrupt
        );
        reader.reclaim(&mut pool);
    }

    #[test]
    fn sink_stop_with_read_in_flight_returns_cleanly() {
        let data = noise(40_000);
        let mut storage = SlowStorage {
            inner: seed_deflated(&data),
            yields: 200, // the stop lands while a read-ahead is still pending
        };
        let mut pool = InflatePool::new();
        let archive = drive_async(Archive::open("/book.epub", &mut storage)).expect("open");
        let mut reader =
            drive_async(archive.open_entry("big.xhtml", &mut storage, &mut pool)).expect("entry");
        let more = drive_async(reader.pump(&mut storage, &mut |_| false)).expect("pump");
        assert!(!more, "sink stop ends the entry");
        let again = drive_async(reader.pump(&mut storage, &mut |_| true)).expect("pump");
        assert!(!again, "a stopped reader stays stopped");
        reader.reclaim(&mut pool);
    }

    #[test]
    fn a_partial_sink_replays_the_borrowed_output_suffix() {
        let data = noise(40_000);
        let mut storage = seed_deflated(&data);
        let mut pool = InflatePool::new();
        let archive = drive_async(Archive::open("/book.epub", &mut storage)).expect("open");
        let mut reader =
            drive_async(archive.open_entry("big.xhtml", &mut storage, &mut pool)).expect("entry");
        let mut out = Vec::new();
        loop {
            let more = drive_async(reader.pump_partial(&mut storage, &mut |chunk| {
                let accepted = chunk.len().min(73);
                out.extend_from_slice(chunk.get(..accepted).unwrap_or(&[]));
                accepted
            }))
            .expect("pump");
            if !more {
                break;
            }
        }
        assert_eq!(out, data);
        reader.reclaim(&mut pool);
    }
}
