//! Allocation ceiling for the banded image render path (#57) — the host-side
//! guard that drawing a large picture never again needs a contiguous block
//! proportional to the image.
//!
//! This exists because of a shipped limit this suite would have caught: the
//! render path loaded each image *whole* (a full-page cover is ~85 KB packed,
//! a pathological one ~192 KB), and after a cold decode the device's 256 KB
//! heap keeps no hole that size — so the picture silently drew as a
//! placeholder forever. Band-rendering reads the `.fim` in bounded strips
//! instead; here a tracking allocator records the *largest single allocation*
//! made while a banded page presents, against a ceiling far below the image's
//! payload.
//!
//! Single test on purpose: the binary runs it alone, so no parallel test can
//! allocate inside the armed window.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_core::render::{Element, ImageData};
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::Button;

mod common;

/// Forwarding allocator that, while armed, records the largest single
/// allocation it services.
struct Tracking;

static ARMED: AtomicBool = AtomicBool::new(false);
static MAX_SINGLE: AtomicUsize = AtomicUsize::new(0);

fn note(size: usize) {
    if ARMED.load(Ordering::Relaxed) {
        MAX_SINGLE.fetch_max(size, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            note(new_size);
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

/// Largest single allocation a banded-page present may make. The image below
/// stores a ~144 KB `.fim` payload (480 wide × 1200 tall × 2bpp); the band
/// scratch is 4 KB and the scene list reserve ~8 KB, so anything near the
/// payload means the render slurped the bitmap whole again — the exact
/// regression this guards. The floor is a host-model artifact: the *emulated
/// panel* records each pushed frame as one 52,272-byte copy (528×792 ÷ 8),
/// which device hardware has no equivalent of (frames go to panel RAM, not
/// heap) — the ceiling sits just above that copy and still ~2.6× under the
/// payload.
const MAX_RENDER_ALLOC: usize = 56 * 1024;

/// The image element on the current page, with a probe that its interior
/// actually inked (a placeholder has a white body — the assertion that keeps
/// this test from passing vacuously).
fn assert_banded_and_inked(emu: &Emulator) {
    let scene = emu.scene();
    let (x, y, data) = scene
        .iter()
        .find_map(|e| match e {
            Element::Image { x, y, data, .. } => Some((*x, *y, *data)),
            _ => None,
        })
        .expect("an image on the page");
    assert!(
        matches!(data, ImageData::Banded(_)),
        "the over-budget image must ride banded, got {data:?}"
    );
    let mut black = 0u32;
    let mut probed = 0u32;
    for py in (y + 2)..(y + 100) {
        for px in (x + 2)..(x + 200) {
            probed += 1;
            black += u32::from(emu.pixel(px as u32, py as u32));
        }
    }
    assert!(
        black > probed / 2,
        "banded interior barely inked ({black}/{probed}) — placeholder?"
    );
}

#[test]
fn presenting_a_banded_image_page_never_allocates_near_the_image_size() {
    // 480x1200 noise at the X3's content width: decodes 1:1 into a ~144 KB
    // .fim, past the 128 KB resident budget — the reader bands it.
    let long_tail: String = (0..40).map(|i| format!("<p>Paragraph {i}.</p>")).collect();
    let book = common::epub_bytes_with_images(
        &[("s", &format!("<img src=\"big.png\"/>{long_tail}"))],
        &[("big.png", &common::noise_png(480, 1200))],
    );
    let store = MemoryStorage::new();
    store.seed("/pictures.epub", &book);
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Home -> Library
    emu.press(Button::Confirm); // the book -> reader
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    assert_banded_and_inked(&emu);

    // Arm across a there-and-back page turn: the return press re-presents
    // the banded page (base pass plus both gray planes, all from disk).
    MAX_SINGLE.store(0, Ordering::Relaxed);
    ARMED.store(true, Ordering::Relaxed);
    emu.press(Button::Down);
    emu.press(Button::Up);
    ARMED.store(false, Ordering::Relaxed);
    assert_banded_and_inked(&emu);

    let max = MAX_SINGLE.load(Ordering::Relaxed);
    assert!(
        max > 0,
        "the armed window saw no allocations — did the presses present?"
    );
    assert!(
        max <= MAX_RENDER_ALLOC,
        "presenting the banded page allocated a {max}-byte block \
         (ceiling {MAX_RENDER_ALLOC}) — the render path is holding image-scale \
         buffers again (#57)"
    );
}
