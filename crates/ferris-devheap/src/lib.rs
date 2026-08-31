//! Host-side replica of the device heap, for the emulator's memory tests.
//!
//! The firmware's global allocator is `esp_alloc::heap_allocator!(size: 256 *
//! 1024)` with the default `LLFF` algorithm — a thin passthrough over
//! [`linked_list_allocator`]'s first-fit [`Heap`] managing one contiguous
//! region (`esp-alloc`'s `src/heap/llff.rs` adds no policy of its own, and its
//! `GlobalAlloc` impl keeps the default `realloc`/`alloc_zeroed`, i.e.
//! alloc-copy-dealloc). That crate is pure, target-independent Rust, so the
//! same allocator — pinned to the same version — can manage a fixed-size arena
//! on the host: real first-fit splitting, real hole merging, real
//! fragmentation, instead of the byte-counting approximations the older
//! memory tests use.
//!
//! # How it routes
//!
//! [`Interposer`] is a process-global allocator (installed per test binary via
//! [`install_global!`]) that forwards everything to the system allocator by
//! default, so harnesses, `std`, and test code are unaffected. Allocations are
//! rerouted into a thread's device arena only while ALL of these hold:
//!
//! - the thread opted in with [`limit_thread`] (tests that don't, never touch
//!   an arena — the interposer is a pure passthrough for them);
//! - a [`device_scope`] guard is live (the emulator holds one around every
//!   call into the app core, so exactly the allocations that would hit the
//!   device heap are rerouted);
//! - no [`exempt`] guard is live (host-only modelling inside app turns — the
//!   emulated panel's frame recorder, host storage internals — opts back out;
//!   on the device those are hardware or static `heapless` buffers, not heap).
//!
//! Deallocation and `realloc` route by *pointer ownership* (an address range
//! check against every registered arena, exactly the trick `esp-alloc`'s
//! `try_deallocate` uses), so objects allocated inside a scope and dropped
//! outside — or the reverse — are always returned to the heap they came from.
//!
//! An arena allocation the first-fit heap refuses returns null, just like the
//! device: an *infallible* caller then aborts the process with the failing
//! size in the message (the test fails naming the culprit — the class of bug
//! that shows on hardware as a silent freeze, #53), while `try_reserve`-style
//! fallible paths see the refusal and must degrade gracefully.
//!
//! # Fidelity caveats
//!
//! - The host is 64-bit; the device is 32-bit. Free-list hole headers are
//!   16 bytes here vs 8 there, and pointer-dense structures can cost up to 2×.
//!   Byte buffers — framebuffer, inflate windows, page buffers, the dominant
//!   costs — are identical. A host arena of the device's size is therefore a
//!   *stricter* gate than the device itself; see
//!   [`DEVICE_HEAP_BYTES`]/[`POINTER_WIDTH_HEADROOM`].
//! - Stack use is not modelled, and structs embedded by value in the harness
//!   (e.g. the `App` struct itself inside `Emulator`) don't occupy the arena —
//!   only what the app *heap-allocates* does, which on the device is where the
//!   fragmentation deaths lived.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::Mutex;

use linked_list_allocator::Heap;

/// The device heap size: `esp_alloc::heap_allocator!(size: 256 * 1024)` in
/// `firmware/src/main.rs` (the stable ceiling, learned the hard way — see the
/// comment there).
pub const DEVICE_HEAP_BYTES: usize = 256 * 1024;

/// Extra arena headroom a 64-bit host test may add on top of
/// [`DEVICE_HEAP_BYTES`] to compensate for doubled pointers and free-list
/// headers *when a scenario is known to fit on real hardware but trips the
/// same-size host arena*. Prefer the unpadded size — it is the stricter,
/// honest gate — and treat needing this as a signal worth investigating.
pub const POINTER_WIDTH_HEADROOM: usize = 32 * 1024;

/// Installs [`Interposer`] as the binary's `#[global_allocator]`. Call once at
/// the top of a test file (each integration test is its own binary).
#[macro_export]
macro_rules! install_global {
    () => {
        #[global_allocator]
        static FERRIS_DEVHEAP_INTERPOSER: $crate::Interposer = $crate::Interposer::new();
    };
}

// ---------------------------------------------------------------------------
// Arena: one fixed region managed by the firmware's exact allocator.
// ---------------------------------------------------------------------------

