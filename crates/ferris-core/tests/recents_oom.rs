use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferris_core::recents::RecentBooks;
use ferris_core::state_paths::RECENT_PATH;
use ferris_hal::{DirEntry, Storage, StorageError};

struct Refusing;

const DISARMED: usize = usize::MAX;
static REFUSED: AtomicUsize = AtomicUsize::new(0);

std::thread_local! {
    // libtest may allocate on a coordinator thread while this test is armed.
    // Refuse only allocations made by the thread exercising RecentBooks.
    static FAIL_AFTER: Cell<usize> = const { Cell::new(DISARMED) };
}

fn should_fail() -> bool {
    FAIL_AFTER
        .try_with(|remaining| match remaining.get() {
            DISARMED => false,
            0 => {
                remaining.set(DISARMED);
                REFUSED.fetch_add(1, Ordering::Relaxed);
                true
            }
            count => {
                remaining.set(count - 1);
                false
            }
        })
        .unwrap_or(false)
}

unsafe impl GlobalAlloc for Refusing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail() {
            core::ptr::null_mut()
        } else {
            unsafe { System.alloc(layout) }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if should_fail() {
            core::ptr::null_mut()
        } else {
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
}

#[global_allocator]
static ALLOCATOR: Refusing = Refusing;

fn refuse_after(successes: usize) {
    REFUSED.store(0, Ordering::Relaxed);
    FAIL_AFTER.with(|remaining| remaining.set(successes));
}

fn assert_refused() {
    FAIL_AFTER.with(|remaining| remaining.set(DISARMED));
    assert_eq!(REFUSED.load(Ordering::Relaxed), 1);
}

struct FixedStorage {
    written: [u8; 64],
    written_len: usize,
    created_dir: bool,
}

impl Default for FixedStorage {
    fn default() -> Self {
        Self {
            written: [0; 64],
            written_len: 0,
            created_dir: false,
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
        if path != RECENT_PATH {
            return Err(StorageError::NotFound);
        }
        let contents = b"/keep.epub\n/new.epub\n";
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

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        matches!(path, "/keep.epub" | "/new.epub")
            .then_some(4)
            .ok_or(StorageError::NotFound)
    }

    fn write_file(&mut self, _path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.written[..bytes.len()].copy_from_slice(bytes);
        self.written_len = bytes.len();
        Ok(())
    }

    fn append_file(&mut self, _path: &str, _bytes: &[u8]) -> Result<(), StorageError> {
        Err(StorageError::Io)
    }

    fn create_dir(&mut self, _path: &str) -> Result<(), StorageError> {
        self.created_dir = true;
        Ok(())
    }

    fn remove_file(&mut self, _path: &str) -> Result<(), StorageError> {
        Err(StorageError::Io)
    }

    fn exists(&mut self, path: &str) -> bool {
        matches!(path, "/keep.epub" | "/new.epub")
    }
}

#[test]
fn load_record_and_save_survive_refused_allocations() {
    let mut storage = FixedStorage::default();

    for allocation in 0..4 {
        refuse_after(allocation);
        let recents = RecentBooks::load(&mut storage);
        assert_refused();
        assert_eq!(recents, Err(StorageError::Io));
        assert_eq!(storage.written_len, 0);
    }
    let recents = RecentBooks::load(&mut storage).expect("retry load");
    assert_eq!(recents.paths(), ["/keep.epub", "/new.epub"]);

    let mut recents = RecentBooks::default();
    refuse_after(1);
    recents.record("/new.epub");
    assert_refused();
    assert!(recents.paths().is_empty());

    recents.record("/keep.epub");
    recents.record("/new.epub");
    refuse_after(0);
    recents.record("/keep.epub");
    assert_refused();
    assert_eq!(recents.paths(), ["/new.epub", "/keep.epub"]);

    refuse_after(0);
    let result = recents.save(&mut storage);
    assert_refused();
    assert_eq!(result, Err(StorageError::Io));
    assert!(!storage.created_dir);
    assert_eq!(storage.written_len, 0);

    recents.save(&mut storage).expect("retry save");
    assert_eq!(
        &storage.written[..storage.written_len],
        b"/new.epub\n/keep.epub\n"
    );
}
