//! Per-book reading positions: which [`Position`] each book was last left at,
//! persisted on storage so a book resumes where you stopped.
//!
//! Kept apart from [`RecentBooks`](crate::recents) on purpose: recents answers
//! "which books", this answers "where in each", and the two files have
//! different lifetimes (a book can drop out of recents while its saved place
//! is still worth keeping if it comes back). Same shape as recents though —
//! a bounded most-recent-first list persisted as plain text, one entry per
//! line as `<block>.<within>@<cache-format>[:<percent>] <path>` (the position
//! first so a path may contain spaces). The optional whole percentage is the
//! last known display progress for list screens; old unstamped/percent-less
//! entries still load, but only the stamp lets an EPUB rebuild trust its
//! section-local offset for a fast restore. A torn write at worst forgets a
//! place, never corrupts a book.

use alloc::vec::Vec;
use core::ops::Range;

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

/// Longest serialized prefix before a path: two integer positions, the cache
/// stamp, separators, and the trailing space.
const MAX_PREFIX_BYTES: usize = 20 + 1 + 10 + 1 + 3 + 1 + 3 + 1;

/// Reading positions, most-recently-touched first. Never longer than
/// [`MAX_ENTRIES`] by construction.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Progress {
    /// The validated on-disk representation is also the save buffer. It is
    /// tightened after the one-time read and warmed for the active book, so
    /// repeated autosaves reuse one small allocation.
    data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry<'a> {
    path: &'a str,
    pos: Position,
    cache_format: Option<u8>,
    percent: Option<u8>,
}

