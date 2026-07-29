//! A build-lifetime pool of DEFLATE decompressor windows.
//!
//! The `InflateState` behind every streaming decode is the device heap's
//! largest recurring allocation: ~44 KB, of which 32 KB is the DEFLATE
//! spec's mandatory back-reference dictionary. Allocating one per section
//! and per image — thousands of times across a build — repeatedly carves
//! and re-carves the ~250 KB heap until the free list is too fragmented to
//! hand out the next contiguous window, which killed every deep-restore
//! decode of a chart-heavy book on device (an `OutOfMemory` at a section
//! open with ~50 KB of *scattered* free bytes).
//!
//! The pool keeps up to [`SLOTS`] windows alive for the build's lifetime:
//! [`take`](InflatePool::take) hands out a reset window (allocating only
//! when the pool is empty — in practice once, early, while the heap is
//! still whole), and [`give`](InflatePool::give) reclaims it at each
//! reader's natural end. A window that misses its `give` (an abandoned
//! error path) is merely deallocated and re-created on the next `take` —
//! degraded, never leaked, never wrong.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, Ordering};

use miniz_oxide::inflate::stream::InflateState;
use miniz_oxide::DataFormat;

use super::image::jpeg::JpegBuild;

/// Windows kept warm. One: the section reader and the image source never
/// coexist (the reader retires before the image drain), so a single warm
/// window serves the high-frequency takes — every section open, every
/// image source — allocation-free. The *second* window of the rare
/// genuinely-nested case (a DEFLATEd image entry feeding a PNG's own zlib
/// stream) allocates transiently instead: retaining two permanently
/// starved the rest of the decode (measured 9 KB free on device — JPEG
/// row buffers and image loads all failing) for a case that occurs once
/// per compressed-PNG image.
const SLOTS: usize = 1;

/// See the module docs. One per [`Builder`](crate::book::Builder), dropped
/// with it, so the windows never dent the reading-time image budget.
#[derive(Default)]
pub struct InflatePool {
    slots: [Option<Box<InflateState>>; SLOTS],
    /// One entry reader's decode buffers (compressed-in, inflated-out), kept
    /// warm for the same reason as the window: every section open re-carved
    /// a fresh 4 KB + 8 KB pair, and mid-build the fragmented heap
    /// deterministically had no 8 KB hole left — every retry of a
    /// stylesheet-heavy book died at the same slice (`alloc_site=2`,
    /// 27 KB free, no contiguous 8 KB).
    bufs: Option<(Vec<u8>, Vec<u8>)>,
    /// The entry reader's read-ahead input buffer (#62): a second
    /// compressed-input chunk the SD/DMA transfer fills *while* the current
    /// chunk inflates. Warmed alongside the pair above — carved mid-build it
    /// would meet the same fragmented heap.
    ahead: Option<Vec<u8>>,
    /// The build's record buffer, kept warm across build attempts: every
    /// retry re-created its `Builder`, whose fresh `RECORD_CAPACITY` reserve
    /// asked the shredded mid-book heap for one contiguous ~20 KB block and
    /// deterministically failed (`alloc_site=12`, ~106 KB free-but-scattered).
    records: Option<Vec<u8>>,
    /// A warmed, empty JPEG build box (see [`JpegBuild`] type docs): its
    /// inline Huffman/quant tables make it the ~4.4 KB the tracer pinned as
    /// the trough's fatal per-image allocation. One image build is alive at a
    /// time, so a single spare serves every JPEG job — [`take`]d, overwritten
    /// in place by `begin`, and reset-and-[`give`]n back at the job's end.
    /// The pool only holds the storage; the resident-image buffers are freed
    /// before give-back.
    ///
    /// [`take`]: Self::take_jpeg_build
    /// [`give`]: Self::give_jpeg_build
    image_build: Option<Box<JpegBuild>>,
}

impl InflatePool {
    pub fn new() -> Self {
        Self {
            slots: [None],
            bufs: None,
            ahead: None,
            records: None,
            image_build: None,
        }
    }

