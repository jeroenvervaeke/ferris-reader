//! The file-browser *model*: where we are in the storage tree, what's
//! listed, and what's selected. Pure navigation over a [`Storage`] — no
//! rendering and no `Outcome`/refresh concepts (the activity maps browser
//! results onto those). Split out of `LibraryActivity` so the navigation
//! logic is unit-testable without the emulator and the activity stays a
//! thin view.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ferris_hal::{DirEntry, Storage, StorageError};

use crate::Direction;

/// File extensions the browser shows (case-insensitive), matching the
/// formats the reader supports.
pub(super) const BOOK_EXTENSIONS: [&str; 3] = ["epub", "txt", "md"];

/// Listing cap per directory (200 entries). Beyond it a directory is marked
/// truncated.
const MAX_DIR_ENTRIES: usize = 200;

/// One visible entry of the current directory.
pub(super) struct Entry {
    pub(super) name: String,
    pub(super) is_dir: bool,
}

/// Result of confirming the current selection.
pub(super) enum Opened {
    /// Descended into a directory; the browser now lists its contents.
    Directory,
    /// A book was chosen; its absolute path.
    Book(String),
}

/// Result of a Back / ascend.
pub(super) enum Ascend {
    /// Climbed to the parent directory.
    Moved,
    /// Already at the root — the caller should leave the browser.
    LeftRoot,
}

/// Current directory, its (filtered, sorted, capped) listing, and the
/// selected row. Navigation reads the medium on demand — one `read_dir`
/// per directory change.
pub(super) struct FileBrowser {
    /// Current directory, absolute; `"/"` is the storage root.
    path: String,
    /// Reusable entry slots. The visible, sorted listing is the prefix ending
    /// at `entry_count`; spare slots retain their filename capacity.
    entries: Vec<Entry>,
    entry_count: usize,
    selected: usize,
    /// Why the listing is empty, when it failed (no card / IO error).
    error: Option<StorageError>,
    /// The directory holds more than [`MAX_DIR_ENTRIES`] entries.
    truncated: bool,
}

impl FileBrowser {
    /// Open at the storage root.
    pub(super) fn open(storage: &mut dyn Storage) -> Self {
        let mut browser = Self {
            path: String::from("/"),
            entries: Vec::new(),
            entry_count: 0,
            selected: 0,
            error: None,
            truncated: false,
        };
        browser.load(storage);
        browser
    }

    pub(super) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn entries(&self) -> &[Entry] {
        self.entries.get(..self.entry_count).unwrap_or_default()
    }

    pub(super) fn selected(&self) -> usize {
        self.selected
    }

    pub(super) fn error(&self) -> Option<StorageError> {
        self.error
    }

    pub(super) fn truncated(&self) -> bool {
        self.truncated
    }

    pub(super) fn selected_entry(&self) -> Option<&Entry> {
        self.entries().get(self.selected)
    }

    /// Current directory plus the selected book's base name. Directories are
    /// not decode candidates.
    pub(super) fn selected_book(&self) -> Option<(&str, &str)> {
        self.selected_entry()
            .filter(|entry| !entry.is_dir)
            .map(|entry| (self.path.as_str(), entry.name.as_str()))
    }

    /// Retry the current directory after a storage failure.
    pub(super) fn reload(&mut self, storage: &mut dyn Storage) {
        self.load(storage);
    }

    /// Move the selection ±1 with wrap. Returns whether anything moved
    /// (false on an empty listing).
    pub(super) fn move_selection(&mut self, direction: Direction) -> bool {
        let len = self.entry_count;
        if len == 0 {
            return false;
        }
        self.selected = match (direction, self.selected) {
            (Direction::Forward, i) => (i + 1) % len,
            (Direction::Backward, 0) => len - 1,
            (Direction::Backward, i) => i - 1,
        };
        true
    }

    /// Jump to the first entry of the next/previous page, wrapping (the
    /// held-button continuous page scroll). `page_size` is how many rows the
    /// screen shows. Returns whether anything moved.
    pub(super) fn page(&mut self, page_size: usize, direction: Direction) -> bool {
        let len = self.entry_count;
        if len == 0 {
            return false;
        }
        let page = page_size.max(1);
        let current_start = (self.selected / page) * page;
        self.selected = match direction {
            Direction::Forward => {
                let start = current_start + page;
                if start >= len {
                    0
                } else {
                    start
                }
            }
            Direction::Backward if current_start == 0 => ((len - 1) / page) * page,
            Direction::Backward => current_start - page,
        };
        true
    }

    /// Confirm on the selection: descend into a directory (the browser now
    /// lists it) or return the chosen book's absolute path. `None` if the
    /// listing is empty.
    pub(super) fn open_selected(&mut self, storage: &mut dyn Storage) -> Option<Opened> {
        let entry = self.entries().get(self.selected)?;
        if entry.is_dir {
            self.path = child_path(&self.path, &entry.name);
            self.load(storage);
            Some(Opened::Directory)
        } else {
            Some(Opened::Book(child_path(&self.path, &entry.name)))
        }
    }

