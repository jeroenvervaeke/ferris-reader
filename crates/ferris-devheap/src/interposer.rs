//! The global allocator that puts the routing together.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr;

use crate::registry::owner_of;
use crate::scope::routed_arena;

/// The interposing global allocator: system allocator by default, the
/// thread's device arena inside an unexempted
/// [`device_scope`](crate::device_scope). Install with
/// [`install_global!`](crate::install_global).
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
