//! Per-book reading positions: which [`Position`] each book was last left at,
//! persisted on storage so a book resumes where you stopped.
//!
//! Kept apart from [`RecentBooks`](crate::recents) on purpose: recents answers
//! "which books", this answers "where in each", and the two files have
//! different lifetimes (a book can drop out of recents while its saved place
//! is still worth keeping if it comes back). Same shape as recents though —
//! a bounded most-recent-first list persisted as plain text, one entry per
//! line as `<block>.<within>@<cache-format> <path>` (the position first so a
//! path may contain spaces). Old unstamped entries still load, but only the
//! stamp lets an EPUB rebuild trust its section-local offset for a fast restore.
//! A torn write at worst forgets a place, never corrupts a book.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use crate::doc::Position;
use crate::state_paths::{FERRIS_DIR, PROGRESS_PATH};

/// How many books keep a saved place. Generous next to the 10-entry recents
/// list — a place is two dozen bytes, and remembering more costs almost
/// nothing.
pub const MAX_ENTRIES: usize = 64;

/// Read cap for the file: [`MAX_ENTRIES`] entries with long paths fit inside
/// this; anything past it is foreign garbage and the tail is dropped.
const FILE_MAX_BYTES: usize = 8192;

/// Reading positions, most-recently-touched first. Never longer than
/// [`MAX_ENTRIES`] by construction.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Progress {
    entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: String,
    pos: Position,
    cache_format: Option<u8>,
}

impl Progress {
    /// Load from storage. A missing/unreadable file = no saved places; a file
    /// truncated at the size cap or corrupt past some point keeps the places
    /// it can still parse (every unparsed book just opens at the start).
    #[must_use]
    pub fn load(storage: &mut dyn Storage) -> Self {
        crate::profile_scope!("progress.load");
        // Heap, not stack: this runs on the firmware main-task stack alongside
        // the SD block cache during the same call (see the same note in
        // `RecentBooks::load`). Fallibly: the reader autosaves places *during*
        // a decode, at the build's heap trough — an infallible buffer here
        // panicked the device mid-book ("memory allocation of 8192 bytes
        // failed"). No memory = no saved places, same as no file.
        let mut buf = Vec::new();
        if buf.try_reserve_exact(FILE_MAX_BYTES).is_err() {
            return Self {
                entries: Vec::new(),
            };
        }
        buf.resize(FILE_MAX_BYTES, 0);
        let n = storage.read_file(PROGRESS_PATH, &mut buf).unwrap_or(0);
        // Salvage the valid UTF-8 prefix: at the FILE_MAX_BYTES cap the read
        // can stop mid-character, and dropping only that incomplete tail (which
        // `parse_line` then rejects) keeps the earlier places instead of
        // throwing every one away.
        // `n` and `valid_up_to()` are both <= buf.len(), so the `&[]` fallbacks
        // are unreachable; an empty slice would just parse to no entries.
        let text = core::str::from_utf8(buf.get(..n).unwrap_or(&[])).unwrap_or_else(|e| {
            core::str::from_utf8(buf.get(..e.valid_up_to()).unwrap_or(&[])).unwrap_or("")
        });
        // Same trough-safety as the buffer above: the list is reserved once,
        // fallibly, and filled without growth (a `collect` here was an
        // infallible doubling at the autosave's worst moment).
        let mut entries = Vec::new();
        if entries.try_reserve_exact(MAX_ENTRIES).is_err() {
            return Self {
                entries: Vec::new(),
            };
        }
        entries.extend(text.lines().filter_map(parse_line).take(MAX_ENTRIES));
        Self { entries }
    }

    /// The saved [`Position`] for `path`, if any.
    #[must_use]
    pub fn position_for(&self, path: &str) -> Option<Position> {
        self.entries.iter().find(|e| e.path == path).map(|e| e.pos)
    }

    /// Whether `path`'s saved EPUB offset was written by this cache format.
    /// Unstamped/older bookmarks remain resumable through the safe full-section
    /// rebuild, but must not steer the target-fragment fast path.
    pub(crate) fn current_cache_position_for(&self, path: &str) -> Option<Position> {
        self.entries
            .iter()
            .find(|e| e.path == path && e.cache_format == Some(crate::book::CACHE_FORMAT))
            .map(|e| e.pos)
    }