    /// Climb one level, re-selecting the directory we came out of. At the
    /// root there is nowhere to go — signals the caller to leave.
    pub(super) fn ascend(&mut self, storage: &mut dyn Storage) -> Ascend {
        if self.path == "/" {
            return Ascend::LeftRoot;
        }
        let child = match self.path.rfind('/') {
            Some(0) => {
                // `rfind('/')` returns a byte index at an ASCII '/', so slicing
                // past it stays on a char boundary; the "" fallback is unreachable.
                let child = self.path.get(1..).unwrap_or("").to_string();
                self.path = String::from("/");
                child
            }
            Some(cut) => {
                let child = self.path.get(cut + 1..).unwrap_or("").to_string();
                self.path.truncate(cut);
                child
            }
            None => unreachable!("path is always absolute"),
        };
        self.load(storage);
        self.selected = self
            .entries()
            .iter()
            .position(|e| e.is_dir && e.name == child)
            .unwrap_or(0);
        Ascend::Moved
    }

    /// Jump straight to the root. Returns whether anything changed.
    pub(super) fn jump_to_root(&mut self, storage: &mut dyn Storage) -> bool {
        if self.path == "/" {
            return false;
        }
        self.path = String::from("/");
        self.load(storage);
        true
    }

    /// (Re)list the current directory: filter to visible entries, cap at
    /// [`MAX_DIR_ENTRIES`], directories first then case-insensitive by name
    /// (ASCII-insensitive with byte order as a stable tiebreak for non-ASCII
    /// names). Allocation refusal leaves a sorted partial listing, marked
    /// truncated and with a storage error; the retained slots remain reusable.
    fn load(&mut self, storage: &mut dyn Storage) {
        self.selected = 0;
        let at_root = self.path == "/";
        let mut entry_count = 0;
        let mut truncated = false;
        let mut allocation_failed = false;
        let entries = &mut self.entries;
        let result = storage.read_dir(&self.path, &mut |entry| {
            if allocation_failed || !is_visible(&entry, at_root) {
                return;
            }
            if entry_count >= MAX_DIR_ENTRIES {
                truncated = true;
                return;
            }
            if entry_count == entries.len() {
                if entries.try_reserve(1).is_err() {
                    allocation_failed = true;
                    return;
                }
                entries.push(Entry {
                    name: String::new(),
                    is_dir: entry.is_dir,
                });
            }
            let Some(slot) = entries.get_mut(entry_count) else {
                allocation_failed = true;
                return;
            };
            slot.name.clear();
            if slot.name.try_reserve_exact(entry.name.len()).is_err() {
                allocation_failed = true;
                return;
            }
            slot.name.push_str(entry.name);
            slot.is_dir = entry.is_dir;
            entry_count += 1;
        });
        if let Some(visible) = entries.get_mut(..entry_count) {
            visible.sort_unstable_by(|a, b| {
                b.is_dir.cmp(&a.is_dir).then_with(|| {
                    let a = a.name.bytes().map(|c| c.to_ascii_lowercase());
                    let b = b.name.bytes().map(|c| c.to_ascii_lowercase());
                    a.cmp(b)
                })
            });
        } else {
            entry_count = 0;
            allocation_failed = true;
        }
        self.entry_count = entry_count;
        self.error = result
            .err()
            .or(allocation_failed.then_some(StorageError::Io));
        self.truncated = truncated || allocation_failed;
    }
}

/// Absolute path of `name` inside directory `dir`.
fn child_path(dir: &str, name: &str) -> String {
    let mut path = String::from(dir);
    if path != "/" {
        path.push('/');
    }
    path.push_str(name);
    path
}

