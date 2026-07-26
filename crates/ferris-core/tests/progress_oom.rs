use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_core::doc::Position;
use ferris_core::progress::Progress;
use ferris_core::state_paths::PROGRESS_PATH;
use ferris_hal::{DirEntry, Storage, StorageError};

struct Tracking;

static FAIL_NEXT: AtomicBool = AtomicBool::new(false);
static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if FAIL_NEXT.swap(false, Ordering::Relaxed) {
            return core::ptr::null_mut();
        }
        if TRACKING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if FAIL_NEXT.swap(false, Ordering::Relaxed) {
            return core::ptr::null_mut();
        }
        if TRACKING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

struct FixedStorage {
    written: [u8; 256],
    written_len: usize,
}

impl Default for FixedStorage {
    fn default() -> Self {
        Self {
            written: [0; 256],
            written_len: 0,
        }
    }
}

impl Storage for FixedStorage {
    fn read_dir(
        &mut self,
        _path: &str,
        _visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        Err(StorageError::Io)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        if path != PROGRESS_PATH {
            return Err(StorageError::NotFound);
        }
        let contents = b"7.0@8 /keep.epub\n11.0@8 /book.epub\n";
        buf[..contents.len()].copy_from_slice(contents);
        Ok(contents.len())
    }

    fn read_at(
        &mut self,
        _path: &str,
        _offset: u64,
        _buf: &mut [u8],
    ) -> Result<usize, StorageError> {
        Err(StorageError::Io)
    }

    fn len(&mut self, _path: &str) -> Result<u64, StorageError> {
        Err(StorageError::Io)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        if path != PROGRESS_PATH || bytes.len() > self.written.len() {
            return Err(StorageError::Io);
        }
        self.written[..bytes.len()].copy_from_slice(bytes);
        self.written_len = bytes.len();
        Ok(())
    }

    fn append_file(&mut self, _path: &str, _bytes: &[u8]) -> Result<(), StorageError> {
        Err(StorageError::Io)
    }

    fn create_dir(&mut self, _path: &str) -> Result<(), StorageError> {
        Ok(())
    }

    fn remove_file(&mut self, _path: &str) -> Result<(), StorageError> {
        Err(StorageError::Io)
    }

    fn exists(&mut self, _path: &str) -> bool {
        false
    }
}

fn at(block: u64) -> Position {
    Position { block, within: 0 }
}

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

#[test]
fn progress_is_bounded_reusable_and_oom_safe() {
    {
        let mut storage = FixedStorage::default();

        start_tracking();
        let mut progress = Progress::load(&mut storage).expect("load");
        let (allocations, deallocations) = stop_tracking();
        assert_eq!(
            allocations - deallocations,
            1,
            "load keeps one bounded buffer"
        );
        progress.set(
            "/book.epub",
            Position {
                block: u64::MAX,
                within: u32::MAX,
            },
        );

        start_tracking();
        for block in 12..20 {
            progress.set("/book.epub", at(block));
            progress.save(&mut storage).expect("save");
        }
        assert_eq!(
            stop_tracking(),
            (0, 0),
            "warm autosaves must neither allocate nor free"
        );
        assert_eq!(progress.position_for("/book.epub"), Some(at(19)));
        let saved = std::str::from_utf8(&storage.written[..storage.written_len]).expect("utf8");
        let mut lines = saved.lines();
        assert!(lines
            .next()
            .is_some_and(|line| { line.starts_with("19.0@") && line.ends_with(" /book.epub") }));
        assert!(lines
            .next()
            .is_some_and(|line| { line.starts_with("7.0@") && line.ends_with(" /keep.epub") }));
        assert_eq!(lines.next(), None);
    }

    {
        let mut storage = FixedStorage::default();
        let mut progress = Progress::default();
        progress.set("/keep.epub", at(7));
        progress.save(&mut storage).expect("initial save");
        let before = storage.written;
        let before_len = storage.written_len;

        FAIL_NEXT.store(true, Ordering::Relaxed);
        progress.set(
            "/a/much/longer/path/that/requires/the/progress/buffer/to/grow.epub",
            at(99),
        );
        progress.save(&mut storage).expect("unchanged save");

        assert_eq!(progress.position_for("/keep.epub"), Some(at(7)));
        assert_eq!(
            progress
                .position_for("/a/much/longer/path/that/requires/the/progress/buffer/to/grow.epub"),
            None
        );
        assert_eq!(storage.written_len, before_len);
        assert_eq!(storage.written, before);
    }

    {
        let mut storage = FixedStorage::default();
        FAIL_NEXT.store(true, Ordering::Relaxed);
        let progress = Progress::load(&mut storage);
        assert_eq!(progress, Err(StorageError::Io));
        assert_eq!(storage.written_len, 0);
    }
}
