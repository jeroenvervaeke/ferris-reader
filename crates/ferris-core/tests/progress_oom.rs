use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_core::doc::Position;
use ferris_core::progress::Progress;

struct Refusing;

static FAIL_NEXT: AtomicBool = AtomicBool::new(false);
static REFUSED: AtomicUsize = AtomicUsize::new(0);

fn should_fail() -> bool {
    if FAIL_NEXT.swap(false, Ordering::Relaxed) {
        REFUSED.fetch_add(1, Ordering::Relaxed);
        true
    } else {
        false
    }
}

unsafe impl GlobalAlloc for Refusing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail() {
            core::ptr::null_mut()
        } else {
            unsafe { System.alloc(layout) }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if should_fail() {
            core::ptr::null_mut()
        } else {
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
}

#[global_allocator]
static ALLOCATOR: Refusing = Refusing;

fn at(block: u64) -> Position {
    Position { block, within: 0 }
}

#[test]
fn refused_path_allocation_preserves_progress() {
    let path = "/a/long/enough/path/to/require/its/own/allocation.epub";
    let mut progress = Progress::default();
    progress.set("/keep.epub", at(7));
    progress.set(path, at(11));

    FAIL_NEXT.store(true, Ordering::Relaxed);
    progress.set(path, at(99));

    assert_eq!(REFUSED.load(Ordering::Relaxed), 1);
    assert_eq!(progress.position_for(path), Some(at(11)));
    assert_eq!(progress.position_for("/keep.epub"), Some(at(7)));
}
