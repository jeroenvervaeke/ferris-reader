#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_emulator::MemoryStorage;
use ferris_hal::{DirEntry, Storage as HalStorage, StorageError};

pub const MAX_HEAP_DELTA: usize = 32 * 1024 * 1024;
pub const MAX_EPUB_INPUT: usize = 2 * 1024 * 1024;
pub const MAX_SECTION_INPUT: usize = 256 * 1024;
pub const MAX_IMAGE_INPUT: usize = 2 * 1024 * 1024;

static ARMED: AtomicBool = AtomicBool::new(false);
static MEASURING: AtomicBool = AtomicBool::new(false);
static FAILED: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static FAIL_AT: AtomicUsize = AtomicUsize::new(usize::MAX);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct FaultAllocator;

#[global_allocator]
static ALLOCATOR: FaultAllocator = FaultAllocator;

fn note_peak() {
    if !MEASURING.load(Ordering::Relaxed) {
        return;
    }
    let now = LIVE.load(Ordering::Relaxed);
    let mut peak = PEAK.load(Ordering::Relaxed);
    while now > peak {
        match PEAK.compare_exchange_weak(peak, now, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(next) => peak = next,
        }
    }
}

fn should_fail() -> bool {
    if !ARMED.load(Ordering::Relaxed) || FAILED.load(Ordering::Relaxed) {
        return false;
    }
    let n = ALLOCATIONS.fetch_add(1, Ordering::Relaxed) + 1;
    if n == FAIL_AT.load(Ordering::Relaxed) {
        FAILED.store(true, Ordering::Relaxed);
        true
    } else {
        false
    }
}

unsafe impl GlobalAlloc for FaultAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail() {
            return core::ptr::null_mut();
        }
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
            note_peak();
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() && should_fail() {
            return core::ptr::null_mut();
        }
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            LIVE.fetch_add(new_size, Ordering::Relaxed);
            note_peak();
        }
        next
    }
}

pub fn with_faults<T>(input: &[u8], f: impl FnOnce() -> T) -> (T, usize) {
    let mut seed = 0xcbf2_9ce4_8422_2325u64;
    for &byte in input {
        seed ^= u64::from(byte);
        seed = seed.wrapping_mul(0x0100_0000_01b3);
    }
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    ALLOCATIONS.store(0, Ordering::Relaxed);
    FAIL_AT.store(1 + seed as usize % 256, Ordering::Relaxed);
    FAILED.store(false, Ordering::Relaxed);
    MEASURING.store(true, Ordering::Relaxed);
    ARMED.store(true, Ordering::Relaxed);
    let result = f();
    ARMED.store(false, Ordering::Relaxed);
    MEASURING.store(false, Ordering::Relaxed);
    (
        result,
        PEAK.load(Ordering::Relaxed).saturating_sub(baseline),
    )
}

pub fn without_faults<T>(f: impl FnOnce() -> T) -> T {
    let was_armed = ARMED.swap(false, Ordering::Relaxed);
    let result = f();
    ARMED.store(was_armed, Ordering::Relaxed);
    result
}

pub struct FuzzStorage {
    inner: MemoryStorage,
    budget: usize,
    written: usize,
}

impl FuzzStorage {
    pub fn new(path: &str, input: &[u8], budget: usize) -> Self {
        let inner = MemoryStorage::new();
        inner.seed(path, input);
        Self {
            inner,
            budget,
            written: 0,
        }
    }

    pub fn written(&self) -> usize {
        self.written
    }

    fn charge(&mut self, bytes: usize) -> Result<(), StorageError> {
        let next = self.written.checked_add(bytes).ok_or(StorageError::Io)?;
        if next > self.budget {
            return Err(StorageError::Io);
        }
        self.written = next;
        Ok(())
    }
}

impl HalStorage for FuzzStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        without_faults(|| self.inner.read_dir(path, visit))
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        without_faults(|| self.inner.read_file(path, buf))
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        without_faults(|| self.inner.read_at(path, offset, buf))
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        without_faults(|| self.inner.len(path))
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.charge(bytes.len())?;
        without_faults(|| self.inner.write_file(path, bytes))
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.charge(bytes.len())?;
        without_faults(|| self.inner.append_file(path, bytes))
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.charge(bytes.len())?;
        without_faults(|| self.inner.write_at(path, offset, bytes))
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        without_faults(|| self.inner.create_dir(path))
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        without_faults(|| self.inner.remove_file(path))
    }

    fn exists(&mut self, path: &str) -> bool {
        without_faults(|| self.inner.exists(path))
    }
}
