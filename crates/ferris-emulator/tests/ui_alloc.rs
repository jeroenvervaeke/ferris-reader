//! Repaint-allocation regression for issue #72.
//!
//! One test binary keeps the global allocator measurements isolated. Scene
//! assembly is measured without the emulator panel's host-only frame history.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_core::state_paths::{PROGRESS_PATH, RECENT_PATH};
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{BatteryReading, Button, Clock};

struct Tracking;

static TRACKING: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

fn note_alloc(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    if TRACKING.load(Ordering::Relaxed) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            note_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !ptr.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            note_alloc(new_size);
            if TRACKING.load(Ordering::Relaxed) {
                DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            }
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

#[derive(Debug)]
struct Metrics {
    allocations: usize,
    deallocations: usize,
    peak_delta: usize,
    live_delta: isize,
}

fn measure(action: impl FnOnce()) -> Metrics {
    let baseline = LIVE.load(Ordering::Relaxed);
    ALLOCATIONS.store(0, Ordering::Relaxed);
    DEALLOCATIONS.store(0, Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    TRACKING.store(true, Ordering::Relaxed);
    action();
    TRACKING.store(false, Ordering::Relaxed);
    let live = LIVE.load(Ordering::Relaxed);
    Metrics {
        allocations: ALLOCATIONS.load(Ordering::Relaxed),
        deallocations: DEALLOCATIONS.load(Ordering::Relaxed),
        peak_delta: PEAK.load(Ordering::Relaxed).saturating_sub(baseline),
        live_delta: live as isize - baseline as isize,
    }
}

fn measure_scenes(emu: &Emulator, samples: usize) -> Metrics {
    measure(|| {
        for _ in 0..samples {
            std::hint::black_box(emu.scene());
        }
    })
}

#[test]
fn common_repaints_have_two_bounded_allocations_and_no_live_growth() {
    const SAMPLES: usize = 32;

    let store = MemoryStorage::new();
    let mut recents = String::new();
    let mut progress = String::new();
    for i in 0..10 {
        let path = format!("/book-{i:02}.txt");
        store.seed(&path, b"Enough words to render one short reader page.");
        recents.push_str(&path);
        recents.push('\n');
        progress.push_str(&format!("0.0@12:50 {path}\n"));
    }
    store.seed(RECENT_PATH, recents.as_bytes());
    store.seed(PROGRESS_PATH, progress.as_bytes());

    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.set_battery(BatteryReading {
        percent: 87,
        millivolts: 3900,
        milliamps: -100,
    })
    .unwrap();
    emu.set_clock(Clock::new(12, 34).unwrap()).unwrap();

    let mut screens = Vec::new();
    screens.push(("home", measure_scenes(&emu, SAMPLES)));

    emu.press(Button::Confirm);
    screens.push(("library", measure_scenes(&emu, SAMPLES)));
    emu.press(Button::Back);

    emu.press(Button::Down);
    emu.press(Button::Confirm);
    screens.push(("recents", measure_scenes(&emu, SAMPLES)));
    emu.press(Button::Back);

    emu.press(Button::Down);
    emu.press(Button::Confirm);
    screens.push(("settings", measure_scenes(&emu, SAMPLES)));
    emu.press(Button::Back);

    emu.press(Button::Up);
    emu.press(Button::Up);
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    screens.push(("reader", measure_scenes(&emu, SAMPLES)));

    for (screen, metrics) in screens {
        eprintln!("{screen}: {metrics:?} over {SAMPLES} repaints");
        assert_eq!(
            metrics.live_delta, 0,
            "{screen} retained heap across repeated repaints"
        );
        assert!(
            metrics.allocations <= 2 * SAMPLES,
            "{screen} used more than the one widget-list and one element-list allocation per repaint"
        );
        assert_eq!(
            metrics.allocations, metrics.deallocations,
            "{screen} allocation churn was not balanced"
        );
        assert!(
            metrics.peak_delta <= 16 * 1024,
            "{screen} scene assembly exceeded its bounded scratch budget"
        );
    }

    emu.press(Button::Back);
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
    emu.retain_latest_frame_only();
    let navigation = measure(|| {
        for _ in 0..SAMPLES {
            emu.press(Button::Down);
        }
    });
    eprintln!("home navigation: {navigation:?} over {SAMPLES} repaints");
    assert_eq!(navigation.live_delta, 0, "navigation retained heap");
    assert!(
        navigation.allocations <= 2 * SAMPLES,
        "navigation exceeded two scene allocations per repaint"
    );
    assert_eq!(navigation.allocations, navigation.deallocations);
    assert!(navigation.peak_delta <= 16 * 1024);
}
