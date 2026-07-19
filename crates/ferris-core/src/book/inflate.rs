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

/// Windows kept warm. Two covers the worst genuine nesting: a DEFLATEd
/// image entry (the ZIP stream) feeding a PNG's own zlib stream. The
/// section reader never coexists with those — its window is given back
/// when the section's text finishes, before the image drain.
const SLOTS: usize = 2;

/// See the module docs. One per [`Builder`](crate::book::Builder), dropped
/// with it, so the windows never dent the reading-time image budget.
pub(crate) struct InflatePool {
    slots: [Option<Box<InflateState>>; SLOTS],
}

impl InflatePool {
    pub fn new() -> Self {
        Self {
            slots: [None, None],
        }
    }

    /// A ready window in `format`, reused from the pool or freshly (and
    /// fallibly) allocated. `None` = the heap cannot hold one right now —
    /// callers surface their own out-of-memory error.
    pub fn take(&mut self, format: DataFormat) -> Option<Box<InflateState>> {
        for slot in &mut self.slots {
            if let Some(mut state) = slot.take() {
                state.reset(format);
                return Some(state);
            }
        }
        // Probe fallibly before the infallible `new_boxed`, so an
        // out-of-memory stays an error, not a panic. Dropping the probe
        // leaves a same-size hole the allocator immediately reuses.
        mark(1);
        let mut probe: Vec<u8> = Vec::new();
        probe
            .try_reserve_exact(core::mem::size_of::<InflateState>())
            .ok()?;
        drop(probe);
        Some(InflateState::new_boxed(format))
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

/// The last big-allocation site attempted (see [`mark`]) — read by the
/// `status` debug dump so an `OutOfMemory` death names its own site instead
/// of being guessed at. 0 = none yet.
pub(crate) static LAST_BIG_ALLOC: AtomicU8 = AtomicU8::new(0);

/// Stamp `site` as the big allocation about to be attempted. Sites:
/// 1 pool-window, 2 zip-reader-bufs, 3 image-source-bufs, 4 png-inflater-bufs,
/// 5 gray-writer, 6 row-assembler, 7 emitter-record, 9 image-load,
/// 10 jpeg-tables, 12 builder-records.
pub(crate) fn mark(site: u8) {
    LAST_BIG_ALLOC.store(site, Ordering::Relaxed);
}

/// The last stamped site (for the `status` dump).
pub(crate) fn last_marked() -> u8 {
    LAST_BIG_ALLOC.load(Ordering::Relaxed)
}