/// Entry filter: dotfiles and the Windows metadata
/// directory never show; the ferris state directory hides at the root
/// (case-insensitive — FAT reports it as its uppercase short name); files
/// must carry a book extension; directories otherwise always show.
fn is_visible(entry: &DirEntry<'_>, at_root: bool) -> bool {
    if entry.name.starts_with('.') || entry.name == "System Volume Information" {
        return false;
    }
    if at_root && entry.is_dir && entry.name.eq_ignore_ascii_case("ferris") {
        return false;
    }
    if entry.is_dir {
        return true;
    }
    extension(entry.name)
        .map(|ext| BOOK_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
        .unwrap_or(false)
}

fn extension(name: &str) -> Option<&str> {
    name.rsplit_once('.').map(|(_, ext)| ext)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use crate::test_support::MemStorage;

    use super::*;

    fn browser_with(files: &[&str]) -> (MemStorage, FileBrowser) {
        let mut storage = MemStorage::default();
        for f in files {
            storage.seed(f, b"x");
        }
        let browser = FileBrowser::open(&mut storage);
        (storage, browser)
    }

    fn names(browser: &FileBrowser) -> std::vec::Vec<std::string::String> {
        browser.entries().iter().map(|e| e.name.clone()).collect()
    }

    #[test]
    fn lists_dirs_first_then_files_case_insensitively() {
        let (_s, browser) = browser_with(&["/Zebra.epub", "/alpha.txt", "/Books/x.epub"]);
        assert_eq!(names(&browser), ["Books", "alpha.txt", "Zebra.epub"]);
        assert!(browser.entries()[0].is_dir);
    }

    #[test]
    fn hides_dotfiles_state_dir_and_foreign_extensions() {
        let (_s, browser) = browser_with(&[
            "/notes.pdf",
            "/.hidden.epub",
            "/ferris/settings.bin",
            "/System Volume Information/x.epub",
            "/ok.txt",
        ]);
        assert_eq!(names(&browser), ["ok.txt"]);
    }

    #[test]
    fn move_selection_wraps_and_reports_change() {
        let (_s, mut browser) = browser_with(&["/a.txt", "/b.txt"]);
        assert_eq!(browser.selected(), 0);
        assert!(browser.move_selection(Direction::Backward)); // wrap up to last
        assert_eq!(browser.selected(), 1);
        assert!(browser.move_selection(Direction::Forward)); // wrap down to first
        assert_eq!(browser.selected(), 0);
    }

    #[test]
    fn move_selection_on_empty_is_a_no_op() {
        let mut storage = MemStorage::default();
        let mut browser = FileBrowser::open(&mut storage);
        assert!(!browser.move_selection(Direction::Forward));
        assert_eq!(browser.selected(), 0);
    }

    #[test]
    fn page_jumps_by_page_and_wraps() {
        let files: std::vec::Vec<std::string::String> =
            (0..40).map(|i| std::format!("/book-{i:02}.txt")).collect();
        let refs: std::vec::Vec<&str> = files.iter().map(|s| s.as_str()).collect();
        let (_s, mut browser) = browser_with(&refs);
        assert!(browser.page(15, Direction::Forward));
        assert_eq!(browser.selected(), 15);
        assert!(browser.page(15, Direction::Forward));
        assert_eq!(browser.selected(), 30);
        assert!(browser.page(15, Direction::Forward)); // 45 >= 40 -> wrap to 0
        assert_eq!(browser.selected(), 0);
        assert!(browser.page(15, Direction::Backward)); // from page 0 -> last page start
        assert_eq!(browser.selected(), 30);
    }

    #[test]
    fn open_selected_descends_into_a_directory() {
        let (mut storage, mut browser) = browser_with(&["/Dir/inner.txt"]);
        assert!(matches!(
            browser.open_selected(&mut storage),
            Some(Opened::Directory)
        ));
        assert_eq!(browser.path(), "/Dir");
        assert_eq!(names(&browser), ["inner.txt"]);
    }

    #[test]
    fn open_selected_returns_the_book_path() {
        let (mut storage, mut browser) = browser_with(&["/Dir/inner.txt"]);
        browser.open_selected(&mut storage); // into /Dir
        assert!(matches!(
            browser.open_selected(&mut storage),
            Some(Opened::Book(p)) if p == "/Dir/inner.txt"
        ));
    }

    #[test]
    fn open_selected_on_empty_is_none() {
        let mut storage = MemStorage::default();
        let mut browser = FileBrowser::open(&mut storage);
        assert!(browser.open_selected(&mut storage).is_none());
    }

    #[test]
    fn ascend_reselects_the_directory_left_and_leaves_at_root() {
        let (mut storage, mut browser) = browser_with(&["/Dir/inner.txt", "/top.txt"]);
        browser.open_selected(&mut storage); // into /Dir (index 0)
        assert!(matches!(browser.ascend(&mut storage), Ascend::Moved));
        assert_eq!(browser.path(), "/");
        // Re-selected [Dir], which sorts first.
        assert_eq!(
            browser.selected_entry().map(|e| e.name.as_str()),
            Some("Dir")
        );
        assert!(matches!(browser.ascend(&mut storage), Ascend::LeftRoot));
    }

    #[test]
    fn jump_to_root_from_depth_and_noop_at_root() {
        let (mut storage, mut browser) = browser_with(&["/a/b/deep.txt"]);
        browser.open_selected(&mut storage); // /a
        browser.open_selected(&mut storage); // /a/b
        assert_eq!(browser.path(), "/a/b");
        assert!(browser.jump_to_root(&mut storage));
        assert_eq!(browser.path(), "/");
        assert!(!browser.jump_to_root(&mut storage)); // already root
    }

    #[test]
    fn truncated_flag_set_past_the_cap() {
        let files: std::vec::Vec<std::string::String> = (0..MAX_DIR_ENTRIES + 5)
            .map(|i| std::format!("/b{i:03}.txt"))
            .collect();
        let refs: std::vec::Vec<&str> = files.iter().map(|s| s.as_str()).collect();
        let (_s, browser) = browser_with(&refs);
        assert_eq!(browser.entries().len(), MAX_DIR_ENTRIES);
        assert!(browser.truncated());
    }

    #[test]
    fn no_card_surfaces_as_error() {
        let mut storage = MemStorage {
            broken: true,
            ..MemStorage::default()
        };
        let browser = FileBrowser::open(&mut storage);
        assert_eq!(browser.error(), Some(StorageError::NotAvailable));
        assert!(browser.entries().is_empty());
    }
}
