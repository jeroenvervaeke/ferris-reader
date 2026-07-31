//! Structured block-cache documents and section-local navigation.
//!
//! EPUB records remain independently seekable and borrow directly from the
//! caller's read buffer. Their byte layout and codec live in the private
//! `codec` module; this module owns storage addressing and navigation.

use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::Storage;

use super::{DocError, Document, Read, RecordWindow};

mod codec;

use codec::decode_block;
pub(crate) use codec::{inline_id_field_offset, patch_inline_dims, record_boundary};
pub use codec::{
    write_caption, write_heading, write_image, write_list_end, write_list_item, write_paragraph,
    write_pre, write_quote, write_rule, write_table_cell, write_table_end, write_table_row,
    MAX_BLOCK_TEXT,
};

/// A book stored as a stream of block records (the EPUB block cache). Stateless
/// and seek-based, exactly like [`super::text::TextDocument`]: a byte offset
/// names a record, and reading re-opens the file through [`Storage`].
pub struct StructuredDocument {
    path: String,
}

impl StructuredDocument {
    #[must_use]
    pub fn new(path: String) -> Self {
        Self { path }
    }
}

impl Document for StructuredDocument {
    fn block_at<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
    ) -> Result<Option<Read<'b>>, DocError> {
        let n = storage.read_at(&self.path, at, buf)?;
        if n == 0 {
            return Ok(None); // nothing at `at`: end of document
        }
        // A record fits within `MAX_BLOCK_TEXT` + a few header bytes, well under
        // the read buffer, so one read always holds a whole record. A record
        // that does not parse (a stale offset into an older cache, a corrupt
        // card) is treated as end-of-document rather than decoded into garbage.
        let Some(record) = buf.get(..n) else {
            return Ok(None);
        };
        let Some((block, len, continues)) = decode_block(record) else {
            return Ok(None);
        };
        Ok(Some(Read {
            block,
            next: at + len as u64,
            page_break_before: None,
            ends_paragraph: !continues,
        }))
    }

    fn block_at_windowed<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
        window: &mut RecordWindow,
    ) -> Result<Option<Read<'b>>, DocError> {
        let cached = window.bytes_from(at, buf).and_then(decode_block).is_some();
        if !cached {
            window.clear();
            let n = storage.read_at(&self.path, at, buf)?;
            window.replace(at, n);
        }
        let Some((block, len, continues)) = window.bytes_from(at, buf).and_then(decode_block)
        else {
            return Ok(None);
        };
        Ok(Some(Read {
            block,
            next: at + len as u64,
            page_break_before: None,
            ends_paragraph: !continues,
        }))
    }
}

/// Tag bit marking a [`Position`](super::Position) `block` value as
/// **section-encoded**: the low 32 bits are a byte offset *within* a spine
/// section's cache file, bits 32–62 the section index. Section-local addressing
/// is what lets the builder decode sections out of order (a saved place's
/// section first) and still hand the reader a stable position: the section
/// index never moves when other sections re-decode to different lengths. A
/// `block` of 0 (the untagged [`Position::default`](super::Position)) always
/// means the start of the book; any other untagged value is a legacy flat
/// offset from a pre-tag session — translate it with [`translate_flat`] before
/// seeking.
pub const SECTION_POS_TAG: u64 = 1 << 63;

/// Mask of the section-local byte offset within a tagged position.
const LOCAL_MASK: u64 = u32::MAX as u64;

/// A byte offset within one EPUB spine section.
///
/// This is the decoded form of a section-tagged [`Position`](super::Position)
/// block. Keeping the two coordinates together prevents section indices and
/// local byte offsets from being passed or unpacked in the wrong order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionOffset {
    pub section: usize,
    pub local: u64,
}

impl SectionOffset {
    #[must_use]
    pub const fn new(section: usize, local: u64) -> Self {
        Self { section, local }
    }
}

/// Encode `(section, local byte offset)` as a position `block` value. The
/// start of the book — `(0, 0)` — encodes as the untagged `0`
/// ([`Position::default`](super::Position)): the two spellings would compare
/// unequal while naming the same page, so only one canonical form ever exists.
#[must_use]
pub fn section_position(section: usize, local: u64) -> u64 {
    if section == 0 && local == 0 {
        return 0;
    }
    SECTION_POS_TAG | ((section as u64) << 32) | (local & LOCAL_MASK)
}

