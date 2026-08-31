use crate::registry::owner_of;
use crate::{device_scope, exempt, limit_thread};

crate::install_global!();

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