impl Progress {
    /// Load from storage. A genuinely missing file means no saved places; an
    /// unavailable read or allocation returns an error so a caller cannot save
    /// a fallback over existing bookmarks. A readable file truncated at the
    /// size cap or corrupt past some point keeps the places it can still parse.
    pub fn load(storage: &mut dyn Storage) -> Result<Self, StorageError> {
        crate::profile_scope!("progress.load");
        // Heap, not stack: this runs on the firmware main-task stack alongside
        // the SD block cache during the same call (see the same note in
        // `RecentBooks::load`). Fallibly: the reader autosaves places *during*
        // a decode, at the build's heap trough — an infallible buffer here
        // panicked the device mid-book ("memory allocation of 8192 bytes
        // failed"). Refuse the load instead of making the empty fallback
        // saveable.
        let mut data = Vec::new();
        data.try_reserve_exact(FILE_MAX_BYTES)
            .map_err(|_| StorageError::Io)?;
        data.resize(FILE_MAX_BYTES, 0);
        let n = match storage.read_file(PROGRESS_PATH, &mut data) {
            Ok(n) => n,
            Err(StorageError::NotFound) => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        // Salvage the valid UTF-8 prefix: at the FILE_MAX_BYTES cap the read
        // can stop mid-character, and dropping only that incomplete tail (which
        // `parse_line` then rejects) keeps the earlier places instead of
        // throwing every one away.
        data.truncate(n.min(data.len()));
        let valid = core::str::from_utf8(&data).map_or_else(|e| e.valid_up_to(), str::len);
        data.truncate(valid);

        // Compact valid entries in place. The same allocation remains the
        // canonical model and later save buffer, so loading performs no nested
        // path copies and repeated saves have nothing to allocate or free.
        let mut read = 0;
        let mut write = 0;
        let mut entries = 0;
        while read < data.len() && entries < MAX_ENTRIES {
            let tail = data.get(read..).unwrap_or(&[]);
            let line_end = tail
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(data.len(), |offset| read + offset);
            let next = (line_end + usize::from(line_end < data.len())).min(data.len());
            let keep = data
                .get(read..line_end)
                .and_then(|line| core::str::from_utf8(line).ok())
                .and_then(parse_line)
                .is_some();
            if keep {
                data.copy_within(read..next, write);
                write += next - read;
                entries += 1;
            }
            read = next;
        }
        data.truncate(write);
        data.shrink_to_fit();
        Ok(Self { data })
    }

    /// The saved [`Position`] for `path`, if any.
    #[must_use]
    pub fn position_for(&self, path: &str) -> Option<Position> {
        self.entries()
            .find(|entry| entry.path == path)
            .map(|entry| entry.pos)
    }

    /// The last known whole-book percentage for `path`, if it was computable
    /// when the place was saved.
    #[must_use]
    pub fn percent_for(&self, path: &str) -> Option<u8> {
        self.entries()
            .find(|entry| entry.path == path)
            .and_then(|entry| entry.percent)
    }

    /// Whether `path`'s saved EPUB offset was written by this cache format.
    /// Unstamped/older bookmarks remain resumable through the safe full-section
    /// rebuild, but must not steer the target-fragment fast path.
    pub(crate) fn current_cache_position_for(&self, path: &str) -> Option<Position> {
        self.entries()
            .find(|entry| {
                entry.path == path && entry.cache_format == Some(crate::book::CACHE_FORMAT)
            })
            .map(|entry| entry.pos)
    }

    /// Reserve once, at reader open while the heap is whole, for the largest
    /// position record this book can produce. A refusal is harmless: `set`
    /// retries growth before mutation when a save eventually needs it.
    pub(crate) fn prepare_for(&mut self, path: &str) {
        let Some(record_len) = MAX_PREFIX_BYTES
            .checked_add(path.len())
            .and_then(|n| n.checked_add(1))
        else {
            return;
        };
        let Some((_, final_len)) = self.replacement(path, record_len) else {
            return;
        };
        let additional = final_len.saturating_sub(self.data.len());
        if additional > 0 {
            let _ = self.data.try_reserve_exact(additional);
        }
    }

    /// Record `path`'s place, moving it to the front and trimming to the
    /// bound. Replacing any earlier place for the same book. The loaded buffer
    /// normally has room for the update; any required growth is attempted
    /// before mutation, so a refusal keeps the old entries intact.
    pub fn set(&mut self, path: &str, pos: Position) {
        self.set_with_percent(path, pos, None);
    }

    /// Record a place plus its optional display percentage.
    pub(crate) fn set_with_percent(&mut self, path: &str, pos: Position, percent: Option<u8>) {
        use core::fmt::Write;

        let mut prefix = heapless::String::<48>::new();
        if write!(
            prefix,
            "{}.{}@{}",
            pos.block,
            pos.within,
            crate::book::CACHE_FORMAT
        )
        .is_err()
        {
            return;
        }
        if let Some(percent) = percent.filter(|percent| *percent <= 100) {
            if write!(prefix, ":{percent}").is_err() {
                return;
            }
        }
        if prefix.push(' ').is_err() {
            return;
        }
        let Some(record_len) = prefix
            .len()
            .checked_add(path.len())
            .and_then(|n| n.checked_add(1))
        else {
            return;
        };

        let Some((removed, final_len)) = self.replacement(path, record_len) else {
            return;
        };
        let additional = final_len.saturating_sub(self.data.len());
        if additional > 0 && self.data.try_reserve_exact(additional).is_err() {
            return;
        }

        if let Some(range) = removed {
            let len = self.data.len();
            self.data.copy_within(range.end..len, range.start);
            self.data.truncate(len - range.len());
        }
        let old_len = self.data.len();
        self.data.resize(old_len + record_len, 0);
        self.data.copy_within(0..old_len, record_len);
        let prefix_end = prefix.len();
        let path_end = prefix_end + path.len();
        let Some(prefix_dest) = self.data.get_mut(..prefix_end) else {
            return;
        };
        prefix_dest.copy_from_slice(prefix.as_bytes());
        let Some(path_dest) = self.data.get_mut(prefix_end..path_end) else {
            return;
        };
        path_dest.copy_from_slice(path.as_bytes());
        let Some(newline) = self.data.get_mut(path_end) else {
            return;
        };
        *newline = b'\n';
    }

    /// Persist the already-serialized model, creating [`FERRIS_DIR`] if needed.
    /// Callers log failures; the in-memory list stays usable either way.
    pub fn save(&self, storage: &mut dyn Storage) -> Result<(), StorageError> {
        storage.create_dir(FERRIS_DIR)?;
        storage.write_file(PROGRESS_PATH, &self.data)
    }

    fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        core::str::from_utf8(&self.data)
            .unwrap_or("")
            .lines()
            .filter_map(parse_line)
            .take(MAX_ENTRIES)
    }