/// Split a tagged position back into `(section, local offset)`. Untagged 0 (the
/// start of the book) maps to `(0, 0)`; any other untagged value is a legacy
/// flat offset this document cannot address — `None`.
#[must_use]
pub fn split_section_position(block: u64) -> Option<SectionOffset> {
    if block & SECTION_POS_TAG == 0 {
        return (block == 0).then_some(SectionOffset::new(0, 0));
    }
    let section = ((block & !SECTION_POS_TAG) >> 32) as usize;
    Some(SectionOffset::new(section, block & LOCAL_MASK))
}

/// A book stored as **one file per spine section** (the incremental EPUB cache
/// under `<CACHE_DIR>/<key>/N.fbk`), paged as a single continuous document.
///
/// A page position is a [`SECTION_POS_TAG`]-encoded `(section, local offset)`
/// pair, so [`Position`](super::Position) stays an opaque `u64` and the
/// paginator needs no changes. Reading past a fully-decoded section's end chains
/// into the next *readable* section (skipping empty ones); reaching a section
/// the build has not decoded yet ends the document there, so out-of-order
/// decode gaps are never paged across. As a background build progresses,
/// `block_at` re-reads the completion marker on a miss, so the document reveals
/// new content with no back-channel from the reader.
pub struct SectionedDocument {
    /// Reused canonical section path; `None` when its open-time reserve failed.
    section_path: Option<crate::book::SectionPath>,
    /// The completion marker recording which sections are decoded.
    marker: String,
    /// Decoded-set snapshot from the marker, refreshed on a read miss.
    state: crate::book::CacheState,
    /// Session-only saved-page stream used until its canonical section is
    /// marked complete. Never inferred from disk, so an interrupted fragment
    /// cannot become trusted on the next open.
    fragment: Option<crate::book::TargetFragment>,
}

impl SectionedDocument {
    #[must_use]
    pub fn new(dir: String, marker: String, storage: &mut dyn Storage) -> Self {
        let state = crate::book::read_cache_state(&marker, storage);
        let section_path = crate::book::SectionPath::from_dir(dir, state.total.saturating_sub(1));
        Self {
            section_path,
            marker,
            state,
            fragment: None,
        }
    }

    pub(crate) fn with_fragment(
        dir: String,
        marker: String,
        fragment: Option<crate::book::TargetFragment>,
        storage: &mut dyn Storage,
    ) -> Self {
        let mut doc = Self::new(dir, marker, storage);
        doc.fragment = fragment;
        doc
    }

    /// One attempt to locate the record at `(section, local)` without touching
    /// the marker: chain across fully-decoded section ends to the next readable
    /// section, read the record's bytes into `buf`, and return where it was
    /// found — `(section, local, byte count)`, the record bytes left in `buf`
    /// for the caller to decode. `Ok(None)` is a *miss* — no readable content
    /// there right now — which the caller may retry after a marker refresh.
    /// Returns only scalars so `buf`'s borrow ends with the call.
    fn locate(
        &mut self,
        section: usize,
        local: u64,
        storage: &mut dyn Storage,
        buf: &mut [u8],
    ) -> Result<Option<(usize, u64, usize)>, DocError> {
        let mut section = section;
        let mut local = local;
        loop {
            if !self.state.readable(section) {
                return Ok(None);
            }
            let fragment = self.fragment.as_ref().filter(|fragment| {
                fragment.section == section
                    && !self.state.decoded(section)
                    && local >= fragment.start
            });
            let (path, offset) = if let Some(fragment) = fragment {
                (fragment.path.as_str(), local - fragment.start)
            } else {
                let Some(path) = self.section_path.as_mut() else {
                    return Err(ferris_hal::StorageError::Io.into());
                };
                (path.set(section), local)
            };
            let n = match storage.read_at(path, offset, buf) {
                Ok(n) => n,
                // The frontier section's file may not exist yet (nothing flushed);
                // a decoded section's missing file reads as end-of-content, the
                // same degradation a zero-length one gives.
                Err(ferris_hal::StorageError::NotFound) => 0,
                Err(e) => return Err(e.into()),
            };
            if n == 0 {
                // At (or past) this section's end. A fully-decoded section chains
                // into the next readable one; the in-flight frontier just has no
                // more content *yet*.
                if self.state.decoded(section) && section < self.state.total {
                    section += 1;
                    local = 0;
                    continue;
                }
                return Ok(None);
            }
            if buf.get(..n).and_then(decode_block).is_none() {
                return Ok(None); // truncated / stale tail: end of content
            }
            return Ok(Some((section, local, n)));
        }
    }
}