    /// Record `path`'s place, moving it to the front and trimming to the
    /// bound. Replacing any earlier place for the same book. A refused
    /// allocation (the trough again) keeps the old entries — this save cycle
    /// is skipped, the next one retries.
    pub fn set(&mut self, path: &str, pos: Position) {
        let mut owned_path = String::new();
        if owned_path.try_reserve_exact(path.len()).is_err() {
            return;
        }
        owned_path.push_str(path);

        let existing = self.entries.iter().position(|e| e.path == path);
        if existing.is_none()
            && self.entries.len() < MAX_ENTRIES
            && self.entries.len() == self.entries.capacity()
            && self.entries.try_reserve(1).is_err()
        {
            return;
        }

        if let Some(index) = existing {
            self.entries.remove(index);
        } else if self.entries.len() == MAX_ENTRIES {
            self.entries.pop();
        }
        self.entries.insert(
            0,
            Entry {
                path: owned_path,
                pos,
                cache_format: Some(crate::book::CACHE_FORMAT),
            },
        );
    }

    /// Persist to storage, creating [`FERRIS_DIR`] if needed. Callers log
    /// failures; the in-memory list stays usable either way.
    pub fn save(&self, storage: &mut dyn Storage) -> Result<(), StorageError> {
        use core::fmt::Write;
        // Reserve the whole encoding up front (a u64 is at most 20 digits), so
        // the `write!`s below never grow the buffer — the autosave runs at the
        // decode's heap trough, where an infallible growth is a panic. An
        // `Err` here just means this save is skipped; the retry cadence
        // (turn count / dwell / idle) tries again.
        let needed: usize = self
            .entries
            .iter()
            .map(|entry| 20 + 1 + 20 + 1 + 3 + 1 + entry.path.len() + 1)
            .sum();
        let mut text = String::new();
        text.try_reserve_exact(needed)
            .map_err(|_| StorageError::Io)?;
        for entry in &self.entries {
            match entry.cache_format {
                Some(format) => {
                    let _ = writeln!(
                        text,
                        "{}.{}@{} {}",
                        entry.pos.block, entry.pos.within, format, entry.path
                    );
                }
                None => {
                    let _ = writeln!(
                        text,
                        "{}.{} {}",
                        entry.pos.block, entry.pos.within, entry.path
                    );
                }
            }
        }
        storage.create_dir(FERRIS_DIR)?;
        storage.write_file(PROGRESS_PATH, text.as_bytes())
    }
}