    fn entry_count(&self) -> usize {
        self.entries().count()
    }

    fn range_for(&self, path: &str) -> Option<Range<usize>> {
        self.ranges()
            .find(|(entry, _)| entry.path == path)
            .map(|(_, range)| range)
    }

    fn last_range(&self) -> Option<Range<usize>> {
        self.ranges().last().map(|(_, range)| range)
    }

    fn replacement(&self, path: &str, record_len: usize) -> Option<(Option<Range<usize>>, usize)> {
        let removed = self.range_for(path).or_else(|| {
            (self.entry_count() == MAX_ENTRIES)
                .then(|| self.last_range())
                .flatten()
        });
        let removed_len = removed.as_ref().map_or(0, Range::len);
        let final_len = self
            .data
            .len()
            .checked_sub(removed_len)?
            .checked_add(record_len)?;
        Some((removed, final_len))
    }

    fn ranges(&self) -> impl Iterator<Item = (Entry<'_>, Range<usize>)> {
        let mut offset = 0;
        core::str::from_utf8(&self.data)
            .unwrap_or("")
            .split_inclusive('\n')
            .filter_map(move |line| {
                let start = offset;
                offset += line.len();
                parse_line(line.strip_suffix('\n').unwrap_or(line))
                    .map(|entry| (entry, start..offset))
            })
    }
}

/// A bounded, in-memory percentage index sampled from a complete page map.
///
/// The full map can hold thousands of positions and is dropped after resume;
/// keeping at most one mark per whole percentage preserves bounded jump/turn
/// lookups without pinning tens of kilobytes of device heap.
pub(crate) struct PageProgress {
    marks: Vec<Position>,
    total_pages: u32,
    current_page: Option<u32>,
}

impl PageProgress {
    const MAX_MARKS: usize = 101;

    /// Sample a complete page map and report the exact 1-based page number of
    /// `current` when it is one of the canonical starts.
    pub(crate) fn from_starts(starts: &[Position], current: Position) -> Option<Self> {
        let total_pages = u32::try_from(starts.len()).ok()?;
        if total_pages == 0 {
            return None;
        }
        let current_page = starts
            .binary_search_by(|position| position_key(*position).cmp(&position_key(current)))
            .ok()
            .and_then(|index| u32::try_from(index + 1).ok());

        let mark_count = starts.len().min(Self::MAX_MARKS);
        let mut marks = Vec::new();
        marks.try_reserve_exact(mark_count).ok()?;
        for sample in 0..mark_count {
            let index = if mark_count == 1 {
                0
            } else {
                sample * (starts.len() - 1) / (mark_count - 1)
            };
            marks.push(*starts.get(index)?);
        }
        Some(Self {
            marks,
            total_pages,
            current_page,
        })
    }

    /// Whole percentage at `position`, rounded down to the nearest retained
    /// map mark. With 101 marks the error is below one percentage point.
    pub(crate) fn percent_at(&self, position: Position) -> u8 {
        let index = self
            .marks
            .partition_point(|mark| position_key(*mark) <= position_key(position))
            .saturating_sub(1);
        let page = self.sampled_page(index).unwrap_or(1);
        if self.total_pages == 1 {
            100
        } else {
            ((page - 1) * 100 / (self.total_pages - 1)) as u8
        }
    }