impl Document for SectionedDocument {
    fn block_at<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
    ) -> Result<Option<Read<'b>>, DocError> {
        let Some(position) = split_section_position(at) else {
            return Ok(None); // a legacy flat offset: not addressable here
        };
        let SectionOffset { section, local } = position;
        let located = match self.locate(section, local, storage, buf)? {
            Some(hit) => Some(hit),
            None => {
                // A miss may just mean the background build moved past our
                // snapshot: refresh the decoded-set once and retry.
                self.state = crate::book::read_cache_state(&self.marker, storage);
                self.locate(section, local, storage, buf)?
            }
        };
        let Some((section, local, n)) = located else {
            return Ok(None);
        };
        // `locate` verified this exact parse, so the `None` arms are unreachable.
        let Some((block, len, continues)) = buf.get(..n).and_then(decode_block) else {
            return Ok(None);
        };
        Ok(Some(Read {
            block,
            next: section_position(section, local + len as u64),
            page_break_before: (section > 0 && local == 0).then(|| section_position(section, 0)),
            ends_paragraph: !continues,
        }))
    }

    fn block_at_windowed<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
        window: &mut RecordWindow,
    ) -> Result<Option<Read<'b>>, DocError> {
        let Some(position) = split_section_position(at) else {
            return Ok(None);
        };
        let SectionOffset {
            mut section,
            mut local,
        } = position;
        let window_at = raw_section_position(section, local);
        let cached = window
            .bytes_from(window_at, buf)
            .and_then(decode_block)
            .is_some();
        if !cached {
            window.clear();
            let located = match self.locate(section, local, storage, buf)? {
                Some(hit) => Some(hit),
                None => {
                    self.state = crate::book::read_cache_state(&self.marker, storage);
                    self.locate(section, local, storage, buf)?
                }
            };
            let Some((found_section, found_local, n)) = located else {
                return Ok(None);
            };
            section = found_section;
            local = found_local;
            window.replace(raw_section_position(section, local), n);
        }
        let Some((block, len, continues)) = window
            .bytes_from(raw_section_position(section, local), buf)
            .and_then(decode_block)
        else {
            return Ok(None);
        };
        Ok(Some(Read {
            block,
            next: section_position(section, local + len as u64),
            page_break_before: (section > 0 && local == 0).then(|| section_position(section, 0)),
            ends_paragraph: !continues,
        }))
    }

    fn walk_origin(&mut self, at: u64, storage: &mut dyn Storage) -> u64 {
        let Some(position) = split_section_position(at) else {
            return 0; // a legacy flat offset: only the full walk is meaningful
        };
        let mut section = position.section;
        // Fresh decoded-set: the restore window may have just decoded the
        // sections *before* this one, and history should reach into them.
        self.state = crate::book::read_cache_state(&self.marker, storage);
        // Walk back through decoded sections, but only as far as the replay
        // budget allows: the caller re-lays every page from the origin to `at`
        // *synchronously*, so an unbounded origin on a fully-cached book means
        // re-laying the whole book on the first Prev — minutes of frozen UI on
        // the device (seen on the X3). A bounded origin keeps that replay to a
        // few dozen pages; paging back past it just triggers the next bounded
        // rebuild from further up.
        let mut budget = REBUILD_WALK_BYTES as i64;
        let mut lookbacks = 0u32;
        while section > 0 && self.state.decoded(section - 1) && lookbacks < REBUILD_WALK_SECTIONS {
            let Some(path) = self.section_path.as_mut() else {
                break;
            };
            budget -= storage.len(path.set(section - 1)).unwrap_or(0) as i64;
            if budget < 0 {
                break;
            }
            section -= 1;
            lookbacks += 1;
        }
        if section == 0 {
            0 // the canonical start-of-book position (untagged)
        } else {
            section_position(section, 0)
        }
    }
}

/// Window-only spelling that keeps section zero tagged too, so offsets within
/// its first scratch fill remain arithmetically consecutive.
fn raw_section_position(section: usize, local: u64) -> u64 {
    SECTION_POS_TAG | ((section as u64) << 32) | (local & LOCAL_MASK)
}

/// How many bytes of earlier sections a page-history rebuild may re-lay —
/// roughly thirty pages' worth. The walk always reaches at least the current
/// section's start; each further section costs its whole length up front.
const REBUILD_WALK_BYTES: usize = 32 * 1024;

