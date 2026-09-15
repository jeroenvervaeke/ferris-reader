//! The library screen's root listing order, replicated so the page can land
//! the cursor on a book it just added (the row index is the only handle the
//! button-driven UI offers). Mirrors `ferris_core::activities::library::browser`:
//! dot-files, the FAT system folder, and the `ferris` state directory are
//! hidden; files need a book extension; directories sort first, then names
//! case-insensitively.

use ferris_hal::Storage;

const BOOK_EXTENSIONS: [&str; 3] = ["epub", "txt", "md"];

/// Row of the root file `path` (`/Name.epub`) in the library listing, or
/// `None` when the library would not show it.
pub fn root_row(storage: &mut dyn Storage, path: &str) -> Option<u32> {
    let name = path.strip_prefix('/')?;
    let mut rows: Vec<(bool, String)> = Vec::new();
    storage
        .read_dir("/", &mut |entry| {
            if visible(entry.name, entry.is_dir) {
                rows.push((entry.is_dir, entry.name.to_owned()));
            }
        })
        .ok()?;
    rows.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
    });
    rows.iter()
        .position(|(is_dir, row)| !is_dir && row == name)
        .map(|row| row as u32)
}

fn visible(name: &str, is_dir: bool) -> bool {
    if name.starts_with('.') || name == "System Volume Information" {
        return false;
    }
    if is_dir {
        return !name.eq_ignore_ascii_case("ferris");
    }
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        BOOK_EXTENSIONS
            .iter()
            .any(|book| ext.eq_ignore_ascii_case(book))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferris_emulator::MemoryStorage;

    fn card(paths: &[&str]) -> MemoryStorage {
        let store = MemoryStorage::new();
        for path in paths {
            store.seed(path, b"x");
        }
        store
    }

    #[test]
    fn rows_follow_the_library_order_dirs_first_then_case_insensitive_names() {
        let mut store = card(&["/Zebra.epub", "/alpha.txt", "/Books/x.epub", "/notes.MD"]);
        assert_eq!(root_row(&mut store, "/alpha.txt"), Some(1));
        assert_eq!(root_row(&mut store, "/notes.MD"), Some(2));
        assert_eq!(root_row(&mut store, "/Zebra.epub"), Some(3));
    }

    #[test]
    fn hidden_and_foreign_entries_neither_list_nor_shift_rows() {
        let mut store = card(&[
            "/.hidden.epub",
            "/System Volume Information/x.epub",
            "/ferris/progress.txt",
            "/photo.jpg",
            "/ok.epub",
        ]);
        assert_eq!(root_row(&mut store, "/ok.epub"), Some(0));
        assert_eq!(root_row(&mut store, "/photo.jpg"), None);
        assert_eq!(root_row(&mut store, "/.hidden.epub"), None);
        assert_eq!(root_row(&mut store, "/missing.epub"), None);
        assert_eq!(root_row(&mut store, "no-slash.epub"), None);
    }
}
