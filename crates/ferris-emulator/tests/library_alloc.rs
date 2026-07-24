//! Allocation regression for issue #78's directory-listing reuse.
//!
//! One test binary keeps the global allocator measurements isolated.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{Button, DirEntry, Storage, StorageError};

struct Tracking;

static TRACKING: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static FAIL_SIZE: AtomicUsize = AtomicUsize::new(0);
static FAIL_ONCE: AtomicBool = AtomicBool::new(false);
static REFUSED: AtomicUsize = AtomicUsize::new(0);

fn should_fail(size: usize) -> bool {
    if size == FAIL_SIZE.load(Ordering::Relaxed) && FAIL_ONCE.swap(false, Ordering::Relaxed) {
        REFUSED.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    false
}

fn note_alloc(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    if TRACKING.load(Ordering::Relaxed) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail(layout.size()) {
            return core::ptr::null_mut();
        }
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
        if should_fail(new_size) {
            return core::ptr::null_mut();
        }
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
}

fn measure(action: impl FnOnce()) -> Metrics {
    let baseline = LIVE.load(Ordering::Relaxed);
    ALLOCATIONS.store(0, Ordering::Relaxed);
    DEALLOCATIONS.store(0, Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    TRACKING.store(true, Ordering::Relaxed);
    action();
    TRACKING.store(false, Ordering::Relaxed);
    Metrics {
        allocations: ALLOCATIONS.load(Ordering::Relaxed),
        deallocations: DEALLOCATIONS.load(Ordering::Relaxed),
        peak_delta: PEAK.load(Ordering::Relaxed).saturating_sub(baseline),
    }
}

struct FullDirectories {
    names: Vec<String>,
    fallback: MemoryStorage,
}

impl FullDirectories {
    fn new() -> Self {
        let tail = "x".repeat(480);
        let names = (0..200).map(|i| format!("{i:03}-{tail}.epub")).collect();
        Self {
            names,
            fallback: MemoryStorage::new(),
        }
    }
}

impl Storage for FullDirectories {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        match path {
            "/" => visit(DirEntry {
                name: "full",
                is_dir: true,
                size: 0,
            }),
            "/full" => {
                visit(DirEntry {
                    name: "nested",
                    is_dir: true,
                    size: 0,
                });
                for name in self.names.iter().take(199) {
                    visit(DirEntry {
                        name,
                        is_dir: false,
                        size: 1,
                    });
                }
            }
            "/full/nested" => {
                for name in &self.names {
                    visit(DirEntry {
                        name,
                        is_dir: false,
                        size: 1,
                    });
                }
            }
            _ => return Err(StorageError::NotFound),
        }
        Ok(())
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.fallback.read_file(path, buf)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.fallback.read_at(path, offset, buf)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        self.fallback.len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.fallback.write_file(path, bytes)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.fallback.append_file(path, bytes)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        self.fallback.create_dir(path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        self.fallback.remove_file(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        self.fallback.exists(path)
    }
}

#[test]
fn repeated_full_directory_navigation_reuses_storage_and_survives_oom() {
    let storage = FullDirectories::new();
    let name_size = storage.names[0].len();
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(storage));
    emu.finish_boot();
    emu.press(Button::Confirm); // Home -> root listing.

    // Refuse the first long filename. The partial listing still contains the
    // nested directory and remains usable.
    FAIL_SIZE.store(name_size, Ordering::Relaxed);
    REFUSED.store(0, Ordering::Relaxed);
    FAIL_ONCE.store(true, Ordering::Relaxed);
    emu.press(Button::Confirm); // Root -> partial /full.
    assert_eq!(REFUSED.load(Ordering::Relaxed), 1);
    assert!(!FAIL_ONCE.load(Ordering::Relaxed));
    emu.press(Button::Confirm); // Partial [nested] -> full /full/nested.
    emu.press(Button::Back); // Full child -> full parent, warming every slot.
    emu.retain_latest_frame_only();

    let mut allocation_count = 0;
    let mut deallocation_count = 0;
    let mut peak_delta = 0;
    for _ in 0..5 {
        for button in [Button::Confirm, Button::Back] {
            let metrics = measure(|| emu.press(button));
            allocation_count += metrics.allocations;
            deallocation_count += metrics.deallocations;
            peak_delta = peak_delta.max(metrics.peak_delta);
            emu.retain_latest_frame_only();
        }
    }

    eprintln!(
        "10 full listing loads: {allocation_count} allocations, \
         {deallocation_count} deallocations, {peak_delta}-byte peak delta"
    );
    assert!(
        allocation_count <= 1_200 && deallocation_count <= 1_200,
        "directory loads churned {allocation_count} allocations and \
         {deallocation_count} deallocations; listing storage is not being reused"
    );
    assert!(
        peak_delta <= 16 * 1024,
        "directory load peaked {peak_delta} bytes above baseline; two full listings may be live"
    );
    assert_eq!(emu.activity(), "library");
}