/// Iteration cap on the history walk-back — a run of tiny or empty sections
/// must not turn the origin search into a long chain of `len` probes (each is
/// a FAT directory scan on the device).
const REBUILD_WALK_SECTIONS: u32 = 16;

/// Translate a **legacy flat position** (a global byte offset over the
/// concatenation of the completed sections, from a pre-tag session) into the
/// equivalent tagged position, by walking the completed sections' file lengths.
/// Exact for any offset within the decoded prefix (a complete cache translates
/// every saved place); `None` when the offset lies beyond it — the caller then
/// restores from the start.
#[must_use]
pub fn translate_flat(
    dir: &str,
    marker: &str,
    flat: u64,
    storage: &mut dyn Storage,
) -> Option<u64> {
    let state = crate::book::read_cache_state(marker, storage);
    let mut base = 0u64;
    for section in 0..state.complete {
        let len = storage
            .len(&crate::book::section_file(dir, section))
            .unwrap_or(0);
        if flat < base + len {
            return Some(section_position(section, flat - base));
        }
        base += len;
    }
    None
}

/// Snap a tagged position whose `local` no longer sits on a record boundary (a
/// cache re-decoded since the place was saved — a `CACHE_FORMAT` bump shifts
/// every offset within the section) to a verified record boundary at or before
/// it. The walk is capped: equation-heavy sections can contain thousands of
/// tiny records, and every read costs real device time. Past the cap, the last
/// verified boundary is a safe approximate resume. `None` when the section has
/// no readable records at all.
#[must_use]
pub fn snap_to_record(
    dir: &str,
    section: usize,
    local: u64,
    storage: &mut dyn Storage,
) -> Option<u64> {
    let path = crate::book::section_file(dir, section);
    let mut buf = Vec::new();
    buf.try_reserve(SNAP_BUF).ok()?;
    buf.resize(SNAP_BUF, 0);
    let mut at = 0u64;
    let mut last_start = None;
    for _ in 0..SNAP_CHUNK_LIMIT {
        let n = storage.read_at(&path, at, &mut buf).ok()?;
        let mut used = 0usize;
        while used < n {
            let Some((_, len, _)) = buf.get(used..n).and_then(decode_block) else {
                break; // record crosses the buffer tail, or a corrupt tail
            };
            let start = at + used as u64;
            last_start = Some(start);
            if start + len as u64 > local {
                return Some(section_position(section, start));
            }
            used += len;
        }
        if used == 0 || n < buf.len() {
            return last_start.map(|start| section_position(section, start));
        }
        // Re-read only the partial record at the buffer tail; every complete
        // record before it was consumed directly from this borrowed chunk.
        at += used as u64;
    }
    last_start.map(|start| section_position(section, start))
}

