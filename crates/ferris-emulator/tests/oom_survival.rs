//! OOM survival: the decode must degrade gracefully — never panic — when the
//! heap refuses further large allocations, the way the device's fragmented
//! 256 KB heap does mid-book.
//!
//! A capping allocator lets the app boot normally, then (once armed) refuses
//! any allocation of [`FAIL_THRESHOLD`] bytes or more that would push live
//! bytes past the cap — modeling a shredded free list where small holes
//! remain but big contiguous blocks are gone. An infallible allocation on
//! the failing path aborts the process ("memory allocation of N bytes
//! failed"), failing this test with the culprit's size in the message —
//! exactly the class of death the device shows as a silent freeze. Every
//! refused allocation's size (with the book alloc-site stamp at that moment)
//! is recorded and printed, so a failure names its site without a device in
//! the loop.
//!
//! Single test on purpose, like `memory_budget`: no parallel test may share
//! the global allocator state.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_emulator::{DeviceProfile, DirStorage, Emulator};
use ferris_hal::{Button, Storage};

mod common;

/// Live bytes above which large allocations start failing once armed. Sized
/// like the device's decode envelope: ~256 KB heap minus the ~70 KB boot
/// baseline, minus fragmentation slack.
const CAP_DELTA: usize = 150 * 1024;

/// Allocations below this always succeed (small holes survive fragmentation);
/// at or above it they fail past the cap. 2 KB: the device's observed deaths
/// were all 4 KB+ requests.
const FAIL_THRESHOLD: usize = 2048;

/// How many refused allocations to remember for the failure report.
const FAIL_LOG: usize = 32;

struct Capping;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
static CAP: AtomicUsize = AtomicUsize::new(usize::MAX);
static FAILED_SIZES: [AtomicUsize; FAIL_LOG] = [const { AtomicUsize::new(0) }; FAIL_LOG];
static FAILED_COUNT: AtomicUsize = AtomicUsize::new(0);

fn should_fail(size: usize) -> bool {
    if !ARMED.load(Ordering::Relaxed) || size < FAIL_THRESHOLD {
        return false;
    }
    if LIVE.load(Ordering::Relaxed) + size <= CAP.load(Ordering::Relaxed) {
        return false;
    }
    let n = FAILED_COUNT.fetch_add(1, Ordering::Relaxed);
    if let Some(slot) = FAILED_SIZES.get(n) {
        slot.store(size, Ordering::Relaxed);
    }
    true
}

unsafe impl GlobalAlloc for Capping {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail(layout.size()) {
            return core::ptr::null_mut();
        }
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() && should_fail(new_size) {
            return core::ptr::null_mut();
        }
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            LIVE.fetch_add(new_size, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: Capping = Capping;

#[test]
fn decode_survives_a_heap_that_refuses_large_allocations() {
    let root = std::env::temp_dir().join(format!("ferris-oomsurvival-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create storage root");

    // The same chart-heavy shape as `memory_budget`, plus a large stylesheet
    // so the per-section emphasis machinery is loaded like the real book that
    // died on device.
    let tiny = common::bw_png(24, 16);
    let chart = common::noise_png(1200, 1600);
    let mut dense = String::from("<p>intro</p>");
    for i in 0..40 {
        dense.push_str(&format!("<p>eq {i} <img src=\"t{i}.png\"/> tail {i}</p>"));
    }
    let mut sheet = String::new();
    for i in 0..120 {
        sheet.push_str(&format!(
            "/* rule {i} */ .em{i} {{ font-style: italic }} .b{i} {{ font-weight: bold }}\n"
        ));
    }
    let styled = format!("<style>{sheet}</style>{dense}");
    let mut images: Vec<(String, &[u8])> = (0..40)
        .map(|i| (format!("t{i}.png"), tiny.as_slice()))
        .collect();
    for name in ["c1.png", "c2.png", "c3.png"] {
        images.push((name.to_string(), chart.as_slice()));
    }
    let book = {
        let image_refs: Vec<(&str, &[u8])> = images.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        common::epub_bytes_with_images(
            &[
                ("dense", &styled),
                (
                    "charts",
                    "<p>a</p><img src=\"c1.png\"/><p>b</p><img src=\"c2.png\"/>\
                     <p>c</p><img src=\"c3.png\"/><p>d</p>",
                ),
            ],
            &image_refs,
        )
    };
    let mut seed = DirStorage::new(root.clone());
    seed.write_file("/pictures.epub", &book).expect("seed book");
    drop(images);
    drop((book, dense, styled, sheet, tiny, chart));

    let mut emu =
        Emulator::with_storage(DeviceProfile::x3(), Box::new(DirStorage::new(root.clone())));
    emu.finish_boot();
    emu.retain_latest_frame_only();
    emu.press(Button::Confirm); // Home -> Library

    // Arm the cap relative to the pre-open baseline, then open and decode.
    // From here on, any large allocation past the envelope fails — an
    // infallible one aborts the whole test process with its size.
    let baseline = LIVE.load(Ordering::Relaxed);
    CAP.store(baseline + CAP_DELTA, Ordering::Relaxed);
    ARMED.store(true, Ordering::Relaxed);

    emu.press(Button::Confirm); // book -> reader
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();

    ARMED.store(false, Ordering::Relaxed);
    let refused = FAILED_COUNT.load(Ordering::Relaxed);
    let sizes: Vec<usize> = FAILED_SIZES
        .iter()
        .take(refused.min(FAIL_LOG))
        .map(|s| s.load(Ordering::Relaxed))
        .collect();
    println!("refused {refused} large allocations; first sizes: {sizes:?}");

    // Reaching here at all is the core assertion: no allocation panicked.
    // The app must also still be alive and interactive.
    assert_eq!(emu.activity(), "reader");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
}
