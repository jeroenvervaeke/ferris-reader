//! Recently opened books: a bounded most-recent-first list of book paths,
//! persisted on storage.
//!
//! A bounded most-recent-first store (max 10, move-to-front, prune entries
//! whose file vanished); carries only paths: title/author labels come from
//! the book-cache metadata sidecar ([`crate::book::book_meta`]) at display
//! time, with the file name as the fallback. Persisted as plain text —
//! one path per line — because paths are the whole payload and a torn
//! write at worst loses list entries, never real data.

use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use crate::state_paths::{FERRIS_DIR, RECENT_PATH};

/// List bound: how many recent books are remembered.
pub const MAX_RECENT_BOOKS: usize = 10;

/// Read cap for the recents file: 10 paths comfortably fit; anything
/// longer is foreign garbage and the tail is dropped.
const RECENT_FILE_MAX_BYTES: usize = 4096;

/// The recent-books list, most recent first. Never longer than
/// [`MAX_RECENT_BOOKS`] by construction.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecentBooks {
    paths: Vec<String>,
}

impl RecentBooks {
    /// Load from storage and drop entries whose file no longer exists
    /// (card swapped, book deleted on a computer). A genuinely missing list is
    /// empty; allocation, read, and book-stat failures return an error so a
    /// caller cannot accidentally persist a fallback over the saved list.
    pub fn load(storage: &mut dyn Storage) -> Result<Self, StorageError> {
        // On the heap, not the stack: this runs synchronously on the
        // firmware's main-task stack (inside `App::handle_event`), which
        // also carries the SD block cache and LFN buffers during the same
        // call — a 4KB stack frame here would eat into that headroom. And
        // fallibly, because it can run while a decode holds the heap at its
        // trough. Refuse the load instead of manufacturing an authoritative
        // empty list that a caller could persist over the saved one.
        let mut buf = Vec::new();
        buf.try_reserve_exact(RECENT_FILE_MAX_BYTES)
            .map_err(|_| StorageError::Io)?;
        buf.resize(RECENT_FILE_MAX_BYTES, 0);
        let n = match storage.read_file(RECENT_PATH, &mut buf) {
            Ok(n) => n,
            Err(StorageError::NotFound) => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        // `n` is the byte count read into `buf`, so `n <= buf.len()` and the
        // `&[]` fallback is unreachable.
        let text = core::str::from_utf8(buf.get(..n).unwrap_or(&[])).unwrap_or("");
        let mut paths = Vec::new();
        paths
            .try_reserve_exact(MAX_RECENT_BOOKS)
            .map_err(|_| StorageError::Io)?;
        for path in text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(MAX_RECENT_BOOKS)
        {
            match storage.len(path) {
                Ok(_) => {}
                Err(StorageError::NotFound) => continue,
                Err(error) => return Err(error),
            }
            let mut owned_path = String::new();
            owned_path
                .try_reserve_exact(path.len())
                .map_err(|_| StorageError::Io)?;
            owned_path.push_str(path);
            paths.push(owned_path);
        }
        Ok(Self { paths })
    }

    /// The paths, most recent first.
    #[must_use]
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Record a book as just opened: move-to-front, trim to the bound. A
    /// refused allocation leaves the list unchanged.
    pub fn record(&mut self, path: &str) {
        let mut owned_path = String::new();
        if owned_path.try_reserve_exact(path.len()).is_err() {
            return;
        }
        owned_path.push_str(path);

        let existing = self.paths.iter().position(|p| p == path);
        if existing.is_none()
            && self.paths.len() < MAX_RECENT_BOOKS
            && self.paths.len() == self.paths.capacity()
            && self.paths.try_reserve(1).is_err()
        {
            return;
        }

        if let Some(index) = existing {
            self.paths.remove(index);
        } else if self.paths.len() == MAX_RECENT_BOOKS {
            self.paths.pop();
        }
        self.paths.insert(0, owned_path);
    }

    /// Remove one entry (the Recent Books screen's long-press action).
    /// Out-of-range indices are ignored.
    pub fn remove(&mut self, index: usize) {
        if index < self.paths.len() {
            self.paths.remove(index);
        }
    }

    /// Persist to storage, creating [`FERRIS_DIR`] if needed. Callers log
    /// failures; the in-memory list stays usable either way.
    pub fn save(&self, storage: &mut dyn Storage) -> Result<(), StorageError> {
        let needed = self.paths.iter().map(|path| path.len() + 1).sum();
        let mut text = String::new();
        text.try_reserve_exact(needed)
            .map_err(|_| StorageError::Io)?;
        for path in &self.paths {
            text.push_str(path);
            text.push('\n');
        }
        storage.create_dir(FERRIS_DIR)?;
        storage.write_file(RECENT_PATH, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use crate::test_support::MemStorage;

    use super::*;

    fn storage_with_books(books: &[&str]) -> MemStorage {
        let mut storage = MemStorage::default();
        for book in books {
            storage.seed(book, b"book bytes");
        }
        storage
    }

    #[test]
    fn record_then_save_then_load_roundtrips() {
        let mut storage = storage_with_books(&["/a.epub", "/b.txt"]);
        let mut recents = RecentBooks::default();
        recents.record("/a.epub");
        recents.record("/b.txt");
        recents.save(&mut storage).expect("save");
        let loaded = RecentBooks::load(&mut storage).expect("load");
        assert_eq!(loaded.paths(), ["/b.txt", "/a.epub"]);
    }

    #[test]
    fn record_moves_existing_entry_to_front() {
        let mut recents = RecentBooks::default();
        recents.record("/a.epub");
        recents.record("/b.epub");
        recents.record("/a.epub");
        assert_eq!(recents.paths(), ["/a.epub", "/b.epub"]);
    }

    #[test]
    fn record_trims_to_the_bound() {
        let mut recents = RecentBooks::default();
        for i in 0..15 {
            recents.record(&std::format!("/book-{i}.epub"));
        }
        assert_eq!(recents.paths().len(), MAX_RECENT_BOOKS);
        assert_eq!(recents.paths()[0], "/book-14.epub");
        assert_eq!(recents.paths()[9], "/book-5.epub");
    }

    #[test]
    fn load_prunes_missing_files() {
        let mut storage = storage_with_books(&["/kept.epub"]);
        storage.seed(RECENT_PATH, b"/kept.epub\n/deleted.epub\n");
        let recents = RecentBooks::load(&mut storage).expect("load");
        assert_eq!(recents.paths(), ["/kept.epub"]);
    }

    #[test]
    fn load_read_or_stat_failure_is_not_a_saveable_list() {
        let mut storage = storage_with_books(&["/a.epub", "/b.epub"]);
        storage.seed(RECENT_PATH, b"/a.epub\n/b.epub\n");
        let saved = storage.files.get(RECENT_PATH).cloned();

        storage.fail_next_read = Some(StorageError::Io);
        assert_eq!(RecentBooks::load(&mut storage), Err(StorageError::Io));
        assert_eq!(storage.files.get(RECENT_PATH).cloned(), saved);

        storage.fail_next_len = Some(StorageError::NotAvailable);
        assert_eq!(
            RecentBooks::load(&mut storage),
            Err(StorageError::NotAvailable)
        );
        assert_eq!(storage.files.get(RECENT_PATH).cloned(), saved);

        assert_eq!(
            RecentBooks::load(&mut storage).expect("retry").paths(),
            ["/a.epub", "/b.epub"]
        );
    }

    #[test]
    fn load_missing_file_is_empty() {
        let mut storage = MemStorage::default();
        let mut recents = RecentBooks::load(&mut storage).expect("missing is empty");
        assert_eq!(recents.paths(), &[] as &[String]);

        storage.seed("/new.epub", b"book");
        recents.record("/new.epub");
        recents
            .save(&mut storage)
            .expect("missing state is saveable");
        assert_eq!(
            RecentBooks::load(&mut storage).expect("reload").paths(),
            ["/new.epub"]
        );
    }

    #[test]
    fn load_tolerates_garbage_and_blank_lines() {
        let mut storage = storage_with_books(&["/ok.txt"]);
        storage.seed(RECENT_PATH, b"\n\n/ok.txt\n\xFF\xFE binary junk\n");
        let recents = RecentBooks::load(&mut storage).expect("load");
        // Invalid UTF-8 empties the whole parse rather than guessing.
        assert_eq!(recents.paths(), &[] as &[String]);

        storage.seed(RECENT_PATH, b"\n  \n/ok.txt\n");
        assert_eq!(
            RecentBooks::load(&mut storage).expect("load").paths(),
            ["/ok.txt"]
        );
    }

    #[test]
    fn remove_drops_one_entry_and_ignores_out_of_range() {
        let mut recents = RecentBooks::default();
        recents.record("/a.epub");
        recents.record("/b.epub");
        recents.remove(1);
        assert_eq!(recents.paths(), ["/b.epub"]);
        recents.remove(5);
        assert_eq!(recents.paths(), ["/b.epub"]);
    }

    #[test]
    fn save_on_broken_storage_reports_the_error() {
        let mut storage = MemStorage {
            broken: true,
            ..MemStorage::default()
        };
        let mut recents = RecentBooks::default();
        recents.record("/a.epub");
        assert_eq!(recents.save(&mut storage), Err(StorageError::NotAvailable));
    }
}
