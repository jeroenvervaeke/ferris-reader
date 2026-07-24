//! Allocation regression for issue #77's visible-image sync hot path.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::Button;

mod common;

struct Tracking;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACKING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !ptr.is_null() && TRACKING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

fn start_tracking() {
    ALLOCATIONS.store(0, Ordering::Relaxed);
    DEALLOCATIONS.store(0, Ordering::Relaxed);
    TRACKING.store(true, Ordering::Relaxed);
}

fn stop_tracking() -> (usize, usize) {
    TRACKING.store(false, Ordering::Relaxed);
    (
        ALLOCATIONS.load(Ordering::Relaxed),
        DEALLOCATIONS.load(Ordering::Relaxed),
    )
}

fn decoding_reader(with_image: bool) -> Emulator {
    let first = if with_image {
        "<img src=\"image.png\"/>"
    } else {
        "<p>Text-only control.</p>"
    };
    let dense: String = (0..200)
        .map(|i| format!("<p>Paragraph {i} keeps the first section busy.</p>"))
        .collect();
    let bodies: Vec<String> = std::iter::once(format!("{first}{dense}"))
        .chain((0..40).map(|i| format!("<p>Tail section {i}.</p>{dense}")))
        .collect();
    let sections: Vec<(&str, &str)> = bodies.iter().map(|body| ("s", body.as_str())).collect();
    let image = common::four_tone_png(64, 64);
    let images = with_image.then_some([("image.png", image.as_slice())]);
    let book = common::epub_bytes_deflated_with_images(
        &sections,
        images.as_ref().map_or(&[], |images| images.as_slice()),
    );
    let store = MemoryStorage::new();
    store.seed("/book.epub", &book);
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.retain_latest_frame_only();

    while !emu
        .reader_page_state()
        .is_some_and(|state| state.complete())
    {
        assert!(emu.step_background(), "visible page must finish");
    }
    // Move both fixtures beyond their different first-page setup and into the
    // identical tail while leaving the image-bearing page visible.
    for _ in 0..40 {
        assert!(emu.step_background(), "fixture must still be decoding");
    }
    emu
}

fn count_background_allocations(emu: &mut Emulator) -> (usize, usize) {
    start_tracking();
    for _ in 0..20 {
        assert!(emu.step_background(), "fixture must still be decoding");
    }
    stop_tracking()
}

#[test]
fn repeated_image_page_syncs_add_no_allocations_during_decode() {
    let mut image = decoding_reader(true);
    let mut control = decoding_reader(false);

    let image_allocations = count_background_allocations(&mut image);
    let control_allocations = count_background_allocations(&mut control);
    assert_eq!(
        image_allocations, control_allocations,
        "repeated syncs of the visible image page must add no heap churn"
    );
}