/// Parse one `<block>.<within>[@<format>] <path>` line; `None` for a malformed
/// line (unparseable position, no path) so foreign content is skipped, not
/// guessed. A bare `<offset>` (no dot) from an older file reads as block
/// `offset`, within 0 — which still resumes on the right page.
fn parse_line(line: &str) -> Option<Entry> {
    let (pos, path) = line.trim().split_once(' ')?;
    if path.is_empty() {
        return None;
    }
    let (pos, cache_format) = match pos.rsplit_once('@') {
        Some((pos, format)) => (pos, Some(format.parse().ok()?)),
        None => (pos, None),
    };
    let pos = match pos.split_once('.') {
        Some((block, within)) => Position {
            block: block.parse().ok()?,
            within: within.parse().ok()?,
        },
        None => Position {
            block: pos.parse().ok()?,
            within: 0,
        },
    };
    Some(Entry {
        path: path.to_string(),
        pos,
        cache_format,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use crate::test_support::MemStorage;

    use super::*;

    /// A position at a block boundary (`within` 0), the common case.
    fn at(block: u64) -> Position {
        Position { block, within: 0 }
    }

    #[test]
    fn set_then_save_then_load_roundtrips() {
        let mut storage = MemStorage::default();
        let mut progress = Progress::default();
        progress.set("/a.txt", at(100));
        // A mid-block position round-trips too (block + within).
        progress.set(
            "/b.txt",
            Position {
                block: 2048,
                within: 37,
            },
        );
        progress.save(&mut storage).expect("save");
        let loaded = Progress::load(&mut storage);
        assert_eq!(
            loaded.position_for("/b.txt"),
            Some(Position {
                block: 2048,
                within: 37
            })
        );
        assert_eq!(loaded.position_for("/a.txt"), Some(at(100)));
        assert_eq!(loaded.position_for("/missing.txt"), None);
        assert_eq!(
            loaded.current_cache_position_for("/b.txt"),
            loaded.position_for("/b.txt")
        );
    }

    #[test]
    fn set_moves_to_front_and_replaces_position() {
        let mut progress = Progress::default();
        progress.set("/a.txt", at(10));
        progress.set("/b.txt", at(20));
        progress.set("/a.txt", at(999));
        assert_eq!(progress.position_for("/a.txt"), Some(at(999)));
        assert_eq!(
            progress.entries.first().map(|e| e.path.as_str()),
            Some("/a.txt")
        );
        assert_eq!(progress.entries.len(), 2);
    }

    #[test]
    fn set_trims_to_the_bound() {
        let mut progress = Progress::default();
        for i in 0..(MAX_ENTRIES + 5) {
            progress.set(&std::format!("/book-{i}.txt"), at(i as u64));
        }
        assert_eq!(progress.entries.len(), MAX_ENTRIES);
        // The oldest were dropped; the most recent survive.
        assert_eq!(progress.position_for("/book-0.txt"), None);
        assert!(progress
            .position_for(&std::format!("/book-{}.txt", MAX_ENTRIES + 4))
            .is_some());
    }

    #[test]
    fn paths_with_spaces_survive_a_roundtrip() {
        let mut storage = MemStorage::default();
        let mut progress = Progress::default();
        progress.set("/My Books/The Silent Meadow.txt", at(123456));
        progress.save(&mut storage).expect("save");
        let loaded = Progress::load(&mut storage);
        assert_eq!(
            loaded.position_for("/My Books/The Silent Meadow.txt"),
            Some(at(123456))
        );
    }

    #[test]
    fn load_skips_blank_and_malformed_lines_and_reads_old_bare_offsets() {
        let mut storage = MemStorage::default();
        // Blank line, a no-position line, and an unparseable one are skipped; a
        // new `block.within` entry and an old bare-`offset` entry both parse.
        storage.seed(
            PROGRESS_PATH,
            b"\n42.5 /ok.txt\ngarbage line\n\n999\n7 /old.txt\n",
        );
        let progress = Progress::load(&mut storage);
        assert_eq!(
            progress.position_for("/ok.txt"),
            Some(Position {
                block: 42,
                within: 5
            })
        );
        assert_eq!(progress.position_for("/old.txt"), Some(at(7))); // bare offset -> within 0
        assert_eq!(progress.current_cache_position_for("/ok.txt"), None);
        assert_eq!(progress.entries.len(), 2);
    }

    #[test]
    fn a_cross_format_stamp_loads_but_is_not_fast_path_eligible() {
        let mut storage = MemStorage::default();
        let old = crate::book::CACHE_FORMAT.saturating_sub(1);
        storage.seed(
            PROGRESS_PATH,
            std::format!("42.5@{old} /book.epub\n").as_bytes(),
        );
        let progress = Progress::load(&mut storage);
        assert_eq!(
            progress.position_for("/book.epub"),
            Some(Position {
                block: 42,
                within: 5
            })
        );
        assert_eq!(progress.current_cache_position_for("/book.epub"), None);
    }

    #[test]
    fn saving_does_not_trust_an_unstamped_position() {
        let mut storage = MemStorage::default();
        storage.seed(PROGRESS_PATH, b"42.5 /old.epub\n");
        let mut progress = Progress::load(&mut storage);
        progress.set("/new.epub", at(7));
        progress.save(&mut storage).expect("save");

        let loaded = Progress::load(&mut storage);
        assert_eq!(
            loaded.position_for("/old.epub"),
            Some(Position {
                block: 42,
                within: 5
            })
        );
        assert_eq!(loaded.current_cache_position_for("/old.epub"), None);
        assert_eq!(loaded.current_cache_position_for("/new.epub"), Some(at(7)));
    }

    #[test]
    fn invalid_utf8_tail_keeps_the_valid_prefix() {
        // A read that stops mid-character (or hits corruption) still yields the
        // places parsed from the valid prefix — it does not forget them all.
        let mut storage = MemStorage::default();
        storage.seed(PROGRESS_PATH, b"42.0 /ok.txt\n\xFF\xFE binary\n");
        let progress = Progress::load(&mut storage);
        assert_eq!(progress.position_for("/ok.txt"), Some(at(42)));
        assert_eq!(progress.entries.len(), 1);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let progress = Progress::load(&mut MemStorage::default());
        assert_eq!(progress, Progress::default());
    }
}