    /// The warmed JPEG build box, if one is parked — an empty placeholder the
    /// caller overwrites in place (reusing its ~4.4 KB storage) before
    /// stepping. `None` when none is warmed yet or one is already out on a job.
    pub(crate) fn take_jpeg_build(&mut self) -> Option<Box<JpegBuild>> {
        self.image_build.take()
    }

    /// Return the JPEG build box for the next job. The caller resets it to
    /// [`JpegBuild::empty`] first, so the pool never holds a finished image's
    /// resident buffers between jobs. A second give (the pool already holds
    /// one) just drops the extra.
    pub(crate) fn give_jpeg_build(&mut self, build: Box<JpegBuild>) {
        if self.image_build.is_none() {
            self.image_build = Some(build);
        }
    }

    /// Allocate the window, decode buffers, and record buffer now, while the
    /// heap is whole, and park them in the pool. Called once when a reading
    /// session begins — after the heap fragments, these session-lifetime
    /// blocks can no longer be carved reliably. Best-effort: a failed warm
    /// leaves the lazy paths to try (and cleanly fail) later.
    pub fn warm(&mut self, record_cap: usize, in_len: usize, out_len: usize) {
        if let Some(state) = self.take(DataFormat::Raw) {
            self.give(state);
        }
        if let Some((in_buf, out_buf)) = self.take_bufs(in_len, out_len) {
            self.give_bufs(in_buf, out_buf);
        }
        if let Some(ahead) = self.take_ahead(in_len) {
            self.give_ahead(ahead);
        }
        if let Some(records) = self.take_records(record_cap) {
            self.give_records(records);
        }
    }

    /// An empty record buffer with at least `cap` capacity, reused from the
    /// pool or freshly (and fallibly) reserved.
    pub fn take_records(&mut self, cap: usize) -> Option<Vec<u8>> {
        if let Some(mut records) = self.records.take() {
            if records.capacity() >= cap {
                records.clear();
                return Some(records);
            }
        }
        mark_sized(12, cap);
        let mut records = Vec::new();
        records.try_reserve(cap).ok()?;
        Some(records)
    }

    /// Return the record buffer for the next build attempt.
    pub fn give_records(&mut self, records: Vec<u8>) {
        if self.records.is_none() {
            self.records = Some(records);
        }
    }

    /// A ready `(in, out)` decode-buffer pair of the requested sizes, reused
    /// or freshly (and fallibly) allocated. Sizes are exact: a pooled pair of
    /// the wrong shape (never happens today — all readers use the same
    /// constants) is dropped and re-made.
    pub fn take_bufs(&mut self, in_len: usize, out_len: usize) -> Option<(Vec<u8>, Vec<u8>)> {
        if let Some((in_buf, out_buf)) = self.bufs.take() {
            if in_buf.len() == in_len && out_buf.len() == out_len {
                return Some((in_buf, out_buf));
            }
        }
        let make = |len: usize| {
            mark_sized(1, len);
            let mut buf: Vec<u8> = Vec::new();
            buf.try_reserve_exact(len).ok()?;
            buf.resize(len, 0);
            Some(buf)
        };
        Some((make(in_len)?, make(out_len)?))
    }

    /// Return a decode-buffer pair for the next reader.
    pub fn give_bufs(&mut self, in_buf: Vec<u8>, out_buf: Vec<u8>) {
        if self.bufs.is_none() {
            self.bufs = Some((in_buf, out_buf));
        }
    }

    /// A ready read-ahead input buffer of exactly `len` bytes, reused from the
    /// pool or freshly (and fallibly) allocated. `None` degrades the reader to
    /// serial read-then-inflate — never an error.
    pub fn take_ahead(&mut self, len: usize) -> Option<Vec<u8>> {
        if let Some(buf) = self.ahead.take() {
            if buf.len() == len {
                return Some(buf);
            }
        }
        mark_sized(1, len);
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(len).ok()?;
        buf.resize(len, 0);
        Some(buf)
    }

    /// Return the read-ahead buffer for the next reader. An empty buffer (a
    /// reader that ran degraded) is dropped, never parked — a parked zero-length
    /// buffer would silently disable read-ahead for every later reader.
    pub fn give_ahead(&mut self, buf: Vec<u8>) {
        if self.ahead.is_none() && !buf.is_empty() {
            self.ahead = Some(buf);
        }
    }