    /// Exact page number when `position` itself is one of the retained marks.
    pub(crate) fn marked_page_at(&self, position: Position) -> Option<u32> {
        self.marks
            .binary_search_by(|mark| position_key(*mark).cmp(&position_key(position)))
            .ok()
            .and_then(|index| self.sampled_page(index))
    }

    pub(crate) fn total_pages(&self) -> u32 {
        self.total_pages
    }

    pub(crate) fn current_page(&self) -> Option<u32> {
        self.current_page
    }

    /// The retained page nearest a drafted whole-document percentage.
    pub(crate) fn target(&self, percent: u8) -> Option<(Position, u32)> {
        let last = self.marks.len().checked_sub(1)?;
        let sample = (usize::from(percent.min(100)) * last + 50) / 100;
        Some((*self.marks.get(sample)?, self.sampled_page(sample)?))
    }

    pub(crate) fn refresh_current_page(&mut self, position: Position) -> Option<u32> {
        self.current_page = self.current_page.or_else(|| self.marked_page_at(position));
        self.current_page
    }

    pub(crate) fn turn(&mut self, forward: bool) {
        let Some(page) = self.current_page else {
            return;
        };
        self.current_page = Some(if forward {
            page.saturating_add(1).min(self.total_pages)
        } else {
            page.saturating_sub(1).max(1)
        });
    }

    pub(crate) fn clear_current_page(&mut self) {
        self.current_page = None;
    }

    fn sampled_page(&self, sample: usize) -> Option<u32> {
        let last = self.marks.len().checked_sub(1)?;
        if last == 0 {
            return Some(1);
        }
        let total = usize::try_from(self.total_pages).ok()?;
        u32::try_from(sample * (total - 1) / last + 1).ok()
    }
}

fn position_key(position: Position) -> (u64, u32) {
    (position.block, position.within)
}

