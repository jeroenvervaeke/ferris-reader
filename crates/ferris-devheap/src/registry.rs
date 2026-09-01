//! Which addresses belong to which arena — the dealloc/realloc routing table.

use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use crate::arena::Arena;

const MAX_ARENAS: usize = 512;
static ARENAS: [AtomicPtr<Arena>; MAX_ARENAS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS];
static ARENA_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Cheap reject window on the dealloc hot path: the vast majority of pointers
/// (system-heap ones) fall outside [lo, hi) and skip the registry scan.
static WINDOW_LO: AtomicUsize = AtomicUsize::new(usize::MAX);
static WINDOW_HI: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn register(arena: &'static Arena) {
    WINDOW_LO.fetch_min(arena.bottom, Ordering::Relaxed);
    WINDOW_HI.fetch_max(arena.top, Ordering::Relaxed);
    let slot = ARENA_COUNT.load(Ordering::Relaxed);
    assert!(slot < MAX_ARENAS, "too many device arenas in one process");
    ARENAS[slot].store(arena as *const _ as *mut _, Ordering::Release);
    // Publish after the slot write: readers Acquire the count, then read the
    // slot with the arena visible.
    ARENA_COUNT.store(slot + 1, Ordering::Release);
}

/// The arena whose region contains `ptr`, if any — for test assertions like
/// "this buffer landed in (or stayed out of) the device heap".
pub fn owning_arena(ptr: *const u8) -> Option<&'static Arena> {
    owner_of(ptr as usize)
}

/// The arena whose region contains `addr`, if any.
pub(crate) fn owner_of(addr: usize) -> Option<&'static Arena> {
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