    /// A ready window in `format`, reused from the pool or freshly (and
    /// fallibly) allocated. `None` = the heap cannot hold one right now —
    /// callers surface their own out-of-memory error.
    pub fn take(&mut self, format: DataFormat) -> Option<Box<InflateState>> {
        if let Some(state) = self.take_warm(format) {
            return Some(state);
        }
        mark_sized(1, core::mem::size_of::<InflateState>());
        new_inflate(format)
    }

    fn take_warm(&mut self, format: DataFormat) -> Option<Box<InflateState>> {
        for slot in &mut self.slots {
            if let Some(mut state) = slot.take() {
                state.reset(format);
                return Some(state);
            }
        }
        None
    }

    /// Return a window for reuse. With every slot full (can't happen with
    /// the current two concurrent users, but harmless) it simply deallocates.
    pub fn give(&mut self, state: Box<InflateState>) {
        for slot in &mut self.slots {
            if slot.is_none() {
                *slot = Some(state);
                return;
            }
        }
    }
}

// Keep the large constructor out of `take`'s frame: most calls reuse the warm
// slot from a much deeper decoder stack.
#[inline(never)]
fn new_inflate(format: DataFormat) -> Option<Box<InflateState>> {
    // `new_boxed` constructs this ~44 KiB value in place. Preflight the same
    // global allocation first so its otherwise-infallible API remains
    // recoverable on the fragmented device heap.
    let allocation = allocator_api2::boxed::Box::<InflateState>::try_new_uninit().ok()?;
    drop(allocation);
    Some(InflateState::new_boxed(format))
}

/// The last big-allocation site attempted (see [`mark`]) — read by the
/// `status` debug dump so an `OutOfMemory` death names its own site instead
/// of being guessed at. 0 = none yet.
pub(crate) static LAST_BIG_ALLOC: AtomicU8 = AtomicU8::new(0);

/// The byte size that site asked for (u32 is plenty on a 256 KB heap).
pub(crate) static LAST_BIG_ALLOC_SIZE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Stamp `site` as the big allocation about to be attempted. Sites:
/// 1 pool allocation (window or decode-buf, told apart by size),
/// 2 zip-reader-bufs, 3 image-source-bufs, 4 png-inflater-bufs,
/// 5 gray-writer, 6 row-assembler, 7 emitter-record, 9 image-load,
/// 10 jpeg-tables, 12 builder-records; failure-point stamps: 20 opf-parser-oom,
/// 21 spine-reserve, 22 emphasis-oom, 25 zip-reserve, 30 emitter-carry,
/// 31 emitter-block-text, 32 emitter-split-tail, 33 record-encode,
/// 34 utf8-carry, 35 shared-emphasis.
pub(crate) fn mark(site: u8) {
    LAST_BIG_ALLOC.store(site, Ordering::Relaxed);
    // Size unknown for this site: zero it so `status` can't pair this stamp
    // with a stale size from an earlier sized one.
    LAST_BIG_ALLOC_SIZE.store(0, Ordering::Relaxed);
}

/// [`mark`], with the requested byte size recorded alongside.
pub(crate) fn mark_sized(site: u8, size: usize) {
    LAST_BIG_ALLOC.store(site, Ordering::Relaxed);
    LAST_BIG_ALLOC_SIZE.store(size as u32, Ordering::Relaxed);
}

/// The size the last stamped site asked for.
pub(crate) fn last_marked_size() -> u32 {
    LAST_BIG_ALLOC_SIZE.load(Ordering::Relaxed)
}

/// The last stamped site (for the `status` dump).
pub(crate) fn last_marked() -> u8 {
    LAST_BIG_ALLOC.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use core::alloc::Layout;

    use super::*;
    use crate::book::epub::tests::with_refused_layout;

    #[test]
    fn inflate_box_allocation_failure_is_recoverable() {
        let mut pool = InflatePool::new();
        let (state, refused) =
            with_refused_layout(Layout::new::<InflateState>(), || pool.take(DataFormat::Raw));

        assert!(refused, "test allocator did not see the inflate layout");
        assert!(state.is_none());
    }
}
