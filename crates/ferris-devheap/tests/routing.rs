//! Interposer routing through the public API: allocations land in the right
//! heap, cross the scope boundary safely, and surface refusals observably.
//! Arenas are per-thread, so these tests run in parallel without sharing
//! state.

use ferris_devheap::{device_scope, exempt, limit_thread, owning_arena};

ferris_devheap::install_global!();

#[test]
fn passthrough_without_opt_in() {
    // No limit_thread on this thread: scopes are no-ops.
    let _dev = device_scope();
    let v = vec![1u8; 4096];
    assert!(owning_arena(v.as_ptr()).is_none());
}

#[test]
fn routes_scoped_allocations_and_frees_across_the_boundary() {
    let arena = limit_thread(64 * 1024);
    let outside = Box::new([0u8; 128]);
    let inside = {
        let _dev = device_scope();
        vec![0u8; 1024]
    };
    assert!(owning_arena(inside.as_ptr()).is_some());
    assert!(owning_arena(outside.as_ptr()).is_none());
    assert!(arena.used() >= 1024);
    // Exempt inside a scope goes back to the system heap.
    let exempted = {
        let _dev = device_scope();
        exempt(|| vec![0u8; 1024])
    };
    assert!(owning_arena(exempted.as_ptr()).is_none());
    // Dropping outside any scope still returns arena bytes to the arena.
    let used_before = arena.used();
    drop(inside);
    assert!(arena.used() < used_before);
}

#[test]
fn realloc_routes_by_ownership_and_preserves_data() {
    let arena = limit_thread(64 * 1024);
    // Grow an arena-owned Vec while still in scope: the regrown block stays
    // in the arena and keeps its contents.
    let mut inside = {
        let _dev = device_scope();
        let mut v = Vec::with_capacity(64);
        v.extend_from_slice(b"device-side data");
        v.reserve_exact(4096);
        v
    };
    assert!(owning_arena(inside.as_ptr()).is_some());
    assert!(inside.starts_with(b"device-side data"));
    // Grow it again *outside* the scope: the new block comes from the system
    // heap, the old arena block is returned, and the data survives the move.
    let arena_used = arena.used();
    inside.reserve_exact(64 * 1024);
    assert!(owning_arena(inside.as_ptr()).is_none());
    assert!(arena.used() < arena_used);
    assert!(inside.starts_with(b"device-side data"));
    // The mirror image: a system-heap Vec regrown inside the scope migrates
    // into the arena.
    let mut outside = Vec::with_capacity(64);
    outside.extend_from_slice(b"host-side data");
    {
        let _dev = device_scope();
        outside.reserve_exact(4096);
    }
    assert!(owning_arena(outside.as_ptr()).is_some());
    assert!(outside.starts_with(b"host-side data"));
}

#[test]
fn alloc_zeroed_in_scope_comes_from_the_arena_and_is_zero() {
    let arena = limit_thread(64 * 1024);
    let _dev = device_scope();
    // vec![0; n] lowers to alloc_zeroed.
    let zeroed = vec![0u8; 4096];
    assert!(owning_arena(zeroed.as_ptr()).is_some());
    assert!(zeroed.iter().all(|&b| b == 0));
    assert!(arena.used() >= 4096);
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
