//! One fixed heap region managed by the firmware's exact allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use linked_list_allocator::Heap;

use crate::registry;

/// A fixed-size heap region managed by the same first-fit allocator (same
/// crate, same version) the firmware's 256 KB heap runs. Created once per
/// opted-in thread by [`limit_thread`](crate::limit_thread); leaked for the
/// process lifetime so a pointer allocated from it can always be returned to
/// it, whenever it drops.
pub struct Arena {
    pub(crate) bottom: usize,
    pub(crate) top: usize,
    heap: Mutex<Heap>,
    /// Sum of live *layout* bytes (excludes allocator headers/rounding).
    live: AtomicUsize,
    /// High-water mark of [`live`](Self::live).
    peak: AtomicUsize,
    /// High-water mark of [`Heap::used`] — includes headers and rounding, the
    /// number the device's `heap_free=` log line is the complement of.
    used_peak: AtomicUsize,
    /// Allocations the first-fit heap refused (each returned null; fallible
    /// callers degrade, infallible ones abort the process).
    refused: AtomicUsize,
}

// SAFETY: every access to the inner `Heap` (a raw-pointer free list) is
// serialized by the `Mutex`, and the region it manages is leaked — it outlives
// every allocation handed out of it.
unsafe impl Sync for Arena {}
unsafe impl Send for Arena {}

impl Arena {
    pub(crate) fn create(size: usize) -> &'static Arena {
        // The region comes straight from the system allocator (not the
        // interposer) and is intentionally leaked: arena-owned pointers must
        // stay returnable for the whole process. 256 KB per opted-in test is
        // noise on a host.
        let layout = Layout::from_size_align(size, 64).expect("arena layout");
        // SAFETY: `layout` has non-zero size.
        let region = unsafe { System.alloc(layout) };
        assert!(!region.is_null(), "arena region allocation failed");
        let mut heap = Heap::empty();
        // SAFETY: `region` is a fresh, exclusively-owned, never-freed block of
        // `size` bytes.
        unsafe { heap.init(region, size) };
        let arena = Box::leak(Box::new(Arena {
            bottom: region as usize,
            top: region as usize + size,
            heap: Mutex::new(heap),
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            used_peak: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
        }));
        registry::register(arena);
        arena
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Heap> {
        match self.heap.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub(crate) fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut heap = self.lock();
        match heap.allocate_first_fit(layout) {
            Ok(p) => {
                let live = self.live.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
                self.peak.fetch_max(live, Ordering::Relaxed);
                self.used_peak.fetch_max(heap.used(), Ordering::Relaxed);
                p.as_ptr()
            }
            Err(()) => {
                self.refused.fetch_add(1, Ordering::Relaxed);
                ptr::null_mut()
            }
        }
    }

    /// # Safety
    /// `ptr` must have been returned by [`Self::alloc`] on this arena with
    /// this `layout` and not yet deallocated.
    pub(crate) unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let mut heap = self.lock();
        // SAFETY: forwarded caller contract.
        unsafe { heap.deallocate(NonNull::new_unchecked(ptr), layout) };
        self.live.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    /// Total arena capacity in bytes.
    pub fn size(&self) -> usize {
        self.top - self.bottom
    }

    /// Bytes the allocator currently accounts as used (headers included) —
    /// the complement of the firmware's `heap_free=` number.
    pub fn used(&self) -> usize {
        self.lock().used()
    }

    /// Bytes the allocator currently accounts as free.
    pub fn free(&self) -> usize {
        self.lock().free()
    }

    /// Live layout bytes (no headers) — comparable to the older counting
    /// tests' `LIVE`.
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// High-water mark of [`Self::live`].
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    /// High-water mark of [`Self::used`] (headers included).
    pub fn used_peak(&self) -> usize {
        self.used_peak.load(Ordering::Relaxed)
    }

    /// How many allocations the heap refused so far. Non-zero with a passing
    /// test means fallible paths absorbed real pressure — the graceful
    /// degradation the device depends on.
    pub fn refused(&self) -> usize {
        self.refused.load(Ordering::Relaxed)
    }

    /// The largest single allocation the heap would satisfy right now
    /// (1-byte alignment), found by probing — allocate-then-free leaves the
    /// free list as it was. This is the number fragmentation actually
    /// destroys: `free()` can be huge while this is tiny.
    pub fn largest_free_block(&self) -> usize {
        let mut heap = self.lock();
        let (mut lo, mut hi) = (0usize, heap.free());
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let layout = Layout::from_size_align(mid, 1).expect("probe layout");
            match heap.allocate_first_fit(layout) {
                Ok(p) => {
                    // SAFETY: just allocated with this exact layout.
                    unsafe { heap.deallocate(p, layout) };
                    lo = mid;
                }
                Err(()) => hi = mid - 1,
            }
        }
        lo
    }

    /// One-line stats summary for test output.
    pub fn report(&self) -> String {
        format!(
            "arena size={} used={} free={} largest_free={} live={} peak(live)={} peak(used)={} refused={}",
            self.size(),
            self.used(),
            self.free(),
            self.largest_free_block(),
            self.live(),
            self.peak(),
            self.used_peak(),
            self.refused(),
        )
    }
}