/// Read granularity for [`snap_to_record`]'s walk — one whole record always
/// fits (see [`MAX_BLOCK_TEXT`]).
const SNAP_BUF: usize = 8192;
/// Hard I/O budget for stale-position repair during open/background restore.
const SNAP_CHUNK_LIMIT: usize = 4;

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;
    use crate::test_support::{CountingStorage, MemStorage};

    #[test]
    fn section_positions_round_trip_and_legacy_offsets_split_as_none() {
        // Tagged coordinates survive the round trip exactly.
        for (section, local) in [(0usize, 7u64), (3, 0), (511, 0xFFFF_0000)] {
            let block = section_position(section, local);
            assert_ne!(block & SECTION_POS_TAG, 0, "tag bit set");
            assert_eq!(
                split_section_position(block),
                Some(SectionOffset::new(section, local))
            );
        }
        // The book start has exactly one spelling: `(0, 0)` encodes as the
        // untagged 0 (`Position::default()`), so the two can never coexist and
        // compare unequal for the same page.
        assert_eq!(section_position(0, 0), 0);
        assert_eq!(split_section_position(0), Some(SectionOffset::new(0, 0)));
        // Any other untagged value is a legacy flat offset that must not be
        // misread as coordinates.
        assert_eq!(split_section_position(12_345), None);
    }

    /// Seed a marker of the given shape (current format stamp prepended) plus
    /// one record file per section body.
    fn seed_sections(storage: &mut MemStorage, marker_body: &str, sections: &[(usize, &[&str])]) {
        let marker = std::format!("{} {}", crate::book::CACHE_FORMAT, marker_body);
        storage.seed("/cache.don", marker.as_bytes());
        for &(index, paragraphs) in sections {
            let mut bytes = Vec::new();
            for text in paragraphs {
                write_paragraph(&mut bytes, text, &[], &[], false).unwrap();
            }
            storage.seed(&crate::book::section_file("/cache", index), &bytes);
        }
    }

    /// Page everything reachable from `start`, one string per block.
    fn walk(storage: &mut MemStorage, start: u64) -> Vec<std::string::String> {
        let mut doc = SectionedDocument::new("/cache".into(), "/cache.don".into(), storage);
        let mut out = Vec::new();
        let mut at = start;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, storage, &mut buf).unwrap() {
            out.push(
                read.block
                    .text()
                    .map_or_else(std::string::String::new, |t| {
                        t.runs.iter().map(|r| r.text).collect()
                    }),
            );
            at = read.next;
        }
        out
    }

    use crate::doc::structured::SectionedDocument;

    #[test]
    fn an_out_of_order_run_pages_within_itself_but_never_across_the_gap() {
        // Marker: nothing contiguous, sections 2–3 decoded out of order (of 5).
        let mut storage = MemStorage::default();
        seed_sections(
            &mut storage,
            "0 5 2 2",
            &[(2, &["two-a", "two-b"]), (3, &["three"])],
        );
        // Paging from the run's start crosses 2 → 3, then stops at the gap
        // (section 4 is only the in-flight frontier, and it has no file).
        assert_eq!(
            walk(&mut storage, section_position(2, 0)),
            std::vec!["two-a", "two-b", "three"]
        );
        // The undecoded prefix has nothing to page.
        assert_eq!(walk(&mut storage, 0), Vec::<std::string::String>::new());
    }

    #[test]
    fn paging_never_crosses_from_the_prefix_into_an_out_of_order_run() {
        // Prefix holds section 0; the run holds section 2. Reading forward from
        // the prefix must stop at undecoded section 1, not leap the gap into 2
        // (which would silently show text from the wrong chapter).
        let mut storage = MemStorage::default();
        seed_sections(&mut storage, "1 4 2 1", &[(0, &["zero"]), (2, &["two"])]);
        assert_eq!(walk(&mut storage, 0), std::vec!["zero"]);
        assert_eq!(walk(&mut storage, section_position(2, 0)), std::vec!["two"]);
    }

    #[test]
    fn a_grown_marker_is_picked_up_without_a_new_document() {
        // The reader holds one SectionedDocument across the whole background
        // build: content decoded after the document was created must appear.
        let mut storage = MemStorage::default();
        seed_sections(&mut storage, "1 2", &[(0, &["zero"])]);
        let mut doc = SectionedDocument::new("/cache".into(), "/cache.don".into(), &mut storage);
        let mut buf = std::vec![0u8; 8192];
        let end = doc
            .block_at(0, &mut storage, &mut buf)
            .unwrap()
            .expect("section 0 pages")
            .next;
        assert!(doc.block_at(end, &mut storage, &mut buf).unwrap().is_none());

        // Section 1 decodes and the marker moves — the same document sees it.
        let mut bytes = Vec::new();
        write_paragraph(&mut bytes, "one", &[], &[], false).unwrap();
        storage.seed(&crate::book::section_file("/cache", 1), &bytes);
        storage.seed(
            "/cache.don",
            std::format!("{} 2 2", crate::book::CACHE_FORMAT).as_bytes(),
        );
        let read = doc.block_at(end, &mut storage, &mut buf).unwrap();
        let text: std::string::String = read
            .expect("newly decoded section pages")
            .block
            .text()
            .unwrap()
            .runs
            .iter()
            .map(|r| r.text)
            .collect();
        assert_eq!(text, "one");
    }

    #[test]
    fn walk_origin_reaches_back_through_the_contiguous_readable_range() {
        use crate::doc::Document as _;

        // Prefix holds section 0 only; the run holds sections 2–3 of five.
        let mut storage = MemStorage::default();
        seed_sections(
            &mut storage,
            "1 5 2 2",
            &[(0, &["zero"]), (2, &["two"]), (3, &["three"])],
        );
        let mut doc = SectionedDocument::new("/cache".into(), "/cache.don".into(), &mut storage);
        // From inside the run, history can walk back to the run's start — but
        // never across the gap at section 1.
        assert_eq!(
            doc.walk_origin(section_position(3, 7), &mut storage),
            section_position(2, 0)
        );
        // From the prefix, all the way to the canonical book start.
        assert_eq!(doc.walk_origin(section_position(0, 4), &mut storage), 0);

        // Once the gap fills (prefix meets the run), the same call reaches 0.
        storage.seed(
            "/cache.don",
            std::format!("{} 4 5", crate::book::CACHE_FORMAT).as_bytes(),
        );
        assert_eq!(doc.walk_origin(section_position(3, 7), &mut storage), 0);
    }

    #[test]
    fn walk_origin_bounds_the_replay_on_a_fully_decoded_book() {
        use crate::doc::Document as _;

        // Three ~20 KB sections, all decoded: the history walk-back must stop
        // once the replay budget is spent (one section back here), never hand
        // out the start of the whole book — that replay froze the reader for
        // minutes on device-sized books.
        let big = "x".repeat(3000);
        let paragraphs: std::vec::Vec<&str> = (0..7).map(|_| big.as_str()).collect();
        let mut storage = MemStorage::default();
        seed_sections(
            &mut storage,
            "3 3",
            &[(0, &paragraphs), (1, &paragraphs), (2, &paragraphs)],
        );
        let mut doc = SectionedDocument::new("/cache".into(), "/cache.don".into(), &mut storage);
        assert_eq!(
            doc.walk_origin(section_position(2, 5), &mut storage),
            section_position(1, 0),
            "one ~20 KB section fits the budget; two don't"
        );
    }

    #[test]
    fn translate_flat_maps_legacy_offsets_exactly_and_rejects_the_beyond() {
        let mut storage = MemStorage::default();
        seed_sections(
            &mut storage,
            "2 2",
            &[(0, &["alpha"]), (1, &["beta", "gamma"])],
        );
        let len0 = storage
            .len(&crate::book::section_file("/cache", 0))
            .unwrap();
        // An offset inside section 0 keeps its local value; one past section 0
        // lands in section 1 at the rebased offset.
        assert_eq!(
            translate_flat("/cache", "/cache.don", 0, &mut storage),
            Some(section_position(0, 0))
        );
        assert_eq!(
            translate_flat("/cache", "/cache.don", len0 + 3, &mut storage),
            Some(section_position(1, 3))
        );
        // Beyond the decoded prefix: untranslatable.
        let total: u64 = (0..2)
            .map(|s| {
                storage
                    .len(&crate::book::section_file("/cache", s))
                    .unwrap()
            })
            .sum();
        assert_eq!(
            translate_flat("/cache", "/cache.don", total + 1, &mut storage),
            None
        );
    }

    #[test]
    fn snap_to_record_lands_on_the_nearest_boundary_at_or_before() {
        let mut storage = MemStorage::default();
        seed_sections(&mut storage, "1 1", &[(0, &["first", "second", "third"])]);
        // Record boundaries of the section, by decoding it.
        let mut doc = SectionedDocument::new("/cache".into(), "/cache.don".into(), &mut storage);
        let mut buf = std::vec![0u8; 8192];
        let second_start = doc
            .block_at(0, &mut storage, &mut buf)
            .unwrap()
            .expect("section 0 pages")
            .next;
        let second_local = split_section_position(second_start).unwrap().local;

        // A stale offset one byte into the second record snaps back to it.
        assert_eq!(
            snap_to_record("/cache", 0, second_local + 1, &mut storage),
            Some(second_start)
        );
        // An offset before any boundary snaps to the section start.
        assert_eq!(
            snap_to_record("/cache", 0, 2, &mut storage),
            Some(section_position(0, 0))
        );
        // Far past the end: the last record's start.
        let snapped = snap_to_record("/cache", 0, 1_000_000, &mut storage).unwrap();
        let local = split_section_position(snapped).unwrap().local;
        assert!(local > second_local, "snapped to the last record");
        // A section with no records: nothing to snap to.
        assert_eq!(snap_to_record("/cache", 7, 10, &mut storage), None);
    }

    #[test]
    fn snap_to_record_caps_equation_heavy_stale_resumes() {
        let paragraph = "x".repeat(MAX_BLOCK_TEXT);
        let mut bytes = Vec::new();
        for _ in 0..SNAP_CHUNK_LIMIT * 3 {
            write_paragraph(&mut bytes, &paragraph, &[], &[], false).unwrap();
        }
        let mut storage = CountingStorage::default();
        storage.inner.seed("/cache/0.fbk", &bytes);

        let snapped = snap_to_record("/cache", 0, u64::MAX, &mut storage).unwrap();

        assert_eq!(storage.counts.ops, SNAP_CHUNK_LIMIT as u64);
        assert_ne!(snapped, section_position(0, 0));
    }
}
