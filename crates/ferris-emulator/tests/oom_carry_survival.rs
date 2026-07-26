//! The residual figure-dense decode OOM (`fail_site=30:7168`): with the heap
//! at its trough — plenty of small holes, no multi-KB one — a cold decode of
//! a figure-dense book must still COMPLETE, not merely die gracefully. The
//! emitter's image cap fires on the second `<img>` of every push, and the
//! whole post-cap remainder of the ~8 KB push used to park as ONE
//! content-sized `try_reserve` (~7 KB), which a fragmented heap refuses:
//! every attempt of every figure-dense section died the same way, so the
//! book never finished building (observed on device 2026-07-21, master, a
//! 40-section image-heavy book dead at 4/40, image jobs never started).
//! Post-fix the remainder parks in seam-sized segments that land in the
//! small holes, so the armed window below must not stop the build.
//!
//! The allocator refuses every allocation ≥ [`CARRY_HOLE`] while armed —
//! armed only once the session is warm, mirroring the device (the pool
//! carves its session blocks while the heap is whole; the trough arrives
//! mid-build). Single test on purpose: no parallel test may share the
//! allocator state.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_emulator::{DeviceProfile, DirStorage, Emulator};
use ferris_hal::{Button, Storage};

mod common;

/// The biggest hole the armed trough offers. Sized between the seam-step
/// segments the fixed emitter parks (~1 KB, must succeed) and the one-block
/// park that killed the device (7168 B under DEFLATE's 8 KB pushes — the
/// fixture below is DEFLATEd for exactly that shape). The block-text buffer's
/// legitimate fallible reserve (~4.1 KB, which the device trough serves) must
/// stay below the hole; the session-lifetime blocks (records, reader bufs,
/// inflate window) are pooled before the window arms.
const CARRY_HOLE: usize = 5 * 1024;

/// Small allocations always survive — the trough's free list is shredded,
/// not empty.
const SMALL_HOLE: usize = 896;

/// How many refused allocations to remember for the failure report.
const FAIL_LOG: usize = 32;

struct Capping;

static ARMED: AtomicBool = AtomicBool::new(false);
static FAILED_SIZES: [AtomicUsize; FAIL_LOG] = [const { AtomicUsize::new(0) }; FAIL_LOG];
static FAILED_COUNT: AtomicUsize = AtomicUsize::new(0);

fn should_fail(size: usize) -> bool {
    if !ARMED.load(Ordering::Relaxed) || size < SMALL_HOLE || size < CARRY_HOLE {
        return false;
    }
    let n = FAILED_COUNT.fetch_add(1, Ordering::Relaxed);
    if let Some(slot) = FAILED_SIZES.get(n) {
        slot.store(size, Ordering::Relaxed);
    }
    if std::env::var_os("FERRIS_OOM_TRACE").is_some() {
        ARMED.store(false, Ordering::Relaxed);
        eprintln!(
            "refusing {size}-byte allocation at:\n{}",
            std::backtrace::Backtrace::force_capture()
        );
        ARMED.store(true, Ordering::Relaxed);
    }
    true
}

unsafe impl GlobalAlloc for Capping {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail(layout.size()) {
            return core::ptr::null_mut();
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() && should_fail(new_size) {
            return core::ptr::null_mut();
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Capping = Capping;

/// The completion marker(s) under `<root>/ferris/cache`, parsed as
/// `(complete, total)` from `"<format> <complete> <total> [..]"`.
fn markers(root: &Path) -> Vec<(u32, u32)> {
    let dir = root.join("ferris/cache");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "don"))
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|s| {
            let mut it = s.split_whitespace().skip(1);
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect()
}

#[test]
fn a_figure_dense_decode_completes_on_a_heap_with_only_small_holes() {
    let root = std::env::temp_dir().join(format!("ferris-oomcarry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create storage root");

    // Figure-dense sections: an image every paragraph, so the per-push image
    // cap (1) fires on the second image of every ~8 KB push and parks a
    // multi-KB remainder each time. The images are not in the archive — their
    // records degrade to clean placeholders — so the armed window exercises
    // exactly the text pipeline that died on device.
    let mut dense = String::new();
    for i in 0..40 {
        dense.push_str(&format!(
            "<p>lorem ipsum dolor sit amet consectetur adipiscing elit {i} \
             <img src=\"fig{i}.png\"/> sed do eiusmod tempor incididunt ut \
             labore et dolore <b>magna</b> aliqua {i}</p>"
        ));
    }
    let book = common::epub_bytes_deflated(&[
        ("front", &dense),
        ("middle", &dense),
        ("deep", &dense),
        ("tail", &dense),
    ]);
    let mut seed = DirStorage::new(root.clone());
    seed.write_file("/figures.epub", &book).expect("seed book");
    drop((seed, book, dense));

    let mut emu =
        Emulator::with_storage(DeviceProfile::x3(), Box::new(DirStorage::new(root.clone())));
    emu.finish_boot();
    emu.retain_latest_frame_only();
    emu.press(Button::Confirm); // Home -> Library
    emu.press(Button::Confirm); // book -> reader, cold decode starts
    assert_eq!(emu.activity(), "reader");
    // Let the open settle on the healthy heap — the session pool warms here,
    // like the device's session start — then shred the heap for the rest of
    // the build.
    common::settle_open(&mut emu);

    ARMED.store(true, Ordering::Relaxed);
    emu.run_background_to_idle();
    ARMED.store(false, Ordering::Relaxed);

    let refused = FAILED_COUNT.load(Ordering::Relaxed);
    let sizes: Vec<usize> = FAILED_SIZES
        .iter()
        .take(refused.min(FAIL_LOG))
        .map(|s| s.load(Ordering::Relaxed))
        .collect();

    // The core assertion: the build FINISHED under the armed window — the
    // marker says every section is durable. A graceful death (retry pending,
    // marker short) is exactly the on-device bug this test pins.
    let done = markers(&root);
    assert!(
        done.iter()
            .any(|(complete, total)| complete == total && *total == 4),
        "build did not complete under the small-hole heap: markers={done:?}, \
         refused {refused} large allocations, first sizes: {sizes:?}"
    );
}