/// Parse one `<block>.<within>[@<format>[:<percent>]] <path>` line; `None` for
/// a malformed line (unparseable position, no path) so foreign content is
/// skipped, not guessed. A bare `<offset>` (no dot) from an older file reads as
/// block `offset`, within 0 — which still resumes on the right page.
fn parse_line(line: &str) -> Option<Entry<'_>> {
    let (pos, path) = line.trim().split_once(' ')?;
    if path.is_empty() {
        return None;
    }
    let (pos, cache_format, percent) = match pos.rsplit_once('@') {
        Some((pos, suffix)) => {
            let (format, percent) = suffix
                .split_once(':')
                .map_or((suffix, None), |(format, percent)| {
                    (format, percent.parse::<u8>().ok().filter(|p| *p <= 100))
                });
            (pos, Some(format.parse().ok()?), percent)
        }
        None => (pos, None, None),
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
        path,
        pos,
        cache_format,
        percent,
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
        progress.set_with_percent(
            "/b.txt",
            Position {
                block: 2048,
                within: 37,
            },
            Some(42),
        );
        progress.save(&mut storage).expect("save");
        let loaded = Progress::load(&mut storage).expect("load");
        assert_eq!(
            loaded.position_for("/b.txt"),
            Some(Position {
                block: 2048,
                within: 37
            })
        );
        assert_eq!(loaded.position_for("/a.txt"), Some(at(100)));
        assert_eq!(loaded.percent_for("/b.txt"), Some(42));
        assert_eq!(loaded.percent_for("/a.txt"), None);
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
            progress.entries().next().map(|entry| entry.path),
            Some("/a.txt")
        );
        assert_eq!(progress.entry_count(), 2);
    }

    #[test]
    fn set_trims_to_the_bound() {
        let mut progress = Progress::default();
        for i in 0..(MAX_ENTRIES + 5) {
            progress.set(&std::format!("/book-{i}.txt"), at(i as u64));
        }
        assert_eq!(progress.entry_count(), MAX_ENTRIES);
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
        let loaded = Progress::load(&mut storage).expect("load");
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
        let progress = Progress::load(&mut storage).expect("load");
        assert_eq!(
            progress.position_for("/ok.txt"),
            Some(Position {
                block: 42,
                within: 5
            })
        );
        assert_eq!(progress.position_for("/old.txt"), Some(at(7))); // bare offset -> within 0
        assert_eq!(progress.current_cache_position_for("/ok.txt"), None);
        assert_eq!(progress.percent_for("/ok.txt"), None);
        assert_eq!(progress.entry_count(), 2);
    }

    #[test]
    fn invalid_or_out_of_range_percent_degrades_to_unknown() {
        let mut storage = MemStorage::default();
        storage.seed(
            PROGRESS_PATH,
            b"1.0@12:101 /too-high.txt\n2.0@12:nope /invalid.txt\n",
        );
        let progress = Progress::load(&mut storage).expect("load");
        assert_eq!(progress.position_for("/too-high.txt"), Some(at(1)));
        assert_eq!(progress.position_for("/invalid.txt"), Some(at(2)));
        assert_eq!(progress.percent_for("/too-high.txt"), None);
        assert_eq!(progress.percent_for("/invalid.txt"), None);
    }

    #[test]
    fn a_cross_format_stamp_loads_but_is_not_fast_path_eligible() {
        let mut storage = MemStorage::default();
        let old = crate::book::CACHE_FORMAT.saturating_sub(1);
        storage.seed(
            PROGRESS_PATH,
            std::format!("42.5@{old} /book.epub\n").as_bytes(),
        );
        let progress = Progress::load(&mut storage).expect("load");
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
        let mut progress = Progress::load(&mut storage).expect("load");
        progress.set("/new.epub", at(7));
        progress.save(&mut storage).expect("save");

        let loaded = Progress::load(&mut storage).expect("load");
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
        let progress = Progress::load(&mut storage).expect("load");
        assert_eq!(progress.position_for("/ok.txt"), Some(at(42)));
        assert_eq!(progress.entry_count(), 1);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let mut storage = MemStorage::default();
        let mut progress = Progress::load(&mut storage).expect("missing is empty");
        assert_eq!(progress, Progress::default());

        progress.set("/new.epub", at(3));
        progress
            .save(&mut storage)
            .expect("missing state is saveable");
        assert_eq!(
            Progress::load(&mut storage)
                .expect("reload")
                .position_for("/new.epub"),
            Some(at(3))
        );
    }

    #[test]
    fn page_progress_keeps_every_short_book_page_and_bounds_long_books() {
        let short: std::vec::Vec<_> = (0..5).map(|block| at(block * 10)).collect();
        let short_progress = PageProgress::from_starts(&short, short[2]).expect("short map");
        assert_eq!(short_progress.current_page(), Some(3));
        assert_eq!(short_progress.total_pages(), 5);
        assert_eq!(short_progress.percent_at(short[0]), 0);
        assert_eq!(short_progress.percent_at(short[2]), 50);
        assert_eq!(short_progress.percent_at(short[4]), 100);
        assert_eq!(short_progress.target(0), Some((short[0], 1)));
        assert_eq!(short_progress.target(50), Some((short[2], 3)));
        assert_eq!(short_progress.target(100), Some((short[4], 5)));
        assert_eq!(short_progress.marked_page_at(short[3]), Some(4));

        let long: std::vec::Vec<_> = (0..4096).map(|block| at(block as u64 * 10)).collect();
        let long_progress = PageProgress::from_starts(&long, long[2048]).expect("long map");
        assert_eq!(long_progress.current_page(), Some(2049));
        assert_eq!(long_progress.marks.len(), PageProgress::MAX_MARKS);
        assert!((49..=50).contains(&long_progress.percent_at(long[2048])));
        assert_eq!(long_progress.percent_at(*long.last().unwrap()), 100);
    }
}