/// A fixed-size heap region managed by the same first-fit allocator (same
/// crate, same version) the firmware's 256 KB heap runs. Created once per
/// opted-in thread by [`limit_thread`]; leaked for the process lifetime so a
/// pointer allocated from it can always be returned to it, whenever it drops.
pub struct Arena {
    bottom: usize,
    top: usize,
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
    fn create(size: usize) -> &'static Arena {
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
        register(arena);
        arena
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Heap> {
        match self.heap.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn alloc(&self, layout: Layout) -> *mut u8 {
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
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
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

// ---------------------------------------------------------------------------
// Registry: which addresses belong to which arena (for dealloc routing).
// ---------------------------------------------------------------------------

const MAX_ARENAS: usize = 512;
static ARENAS: [AtomicPtr<Arena>; MAX_ARENAS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS];
static ARENA_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Cheap reject window on the dealloc hot path: the vast majority of pointers
/// (system-heap ones) fall outside [lo, hi) and skip the registry scan.
static WINDOW_LO: AtomicUsize = AtomicUsize::new(usize::MAX);
static WINDOW_HI: AtomicUsize = AtomicUsize::new(0);

fn register(arena: &'static Arena) {
    WINDOW_LO.fetch_min(arena.bottom, Ordering::Relaxed);
    WINDOW_HI.fetch_max(arena.top, Ordering::Relaxed);
    let slot = ARENA_COUNT.load(Ordering::Relaxed);
    assert!(slot < MAX_ARENAS, "too many device arenas in one process");
    ARENAS[slot].store(arena as *const _ as *mut _, Ordering::Release);
    // Publish after the slot write: readers Acquire the count, then read the
    // slot with the arena visible.
    ARENA_COUNT.store(slot + 1, Ordering::Release);
}

fn owner_of(addr: usize) -> Option<&'static Arena> {
    if addr < WINDOW_LO.load(Ordering::Relaxed) || addr >= WINDOW_HI.load(Ordering::Relaxed) {
        return None;
    }
    let count = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
    for slot in &ARENAS[..count] {
        // SAFETY: a published slot holds a leaked (&'static) arena.
        if let Some(arena) = unsafe { slot.load(Ordering::Relaxed).as_ref() } {
            if addr >= arena.bottom && addr < arena.top {
                return Some(arena);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Per-thread routing state.
// ---------------------------------------------------------------------------

thread_local! {
    /// This thread's arena, once it opted in via [`limit_thread`].
    static THREAD_ARENA: Cell<*const Arena> = const { Cell::new(ptr::null()) };
    /// Depth of live [`device_scope`] guards.
    static DEVICE_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// Depth of live [`exempt`] guards.
    static EXEMPT_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Bind a fresh device arena of `size` bytes to the calling thread. From now
/// on, allocations this thread makes under a [`device_scope`] (and not under
/// [`exempt`]) come from that arena. One arena per thread; the returned handle
/// is `'static` for post-run assertions. Each `#[test]` runs on its own
/// thread, so parallel tests get independent arenas.
pub fn limit_thread(size: usize) -> &'static Arena {
    THREAD_ARENA.with(|cell| {
        assert!(
            cell.get().is_null(),
            "this thread already has a device arena"
        );
        let arena = Arena::create(size);
        cell.set(arena);
        arena
    })
}

/// The arena bound to this thread, if any.
pub fn thread_arena() -> Option<&'static Arena> {
    // SAFETY: the cell only ever holds null or a leaked (&'static) arena.
    THREAD_ARENA
        .try_with(Cell::get)
        .ok()
        .and_then(|p| unsafe { p.as_ref() })
}

/// RAII guard marking "this code would run on the device": while it lives (and
/// no [`exempt`] guard does), the thread's allocations come from its device
/// arena. A no-op on threads that never called [`limit_thread`]. Nestable.
#[must_use = "the scope lasts only while the guard lives"]
pub struct DeviceScope {
    _not_send: std::marker::PhantomData<*const ()>,
}

/// Enter a device scope. The emulator holds one around every call into the
/// app core; production (non-arena) use pays two thread-local reads per
/// allocation and nothing else.
pub fn device_scope() -> DeviceScope {
    let _ = DEVICE_DEPTH.try_with(|d| d.set(d.get() + 1));
    DeviceScope {
        _not_send: std::marker::PhantomData,
    }
}

impl Drop for DeviceScope {
    fn drop(&mut self) {
        let _ = DEVICE_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Run `f` with device-arena routing suspended — for host-only modelling that
/// executes inside app turns but has no device-heap equivalent (the emulated
/// panel's frame recorder, host storage internals). Nestable; a no-op outside
/// a device scope.
pub fn exempt<T>(f: impl FnOnce() -> T) -> T {
    let _ = EXEMPT_DEPTH.try_with(|d| d.set(d.get() + 1));
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = EXEMPT_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let _restore = Restore;
    f()
}

fn routed_arena() -> Option<&'static Arena> {
    // `try_with` so allocations during thread teardown fall back to System.
    if DEVICE_DEPTH.try_with(Cell::get).unwrap_or(0) == 0 {
        return None;
    }
    if EXEMPT_DEPTH.try_with(Cell::get).unwrap_or(0) > 0 {
        return None;
    }
    thread_arena()
}

// ---------------------------------------------------------------------------
// The global allocator.
// ---------------------------------------------------------------------------

/// The interposing global allocator: system allocator by default, the
/// thread's device arena inside an unexempted [`device_scope`]. Install with
/// [`install_global!`].
pub struct Interposer;

impl Interposer {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for Interposer {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: allocations are delegated either to `System` or to a registered
// arena; deallocation routes by pointer ownership, so every pointer is freed
// by the allocator that produced it, with the caller's layout.
unsafe impl GlobalAlloc for Interposer {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match routed_arena() {
            Some(arena) => arena.alloc(layout),
            // SAFETY: forwarded caller contract.
            None => unsafe { System.alloc(layout) },
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        match owner_of(ptr as usize) {
            // SAFETY: ownership check proves `ptr` came from this arena.
            Some(arena) => unsafe { arena.dealloc(ptr, layout) },
            // SAFETY: forwarded caller contract.
            None => unsafe { System.dealloc(ptr, layout) },
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        match routed_arena() {
            Some(arena) => {
                let p = arena.alloc(layout);
                if !p.is_null() {
                    // SAFETY: `p` is a fresh block of `layout.size()` bytes.
                    unsafe { ptr::write_bytes(p, 0, layout.size()) };
                }
                p
            }
            // SAFETY: forwarded caller contract.
            None => unsafe { System.alloc_zeroed(layout) },
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Device parity: esp-alloc's `GlobalAlloc` keeps the default
        // alloc-copy-dealloc realloc, so a mid-decode regrow costs the same
        // transient double-residency here as on the hardware. Routing the new
        // block by the current scope and the old by ownership keeps cross-heap
        // moves sound.
        // SAFETY: `layout.align()` is a valid alignment; caller guarantees
        // `new_size` rounds up to no more than isize::MAX.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        // SAFETY: forwarded caller contract.
        let new_ptr = unsafe { self.alloc(new_layout) };
        if !new_ptr.is_null() {
            // SAFETY: both blocks are live and at least `min` bytes long.
            unsafe {
                ptr::copy_nonoverlapping(ptr, new_ptr, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
        }
        new_ptr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    install_global!();

    #[test]
    fn passthrough_without_opt_in() {
        // No limit_thread on this thread: scopes are no-ops.
        let _dev = device_scope();
        let v = vec![1u8; 4096];
        assert!(owner_of(v.as_ptr() as usize).is_none());
    }

    #[test]
    fn routes_scoped_allocations_and_frees_across_the_boundary() {
        let arena = limit_thread(64 * 1024);
        let outside = Box::new([0u8; 128]);
        let inside = {
            let _dev = device_scope();
            vec![0u8; 1024]
        };
        assert!(owner_of(inside.as_ptr() as usize).is_some());
        assert!(owner_of(outside.as_ptr() as usize).is_none());
        assert!(arena.used() >= 1024);
        // Exempt inside a scope goes back to the system heap.
        let exempted = {
            let _dev = device_scope();
            exempt(|| vec![0u8; 1024])
        };
        assert!(owner_of(exempted.as_ptr() as usize).is_none());
        // Dropping outside any scope still returns arena bytes to the arena.
        let used_before = arena.used();
        drop(inside);
        assert!(arena.used() < used_before);
    }

    #[test]
    fn refusal_and_fragmentation_are_observable() {
        let arena = limit_thread(32 * 1024);
        let _dev = device_scope();
        let mut v: Vec<u8> = Vec::new();
        // Fallible growth: refusal must surface as Err, not abort.
        assert!(v.try_reserve_exact(1024 * 1024).is_err());
        assert!(arena.refused() > 0);
        // Carve blocks and free every other one: free() stays large while
        // the largest hole shrinks — the fragmentation signal.
        let whole = arena.largest_free_block();
        let mut blocks: Vec<Vec<u8>> = (0..8).map(|_| vec![0u8; 2048]).collect();
        for i in (0..8).step_by(2) {
            blocks[i] = Vec::new();
        }
        let fragmented = arena.largest_free_block();
        assert!(fragmented < whole);
        assert!(arena.free() > fragmented);
    }
}
