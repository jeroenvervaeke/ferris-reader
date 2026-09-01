//! Per-thread routing state: which arena, and whether "device code" is
//! currently running.

use std::cell::Cell;
use std::ptr;

use crate::arena::Arena;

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

/// The arena allocations should land in right now, if any.
pub(crate) fn routed_arena() -> Option<&'static Arena> {
    // `try_with` so allocations during thread teardown fall back to System.
    if DEVICE_DEPTH.try_with(Cell::get).unwrap_or(0) == 0 {
        return None;
    }
    if EXEMPT_DEPTH.try_with(Cell::get).unwrap_or(0) > 0 {
        return None;
    }
    thread_arena()
}
