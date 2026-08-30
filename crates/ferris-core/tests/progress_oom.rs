use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use ferris_core::doc::Position;
use ferris_core::progress::Progress;
use ferris_core::state_paths::PROGRESS_PATH;
use ferris_hal::{DirEntry, Storage, StorageError};

struct Tracking;

/// Counters and the injected failure are per-thread. The hook is a
/// process-global allocator, so sharing them let anything else running in the
/// test binary land inside a measured window: the counts picked up
/// allocations this test never made, and an injected failure could be spent on
/// someone else's allocation instead of the one under test.
#[derive(Clone, Copy)]
struct Tracker {
    fail_next: bool,
    tracking: bool,
    allocations: usize,
    deallocations: usize,
}

impl Tracker {
    const fn new() -> Self {
        Self {
            fail_next: false,
            tracking: false,
            allocations: 0,
            deallocations: 0,
        }
    }
}

thread_local! {
    static TRACKER: Cell<Tracker> = const { Cell::new(Tracker::new()) };
}

/// `try_with` rather than `with`: the allocator is still called while thread
/// locals are being destroyed, and panicking there would abort the process.
fn with_tracker<R>(fallback: R, action: impl FnOnce(&Cell<Tracker>) -> R) -> R {
    TRACKER.try_with(action).unwrap_or(fallback)
}

fn take_failure() -> bool {
    with_tracker(false, |cell| {
        let mut tracker = cell.get();
        if !tracker.fail_next {
            return false;
        }
        tracker.fail_next = false;
        cell.set(tracker);
        true
    })
}

fn record(allocations: usize, deallocations: usize) {
    with_tracker((), |cell| {
        let mut tracker = cell.get();
        if tracker.tracking {
            tracker.allocations += allocations;
            tracker.deallocations += deallocations;
            cell.set(tracker);
        }
    });
}

fn fail_next_allocation() {
    with_tracker((), |cell| {
        let mut tracker = cell.get();
        tracker.fail_next = true;
        cell.set(tracker);
    });
}

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if take_failure() {
            return core::ptr::null_mut();
        }
        record(1, 0);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record(0, 1);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if take_failure() {
            return core::ptr::null_mut();
        }
        record(1, 1);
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
    with_tracker((), |cell| {
        cell.set(Tracker {
            tracking: true,
            ..Tracker::new()
        });
    });
}

fn stop_tracking() -> (usize, usize) {
    with_tracker((0, 0), |cell| {
        let mut tracker = cell.get();
        tracker.tracking = false;
        cell.set(tracker);
        (tracker.allocations, tracker.deallocations)
    })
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

        fail_next_allocation();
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
        fail_next_allocation();
        let progress = Progress::load(&mut storage);
        assert_eq!(progress, Err(StorageError::Io));
        assert_eq!(storage.written_len, 0);
    }
}

/// The hook is a process-global allocator, so before the counters were
/// per-thread anything else allocating during a measured window was added to
/// this test's totals. That is what made the bounded-buffer assertions fail
/// intermittently on busy machines while passing locally.
#[test]
fn tracking_ignores_allocations_made_by_other_threads() {
    const WORKER_ALLOCATIONS: usize = 1_000;
    let opened = std::sync::Arc::new(std::sync::Barrier::new(2));
    let finished = std::sync::Arc::new(std::sync::Barrier::new(2));
    let worker_opened = std::sync::Arc::clone(&opened);
    let worker_finished = std::sync::Arc::clone(&finished);

    // Spawned before tracking starts, so the handle's own allocations are out
    // of the window; the barriers keep every worker allocation inside it.
    let worker = std::thread::spawn(move || {
        worker_opened.wait();
        for _ in 0..WORKER_ALLOCATIONS {
            let buffer: Vec<u8> = Vec::with_capacity(64);
            std::hint::black_box(&buffer);
        }
        worker_finished.wait();
    });

    opened.wait();
    start_tracking();
    finished.wait();
    let (allocations, deallocations) = stop_tracking();
    worker.join().expect("worker thread");

    assert_eq!(
        allocations, 0,
        "another thread's {WORKER_ALLOCATIONS} allocations must not be counted"
    );
    assert_eq!(
        deallocations, 0,
        "another thread's frees must not be counted"
    );
}
