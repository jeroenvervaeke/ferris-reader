//! Host-side replica of the device heap, for the emulator's memory tests.
//!
//! The firmware's global allocator is `esp_alloc::heap_allocator!(size: 256 *
//! 1024)` with the default `LLFF` algorithm — a thin passthrough over
//! [`linked_list_allocator`]'s first-fit `Heap` managing one contiguous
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

mod arena;
mod interposer;
mod registry;
mod scope;

pub use arena::Arena;
pub use interposer::Interposer;
pub use registry::owning_arena;
pub use scope::{device_scope, exempt, limit_thread, thread_arena, DeviceScope};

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
