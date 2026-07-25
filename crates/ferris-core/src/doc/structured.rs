//! A structured block-stream [`Document`]: the cache an EPUB decodes to, and the
//! reader that pages it.
//!
//! A `.txt` carries no structure, so decoding an EPUB through a plain-text cache
//! (as the reader once did) *threw away* everything the [content IR](super)
//! models — a heading became a body paragraph, styling vanished, an image left
//! no trace. This cache keeps the structure instead: it is a flat sequence of
//! self-describing **block records**, one per [`Block`], that the reader decodes
//! straight back into the IR the paginator already lays out.
//!
//! The memory discipline is identical to the text path: [`block_at`] reads one
//! record into the caller's buffer and the returned [`Block`] *borrows* it — no
//! allocation per page, the whole book never in RAM. Records are position
//! independent (no back-references), so the two-pass builder can concatenate
//! sections in any order, and a saved reading position is just the byte offset
//! of a record.
//!
//! Wire format (little-endian), one record:
//!
//! ```text
//! u8  kind      0 Paragraph | 1 Heading | 2 Rule | 3 Image |
//!               4 TableRow | 5 TableCell | 6 TableEnd | 7 Caption |
//!               8 ListItem | 9 ListEnd | 10 Quote
//! u8  flags     bit0 = continues (this block does NOT end its paragraph)
//! -- kind-specific --
//!   Heading: u8 level
//!   Image:   u32 id, u16 width, u16 height
//!   ListItem: u8 depth, u8 marker (0 none | 1 bullet | 2 ordinal), i32 ordinal
//!   Quote: u8 depth
//! -- TableRow payload --
//! u8 columns, columns × u16 sampled_width, u8 cell_count
//! cell × { u8 flags, u8 colspan, u16 len, [u8; len] utf8 }
//! -- text payload (Paragraph, Heading, Caption, TableCell) --
//! u8  run_count
//! run × { u8 style, u16 len, [u8; len] utf8 }
//! u8  inline_count
//! inline × { u32 at, u32 id, u16 width, u16 height }
//! ```
//!
//! The record set is deliberately extensible: unknown kinds decode as
//! end-of-document (so a misaligned/corrupt offset degrades safely rather than
//! yielding garbage). The multi-run text payload carries per-run styling (the
//! XHTML pass emits bold/italic/code inline runs; see
//! [`crate::book::epub::xhtml`]).
//!
//! **v6 (`CACHE_FORMAT` 6):** the text payload gained the `inline_count` +
//! inline-image table after the runs — an `<img>` that flows *inside* a
//! paragraph (an inline equation) is anchored by `at`, the byte offset of an
//! [`OBJECT_REPLACEMENT`](crate::doc::OBJECT_REPLACEMENT) sentinel in the
//! concatenated run text, rather than splitting the paragraph into its own
//! [`KIND_IMAGE`] record. `inline_count` is always present (0 for the
//! overwhelming majority of blocks); an `id` of 0 is a tombstone (an image that
//! failed to decode) the reader skips. Block-level figures still use their own
//! `KIND_IMAGE` record. This is a hard format break — a v5 cache reads the
//! next record's `kind` byte where v6 expects `inline_count` — so it rides a
//! `CACHE_FORMAT` bump that regenerates every cached book.
//!
//! **v9 (`CACHE_FORMAT` 9):** table rows, stacked cells, captions, and table
//! boundaries gained their own records. Cached XHTML is regenerated so tables
//! no longer arrive as flattened paragraphs.
//!
//! **v10 (`CACHE_FORMAT` 10):** list items gained their marker, nesting depth,
//! and an outer-list boundary. Cached XHTML is regenerated so lists no longer
//! arrive as flattened paragraphs.
//!
//! **v11 (`CACHE_FORMAT` 11):** blockquotes gained their nesting depth. Cached
//! XHTML is regenerated so quotes no longer arrive as flattened paragraphs.
//!
//! [`block_at`]: Document::block_at

use alloc::collections::TryReserveError;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::Storage;

use super::{
    Block, DocError, Document, ImageRef, InlineImage, InlineStyle, ListMarker, Read, RecordWindow,
    Run, TableCell, TableRow, Text, MAX_INLINE_IMAGES, MAX_RUNS, MAX_TABLE_COLUMNS,
};

/// Largest text payload a single record carries. Sized so a whole record stays
/// within the pager's per-block read buffer; the builder splits a longer block
/// into `continues`-flagged records, so this also bounds the builder's live
/// per-block memory during decode.
pub const MAX_BLOCK_TEXT: usize = 4096;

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

/// Append a paragraph record. `continues` is set when this record is the
/// non-final piece of a block too long for one record (its text flows into the
/// next), so the reader draws no paragraph break between them.
///
/// `marks` are inline-style boundaries over `text`: each `(offset, style)` means
/// "from this byte offset onward the run style is `style`", so the payload is
/// written as one run per span (see [`write_text_block`]). Pass `&[]` for
/// uniformly plain text.
pub fn write_paragraph(
    out: &mut Vec<u8>,
    text: &str,
    marks: &[(u32, InlineStyle)],
    inline: &[InlineImage],
    continues: bool,
) -> Result<(), TryReserveError> {
    write_text_block(
        out,
        KIND_PARAGRAPH,
        &[],
        text,
        marks,
        inline,
        u8::from(continues) * FLAG_CONTINUES,
    )
}

/// Append a heading record at `level` (1–6, as in `<h1>`…`<h6>`). `marks` carry
/// inline styling exactly as for [`write_paragraph`]; `inline` carries any
/// images anchored in the heading text.
pub fn write_heading(
    out: &mut Vec<u8>,
    level: u8,
    text: &str,
    marks: &[(u32, InlineStyle)],
    inline: &[InlineImage],
    continues: bool,
) -> Result<(), TryReserveError> {
    write_text_block(
        out,
        KIND_HEADING,
        &[level],
        text,
        marks,
        inline,
        u8::from(continues) * FLAG_CONTINUES,
    )
}

/// Append one blockquote record. `depth` starts at one and survives record
/// splits so every wrapped line keeps the same quote decoration.
pub fn write_quote(
    out: &mut Vec<u8>,
    depth: u8,
    text: &str,
    marks: &[(u32, InlineStyle)],
    inline: &[InlineImage],
    continues: bool,
) -> Result<(), TryReserveError> {
    write_text_block(
        out,
        KIND_QUOTE,
        &[depth],
        text,
        marks,
        inline,
        u8::from(continues) * FLAG_CONTINUES,
    )
}

/// Append one list-item record. A split item's later records carry no marker
/// but retain `depth`, so wrapped/continued text keeps its hanging indent.
pub fn write_list_item(
    out: &mut Vec<u8>,
    marker: Option<ListMarker>,
    depth: u8,
    text: &str,
    marks: &[(u32, InlineStyle)],
    inline: &[InlineImage],
    continues: bool,
) -> Result<(), TryReserveError> {
    let (marker_kind, ordinal) = match marker {
        None => (0, 0),
        Some(ListMarker::Bullet) => (1, 0),
        Some(ListMarker::Ordinal(value)) => (2, value),
    };
    let mut header = [0; 6];
    header[0] = depth;
    header[1] = marker_kind;
    header[2..].copy_from_slice(&ordinal.to_le_bytes());
    write_text_block(
        out,
        KIND_LIST_ITEM,
        &header,
        text,
        marks,
        inline,
        u8::from(continues) * FLAG_CONTINUES,
    )
}

/// Append the zero-height boundary after an outer list.
pub fn write_list_end(out: &mut Vec<u8>) -> Result<(), TryReserveError> {
    out.try_reserve(2)?;
    out.extend_from_slice(&[KIND_LIST_END, 0]);
    Ok(())
}

/// Append a centered table-caption record.
pub fn write_caption(
    out: &mut Vec<u8>,
    text: &str,
    continues: bool,
) -> Result<(), TryReserveError> {
    write_text_block(
        out,
        KIND_CAPTION,
        &[],
        text,
        &[],
        &[],
        u8::from(continues) * FLAG_CONTINUES,
    )
}

/// Append one bounded grid row. The sampled column widths ride in every row so
/// records remain independently seekable.
pub fn write_table_row(
    out: &mut Vec<u8>,
    columns: u8,
    widths: &[u16; MAX_TABLE_COLUMNS],
    cells: &[TableCell<'_>],
) -> Result<(), TryReserveError> {
    debug_assert!((1..=MAX_TABLE_COLUMNS as u8).contains(&columns));
    debug_assert!(cells.len() <= MAX_TABLE_COLUMNS);
    let text_bytes: usize = cells.iter().map(|cell| cell.text.len()).sum();
    let need = 2 + 1 + 2 * columns as usize + 1 + cells.len() * 4 + text_bytes;
    out.try_reserve(need)?;
    out.push(KIND_TABLE_ROW);
    out.push(0);
    out.push(columns);
    for width in widths.iter().take(columns as usize) {
        out.extend_from_slice(&width.to_le_bytes());
    }
    out.push(cells.len() as u8);
    for cell in cells {
        out.push(u8::from(cell.header) * FLAG_TABLE_HEADER);
        out.push(cell.colspan);
        out.extend_from_slice(&(cell.text.len() as u16).to_le_bytes());
        out.extend_from_slice(cell.text.as_bytes());
    }
    Ok(())
}

/// Append one bounded piece of a full-width stacked table cell.
pub fn write_table_cell(
    out: &mut Vec<u8>,
    text: &str,
    header: bool,
    continues: bool,
) -> Result<(), TryReserveError> {
    let marks = [(0, InlineStyle::BOLD)];
    write_text_block(
        out,
        KIND_TABLE_CELL,
        &[],
        text,
        if header { &marks } else { &[] },
        &[],
        u8::from(continues) * FLAG_CONTINUES,
    )
}

/// Append the zero-height boundary after a table.
pub fn write_table_end(out: &mut Vec<u8>) -> Result<(), TryReserveError> {
    out.try_reserve(2)?;
    out.extend_from_slice(&[KIND_TABLE_END, 0]);
    Ok(())
}

/// Append a horizontal-rule record (no text, never a continuation).
pub fn write_rule(out: &mut Vec<u8>) -> Result<(), TryReserveError> {
    out.try_reserve(2)?;
    out.push(KIND_RULE);
    out.push(0);
    Ok(())
}

/// Append a block-level image record: the cache id of its pixel file and its
/// stored dimensions (what the paginator lays out against). Block-level figures
/// keep their own record; an image that flows *inside* a paragraph is written
/// into that paragraph's inline-image table instead (see [`write_paragraph`]).
pub fn write_image(out: &mut Vec<u8>, image: ImageRef) -> Result<(), TryReserveError> {
    out.try_reserve(2 + 8)?;
    out.push(KIND_IMAGE);
    out.push(0);
    out.extend_from_slice(&image.id.to_le_bytes());
    out.extend_from_slice(&image.width.to_le_bytes());
    out.extend_from_slice(&image.height.to_le_bytes());
    Ok(())
}

/// Byte offset of the `id` field of inline entry `index` (of `count`) in a text
/// record that ends at `record_end` in the output buffer. The inline table is
/// the final `count * INLINE_ENTRY_BYTES` bytes of a record (it is written last,
/// see [`write_text_block`]); each entry leads with its 4-byte `at`, so the
/// resolvable `id`/`width`/`height` triple starts 4 bytes in. The cache builder
/// uses this to patch a placeholder slot with resolved dimensions once its
/// image decodes.
#[must_use]
pub(crate) fn inline_id_field_offset(record_end: usize, count: usize, index: usize) -> usize {
    let table_start = record_end - count * INLINE_ENTRY_BYTES;
    table_start + index * INLINE_ENTRY_BYTES + 4
}

/// Overwrite an inline-image slot's `id`/`width`/`height` (at the id-field offset
/// from [`inline_id_field_offset`]) with a resolved reference — the cache
/// builder's in-place patch after a deferred probe. No-ops if the slot runs past
/// `buf` (truncation / corruption guard), matching the best-effort image
/// contract: a slot that cannot be patched stays a zeroed tombstone the reader
/// skips.
pub(crate) fn patch_inline_dims(buf: &mut [u8], id_field: usize, image: ImageRef) {
    let Some(slot) = buf.get_mut(id_field..id_field + 8) else {
        return;
    };
    // Same layout write_text_block gives an inline entry after its 4-byte `at`.
    let id = image.id.to_le_bytes();
    let w = image.width.to_le_bytes();
    let h = image.height.to_le_bytes();
    slot.copy_from_slice(&[id[0], id[1], id[2], id[3], w[0], w[1], h[0], h[1]]);
}

/// Whether `at` is exactly between complete records in `buf`. Used by the
/// same-format restore fast path before it drops the canonical prefix; a bad
/// or stale offset falls back to the ordinary full-section pass.
pub(crate) fn record_boundary(buf: &[u8], at: usize) -> bool {
    let mut cursor = 0;
    while cursor < at {
        let Some((_, len, _)) = buf.get(cursor..).and_then(decode_block) else {
            return false;
        };
        cursor += len;
    }
    cursor == at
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
pub fn split_section_position(block: u64) -> Option<(usize, u64)> {
    if block & SECTION_POS_TAG == 0 {
        return (block == 0).then_some((0, 0));
    }
    let section = ((block & !SECTION_POS_TAG) >> 32) as usize;
    Some((section, block & LOCAL_MASK))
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
    /// Directory of the per-section files (`<CACHE_DIR>/<key>`).
    dir: String,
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
        Self {
            dir,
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
        &self,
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
            let (path, offset) = fragment.map_or_else(
                || (crate::book::section_file(&self.dir, section), local),
                |fragment| (fragment.path.clone(), local - fragment.start),
            );
            let n = match storage.read_at(&path, offset, buf) {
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
        let Some((section, local)) = split_section_position(at) else {
            return Ok(None); // a legacy flat offset: not addressable here
        };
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
        let Some((mut section, mut local)) = split_section_position(at) else {
            return Ok(None);
        };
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
        let Some((mut section, _)) = split_section_position(at) else {
            return 0; // a legacy flat offset: only the full walk is meaningful
        };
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
            let path = crate::book::section_file(&self.dir, section - 1);
            budget -= storage.len(&path).unwrap_or(0) as i64;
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

// Record kinds (the leading byte of every record).
const KIND_PARAGRAPH: u8 = 0;
const KIND_HEADING: u8 = 1;
const KIND_RULE: u8 = 2;
/// A pre-rendered image: `u32` pixel-file id plus stored width/height (see
/// [`write_image`]; the pixels live in the cache's `.fim` files).
const KIND_IMAGE: u8 = 3;
/// One independently seekable grid row.
const KIND_TABLE_ROW: u8 = 4;
/// One full-width cell in the stacked fallback.
const KIND_TABLE_CELL: u8 = 5;
/// Zero-height table boundary that restores ordinary paragraph spacing.
const KIND_TABLE_END: u8 = 6;
/// Centered caption text.
const KIND_CAPTION: u8 = 7;
/// One indented list item with an optional marker on its first record.
const KIND_LIST_ITEM: u8 = 8;
/// Zero-height boundary restoring normal paragraph spacing after an outer list.
const KIND_LIST_END: u8 = 9;
/// Indented blockquote text with its nesting depth.
const KIND_QUOTE: u8 = 10;

/// `flags` bit 0: this record does not end its paragraph — the next record
/// continues the same block (a block split because its text outran one record).
const FLAG_CONTINUES: u8 = 1 << 0;
/// A TableRow cell's `flags` bit 1: the cell is a header and renders bold.
const FLAG_TABLE_HEADER: u8 = 1 << 1;

/// Bytes one inline-image table entry occupies: `u32 at, u32 id, u16 w, u16 h`.
const INLINE_ENTRY_BYTES: usize = 4 + 4 + 2 + 2;

fn write_text_block(
    out: &mut Vec<u8>,
    kind: u8,
    header: &[u8],
    text: &str,
    marks: &[(u32, InlineStyle)],
    inline: &[InlineImage],
    flags: u8,
) -> Result<(), TryReserveError> {
    debug_assert!(text.len() <= MAX_BLOCK_TEXT, "record text exceeds the cap");
    debug_assert!(
        inline.len() <= MAX_INLINE_IMAGES,
        "more inline images than a record can hold — the emitter must split"
    );
    let runs = run_bounds(text, marks);
    let payload: usize = runs
        .iter()
        .map(|&(start, end, _)| 1 + 2 + (end - start))
        .sum();
    // kind + flags + kind header + run_count + runs + inline_count + inline table.
    let need = 2 + header.len() + 1 + payload + 1 + inline.len() * INLINE_ENTRY_BYTES;
    out.try_reserve(need)?;
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(header);
    out.push(runs.len() as u8);
    for &(start, end, style) in &runs {
        out.push(style.bits());
        out.extend_from_slice(&((end - start) as u16).to_le_bytes());
        // `run_bounds` yields offsets within `text`, so this range is always valid.
        out.extend_from_slice(text.as_bytes().get(start..end).unwrap_or(&[]));
    }
    out.push(inline.len() as u8);
    for entry in inline {
        out.extend_from_slice(&entry.at.to_le_bytes());
        out.extend_from_slice(&entry.image.id.to_le_bytes());
        out.extend_from_slice(&entry.image.width.to_le_bytes());
        out.extend_from_slice(&entry.image.height.to_le_bytes());
    }
    Ok(())
}

/// Turn inline-style `marks` into concrete run boundaries `(start, end, style)`
/// covering all of `text`. Any prefix before the first mark is [`PLAIN`], and
/// the runs are clamped to [`MAX_RUNS`] by merging the overflow into the last one
/// — a bound that only bites on pathological markup (>32 style changes inside one
/// 4 KB record), where losing fine styling on the tail is the graceful failure.
///
/// [`PLAIN`]: InlineStyle::PLAIN
fn run_bounds(
    text: &str,
    marks: &[(u32, InlineStyle)],
) -> heapless::Vec<(usize, usize, InlineStyle), MAX_RUNS> {
    let mut runs: heapless::Vec<(usize, usize, InlineStyle), MAX_RUNS> = heapless::Vec::new();
    let len = text.len();
    let mut push = |start: usize, end: usize, style: InlineStyle| {
        if start >= end {
            return;
        }
        // Full: extend the last run to keep coverage contiguous, dropping the
        // overflowing run's own style (see the doc comment).
        if let (true, Some(last)) = (runs.is_full(), runs.last_mut()) {
            last.1 = end;
        } else {
            let _ = runs.push((start, end, style));
        }
    };

    let mut start = 0usize;
    let mut style = InlineStyle::PLAIN;
    for &(at, next_style) in marks {
        let at = (at as usize).min(len);
        push(start, at, style);
        start = at;
        style = next_style;
    }
    push(start, len, style);
    // An empty block still writes one (empty) PLAIN run so `run_count` is never 0.
    if runs.is_empty() {
        let _ = runs.push((0, 0, InlineStyle::PLAIN));
    }
    runs
}

/// Decode the record at the front of `buf`: the block (borrowing `buf`), the
/// record's byte length, and whether the following block is seamless (no
/// paragraph gap). `None` on an unknown kind or a payload that runs past `buf`
/// (truncated read / stale offset / corruption).
fn decode_block(buf: &[u8]) -> Option<(Block<'_>, usize, bool)> {
    let kind = *buf.first()?;
    let continues = *buf.get(1)? & FLAG_CONTINUES != 0;
    let mut pos = 2;
    let mut seamless = continues;
    let block = match kind {
        KIND_PARAGRAPH => {
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            Block::Paragraph(text)
        }
        KIND_HEADING => {
            let level = *buf.get(pos)?;
            pos += 1;
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            Block::Heading { level, text }
        }
        KIND_LIST_ITEM => {
            let depth = *buf.get(pos)?;
            let marker_kind = *buf.get(pos + 1)?;
            let ordinal = u32_le(buf, pos + 2)? as i32;
            pos += 6;
            let marker = match marker_kind {
                0 => None,
                1 => Some(ListMarker::Bullet),
                2 => Some(ListMarker::Ordinal(ordinal)),
                _ => return None,
            };
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            seamless = true;
            Block::ListItem {
                marker,
                depth,
                text,
            }
        }
        KIND_QUOTE => {
            let depth = *buf.get(pos)?;
            pos += 1;
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            Block::Quote { depth, text }
        }
        KIND_CAPTION => {
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            Block::Caption(text)
        }
        KIND_TABLE_ROW => {
            let (row, next) = decode_table_row(buf, pos)?;
            pos = next;
            seamless = true;
            Block::TableRow(row)
        }
        KIND_TABLE_CELL => {
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            seamless = true;
            Block::TableCell {
                text,
                last: !continues,
            }
        }
        KIND_TABLE_END => Block::TableEnd,
        KIND_LIST_END => Block::ListEnd,
        KIND_RULE => Block::Rule,
        KIND_IMAGE => {
            let id = u32_le(buf, pos)?;
            let width = u16_le(buf, pos + 4)?;
            let height = u16_le(buf, pos + 6)?;
            pos += 8;
            Block::Image(ImageRef { id, width, height })
        }
        _ => return None,
    };
    Some((block, pos, seamless))
}

#[inline(never)]
fn decode_table_row(buf: &[u8], mut pos: usize) -> Option<(TableRow<'_>, usize)> {
    let columns = *buf.get(pos)?;
    pos += 1;
    if columns == 0 || columns as usize > MAX_TABLE_COLUMNS {
        return None;
    }
    let mut widths = [0; MAX_TABLE_COLUMNS];
    for width in widths.iter_mut().take(columns as usize) {
        *width = u16_le(buf, pos)?;
        pos += 2;
    }
    let count = *buf.get(pos)? as usize;
    pos += 1;
    if count > MAX_TABLE_COLUMNS {
        return None;
    }
    let mut cells = heapless::Vec::new();
    let mut used_columns = 0usize;
    for _ in 0..count {
        let header = *buf.get(pos)? & FLAG_TABLE_HEADER != 0;
        let colspan = *buf.get(pos + 1)?;
        let len = u16_le(buf, pos + 2)? as usize;
        pos += 4;
        if colspan == 0 {
            return None;
        }
        used_columns = used_columns.checked_add(colspan as usize)?;
        if used_columns > columns as usize {
            return None;
        }
        let text = core::str::from_utf8(buf.get(pos..pos + len)?).ok()?;
        pos += len;
        cells
            .push(TableCell {
                text,
                colspan,
                header,
            })
            .ok()?;
    }
    Some((
        TableRow {
            columns,
            widths,
            cells,
        },
        pos,
    ))
}

/// Decode a text payload (`run_count` then that many runs, then `inline_count`
/// and that many inline-image entries) starting at `pos`, returning the [`Text`]
/// and the offset just past it.
fn decode_text(buf: &[u8], mut pos: usize) -> Option<(Text<'_>, usize)> {
    let run_count = *buf.get(pos)? as usize;
    pos += 1;
    if run_count > MAX_RUNS {
        return None; // more runs than a block can hold: corrupt
    }
    let mut runs = heapless::Vec::new();
    let mut text_len = 0usize;
    for _ in 0..run_count {
        let style = InlineStyle::from_bits(*buf.get(pos)?);
        pos += 1;
        let len = u16_le(buf, pos)? as usize;
        pos += 2;
        let bytes = buf.get(pos..pos + len)?;
        pos += len;
        let text = core::str::from_utf8(bytes).ok()?;
        // `run_count <= MAX_RUNS` (checked above) is exactly the Vec's capacity.
        runs.push(Run { style, text }).ok()?;
        text_len += len;
    }

    let inline_count = *buf.get(pos)? as usize;
    pos += 1;
    if inline_count > MAX_INLINE_IMAGES {
        return None; // more inline images than a block can hold: corrupt
    }
    let mut inline_images = heapless::Vec::new();
    for _ in 0..inline_count {
        let at = u32_le(buf, pos)?;
        let id = u32_le(buf, pos + 4)?;
        let width = u16_le(buf, pos + 8)?;
        let height = u16_le(buf, pos + 10)?;
        pos += INLINE_ENTRY_BYTES;
        // Skip a tombstone (an image that failed to decode: id 0) and any anchor
        // beyond the text — both degrade to invisible, prose flows unbroken.
        if id == 0 || at as usize > text_len {
            continue;
        }
        // `inline_count <= MAX_INLINE_IMAGES` is exactly the Vec's capacity, and
        // skips only shrink it, so this push cannot fail.
        inline_images
            .push(InlineImage {
                at,
                image: ImageRef { id, width, height },
            })
            .ok()?;
    }

    Some((
        Text {
            runs,
            inline_images,
        },
        pos,
    ))
}

fn u16_le(b: &[u8], i: usize) -> Option<u16> {
    match b.get(i..i + 2) {
        Some(&[lo, hi]) => Some(u16::from_le_bytes([lo, hi])),
        _ => None,
    }
}

fn u32_le(b: &[u8], i: usize) -> Option<u32> {
    match b.get(i..i + 4) {
        Some(&[b0, b1, b2, b3]) => Some(u32::from_le_bytes([b0, b1, b2, b3])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;
    use std::vec::Vec;

    use super::*;
    use crate::test_support::{CountingStorage, MemStorage};

    /// A decoded block flattened to `(kind, text, ends_paragraph)` for asserting.
    #[derive(Debug, PartialEq, Eq)]
    struct Decoded {
        kind: &'static str,
        text: std::string::String,
        ends_paragraph: bool,
    }

    /// Read every record of a cache built from `bytes`, from offset 0.
    fn decode_all(bytes: &[u8]) -> Vec<Decoded> {
        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", bytes);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut out = Vec::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, &mut storage, &mut buf).unwrap() {
            let (kind, text) = match &read.block {
                Block::Paragraph(t) => ("p", t.runs.iter().map(|r| r.text).collect()),
                Block::Heading { level, text } => (
                    heading_kind(*level),
                    text.runs.iter().map(|r| r.text).collect(),
                ),
                Block::Quote { depth, text } => (
                    match depth {
                        1 => "quote1",
                        _ => "quote",
                    },
                    text.runs.iter().map(|r| r.text).collect(),
                ),
                Block::Rule => ("rule", std::string::String::new()),
                Block::Image(_) => ("image", std::string::String::new()),
                _ => ("other", std::string::String::new()),
            };
            out.push(Decoded {
                kind,
                text,
                ends_paragraph: read.ends_paragraph,
            });
            assert!(read.next > at, "must make progress");
            at = read.next;
        }
        out
    }

    fn heading_kind(level: u8) -> &'static str {
        match level {
            1 => "h1",
            2 => "h2",
            _ => "h",
        }
    }

    #[test]
    fn roundtrips_paragraph_heading_and_rule_in_order() {
        let mut out = Vec::new();
        write_heading(&mut out, 1, "Chapter One", &[], &[], false).unwrap();
        write_paragraph(&mut out, "First body.", &[], &[], false).unwrap();
        write_rule(&mut out).unwrap();
        write_paragraph(&mut out, "After the rule.", &[], &[], false).unwrap();

        let got = decode_all(&out);
        assert_eq!(
            got,
            std::vec![
                Decoded {
                    kind: "h1",
                    text: "Chapter One".into(),
                    ends_paragraph: true
                },
                Decoded {
                    kind: "p",
                    text: "First body.".into(),
                    ends_paragraph: true
                },
                Decoded {
                    kind: "rule",
                    text: "".into(),
                    ends_paragraph: true
                },
                Decoded {
                    kind: "p",
                    text: "After the rule.".into(),
                    ends_paragraph: true
                },
            ]
        );
    }

    #[test]
    fn continues_flag_becomes_ends_paragraph_false() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "A long paragraph split", &[], &[], true).unwrap();
        write_paragraph(&mut out, "across two records.", &[], &[], false).unwrap();

        let got = decode_all(&out);
        assert_eq!(got.len(), 2);
        assert!(
            !got[0].ends_paragraph,
            "the split piece does not end the paragraph"
        );
        assert!(got[1].ends_paragraph, "the final piece ends it");
    }

    #[test]
    fn quote_depth_and_borrowed_text_round_trip() {
        let mut out = Vec::new();
        write_quote(&mut out, 2, "Nested quotation.", &[], &[], false).unwrap();

        let (block, consumed, continues) = decode_block(&out).unwrap();
        let Block::Quote { depth, text } = block else {
            panic!("quote record must decode as a quote");
        };
        assert_eq!(depth, 2);
        assert_eq!(text.runs[0].text, "Nested quotation.");
        assert!(!continues);
        assert_eq!(consumed, out.len());
        let borrowed = text.runs[0].text.as_ptr() as usize;
        let record = out.as_ptr() as usize..out.as_ptr() as usize + out.len();
        assert!(record.contains(&borrowed));
        assert!(record.contains(&(borrowed + text.runs[0].text.len() - 1)));
    }

    #[test]
    fn image_record_roundtrips_id_and_dimensions() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "before", &[], &[], false).unwrap();
        write_image(
            &mut out,
            ImageRef {
                id: 0xA1B2_C3D4,
                width: 320,
                height: 200,
            },
        )
        .unwrap();
        write_paragraph(&mut out, "after", &[], &[], false).unwrap();

        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", &out);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        let first = doc.block_at(0, &mut storage, &mut buf).unwrap().unwrap();
        let mut buf2 = std::vec![0u8; 8192];
        let second = doc
            .block_at(first.next, &mut storage, &mut buf2)
            .unwrap()
            .unwrap();
        match second.block {
            Block::Image(image) => {
                assert_eq!(image.id, 0xA1B2_C3D4);
                assert_eq!((image.width, image.height), (320, 200));
            }
            _ => panic!("expected an image block"),
        }
        assert!(second.ends_paragraph);
        // And the stream continues past it.
        let mut buf3 = std::vec![0u8; 8192];
        let third = doc
            .block_at(second.next, &mut storage, &mut buf3)
            .unwrap()
            .unwrap();
        assert_eq!(
            third.block.text().map(|t| t.runs[0].text),
            Some("after"),
            "decoding resumes after the image record"
        );
    }

    #[test]
    fn heading_level_is_preserved() {
        let mut out = Vec::new();
        write_heading(&mut out, 2, "Subsection", &[], &[], false).unwrap();
        assert_eq!(decode_all(&out)[0].kind, "h2");
    }

    #[test]
    fn an_unknown_kind_byte_reads_as_end_of_document() {
        // A stale offset from an older cache format, or a corrupt card, must not
        // decode into a garbage block — it ends the document instead, which the
        // pager's resume guard turns into a restart.
        let bytes = std::vec![0xFEu8, 0x00, 0x11, 0x22];
        assert!(decode_all(&bytes).is_empty());
    }

    #[test]
    fn a_truncated_record_reads_as_end_of_document() {
        // A record header claiming a longer payload than the bytes present.
        let mut out = Vec::new();
        write_paragraph(&mut out, "hello", &[], &[], false).unwrap();
        out.truncate(out.len() - 2); // chop the tail of the run text
        assert!(decode_all(&out).is_empty());
    }

    #[test]
    fn decodes_a_hand_written_multi_run_block() {
        // A two-run styled paragraph must decode both runs — the round trip the
        // decoder performs for every styled block the XHTML pass now emits.
        let mut out = Vec::new();
        out.push(KIND_PARAGRAPH);
        out.push(0); // flags
        out.push(2); // run_count
        for (style, text) in [(InlineStyle::PLAIN, "plain "), (InlineStyle::BOLD, "bold")] {
            out.push(style.bits());
            out.extend_from_slice(&(text.len() as u16).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out.push(0); // inline_count (v6 text payload)

        assert_eq!(
            styled_runs(&out),
            std::vec![
                ("plain ".to_string(), InlineStyle::PLAIN),
                ("bold".to_string(), InlineStyle::BOLD),
            ]
        );
    }

    /// Decode the first block of `bytes` into `(text, style)` runs.
    fn styled_runs(bytes: &[u8]) -> Vec<(std::string::String, InlineStyle)> {
        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", bytes);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        let read = doc.block_at(0, &mut storage, &mut buf).unwrap().unwrap();
        let text = read.block.text().expect("a text block");
        text.runs
            .iter()
            .map(|r| (r.text.to_string(), r.style))
            .collect()
    }

    #[test]
    fn write_paragraph_splits_text_into_runs_at_the_marks() {
        // "plain BOLD plain" — marks at the emphasis boundaries.
        let text = "a bold c";
        let marks = [
            (0, InlineStyle::PLAIN),
            (2, InlineStyle::BOLD),
            (6, InlineStyle::PLAIN),
        ];
        let mut out = Vec::new();
        write_paragraph(&mut out, text, &marks, &[], false).unwrap();
        assert_eq!(
            styled_runs(&out),
            std::vec![
                ("a ".to_string(), InlineStyle::PLAIN),
                ("bold".to_string(), InlineStyle::BOLD),
                (" c".to_string(), InlineStyle::PLAIN),
            ]
        );
    }

    #[test]
    fn marks_not_starting_at_zero_get_a_leading_plain_run() {
        let mut out = Vec::new();
        write_paragraph(
            &mut out,
            "hi there",
            &[(3, InlineStyle::ITALIC)],
            &[],
            false,
        )
        .unwrap();
        assert_eq!(
            styled_runs(&out),
            std::vec![
                ("hi ".to_string(), InlineStyle::PLAIN),
                ("there".to_string(), InlineStyle::ITALIC),
            ]
        );
    }

    #[test]
    fn no_marks_is_one_plain_run() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "just plain", &[], &[], false).unwrap();
        assert_eq!(
            styled_runs(&out),
            std::vec![("just plain".to_string(), InlineStyle::PLAIN)]
        );
    }

    #[test]
    fn more_style_changes_than_max_runs_merge_into_the_last_run() {
        // One style flip per character far exceeds MAX_RUNS; the record must still
        // be decodable (run_count <= MAX_RUNS) with the overflow merged, not
        // rejected as corrupt.
        let text: std::string::String = "x".repeat(MAX_RUNS * 2);
        let marks: Vec<(u32, InlineStyle)> = (0..text.len())
            .map(|i| {
                let style = if i % 2 == 0 {
                    InlineStyle::BOLD
                } else {
                    InlineStyle::PLAIN
                };
                (i as u32, style)
            })
            .collect();
        let mut out = Vec::new();
        write_paragraph(&mut out, &text, &marks, &[], false).unwrap();
        let runs = styled_runs(&out);
        assert!(
            runs.len() <= MAX_RUNS,
            "run count is clamped: {}",
            runs.len()
        );
        // No text is lost to the clamp: the runs still concatenate to the source.
        let joined: std::string::String = runs.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(joined, text);
    }

    /// Decode the first block of `bytes` into its inline images as
    /// `(at, id, width, height)` tuples.
    fn decode_inline(bytes: &[u8]) -> Vec<(u32, u32, u16, u16)> {
        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", bytes);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        let read = doc.block_at(0, &mut storage, &mut buf).unwrap().unwrap();
        read.block
            .text()
            .expect("a text block")
            .inline_images()
            .iter()
            .map(|i| (i.at, i.image.id, i.image.width, i.image.height))
            .collect()
    }

    fn inline(at: u32, id: u32, width: u16, height: u16) -> InlineImage {
        InlineImage {
            at,
            image: ImageRef { id, width, height },
        }
    }

    #[test]
    fn write_paragraph_round_trips_its_inline_images() {
        // "ab" with a sentinel-anchored image after each character.
        let text = "a\u{FFFC}b\u{FFFC}";
        let images = [inline(1, 0xAAAA, 20, 18), inline(5, 0xBBBB, 30, 34)];
        let mut out = Vec::new();
        write_paragraph(&mut out, text, &[], &images, false).unwrap();
        assert_eq!(
            decode_inline(&out),
            std::vec![(1, 0xAAAA, 20, 18), (5, 0xBBBB, 30, 34)],
        );
        // The runs still carry the whole text (the sentinel included).
        let runs = styled_runs(&out);
        let joined: std::string::String = runs.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(joined, text);
    }

    #[test]
    fn a_block_with_no_inline_images_writes_an_empty_table() {
        let mut out = Vec::new();
        write_paragraph(&mut out, "plain body", &[], &[], false).unwrap();
        assert_eq!(decode_inline(&out), std::vec![]);
    }

    #[test]
    fn the_max_inline_images_round_trip() {
        let text = "\u{FFFC}".repeat(MAX_INLINE_IMAGES);
        let images: Vec<InlineImage> = (0..MAX_INLINE_IMAGES)
            .map(|i| inline((i * 3) as u32, (i as u32) + 1, 10, 10))
            .collect();
        let mut out = Vec::new();
        write_paragraph(&mut out, &text, &[], &images, false).unwrap();
        assert_eq!(decode_inline(&out).len(), MAX_INLINE_IMAGES);
    }

    #[test]
    fn an_inline_count_over_max_reads_as_end_of_document() {
        // A record claiming more inline images than a block can hold is corrupt;
        // it must decode as end-of-document, not read past the buffer.
        // kind=Paragraph, flags=0, run_count=0, inline_count too large.
        let out = std::vec![KIND_PARAGRAPH, 0, 0, (MAX_INLINE_IMAGES + 1) as u8];
        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", &out);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        assert!(doc.block_at(0, &mut storage, &mut buf).unwrap().is_none());
    }

    #[test]
    fn a_zero_id_inline_entry_is_a_skipped_tombstone() {
        // An image that failed to decode is written as a zeroed slot; the reader
        // skips it so the prose flows unbroken with no phantom image.
        let text = "x\u{FFFC}y\u{FFFC}";
        let images = [inline(1, 0, 0, 0), inline(5, 0x1234, 12, 14)];
        let mut out = Vec::new();
        write_paragraph(&mut out, text, &[], &images, false).unwrap();
        assert_eq!(decode_inline(&out), std::vec![(5, 0x1234, 12, 14)]);
    }

    #[test]
    fn an_inline_anchor_past_the_text_is_skipped() {
        let images = [inline(999, 0x1234, 12, 14)];
        let mut out = Vec::new();
        write_paragraph(&mut out, "short", &[], &images, false).unwrap();
        assert_eq!(decode_inline(&out), std::vec![]);
    }

    #[test]
    fn a_heading_carries_inline_images_too() {
        let text = "H\u{FFFC}";
        let images = [inline(1, 0x9, 40, 40)];
        let mut out = Vec::new();
        write_heading(&mut out, 2, text, &[], &images, false).unwrap();
        assert_eq!(decode_inline(&out), std::vec![(1, 0x9, 40, 40)]);
    }

    #[test]
    fn section_positions_round_trip_and_legacy_offsets_split_as_none() {
        // Tagged coordinates survive the round trip exactly.
        for (section, local) in [(0usize, 7u64), (3, 0), (511, 0xFFFF_0000)] {
            let block = section_position(section, local);
            assert_ne!(block & SECTION_POS_TAG, 0, "tag bit set");
            assert_eq!(split_section_position(block), Some((section, local)));
        }
        // The book start has exactly one spelling: `(0, 0)` encodes as the
        // untagged 0 (`Position::default()`), so the two can never coexist and
        // compare unequal for the same page.
        assert_eq!(section_position(0, 0), 0);
        assert_eq!(split_section_position(0), Some((0, 0)));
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
        let (_, second_local) = split_section_position(second_start).unwrap();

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
        let (_, local) = split_section_position(snapped).unwrap();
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

    #[test]
    fn inline_slot_dims_patch_in_place() {
        // The builder writes zeroed placeholder slots, then patches resolved
        // dimensions once each image decodes — the two-phase inline write.
        let text = "a\u{FFFC}";
        let placeholder = [inline(1, 0, 0, 0)];
        let mut out = Vec::new();
        write_paragraph(&mut out, text, &[], &placeholder, false).unwrap();
        let id_field = inline_id_field_offset(out.len(), 1, 0);
        patch_inline_dims(
            &mut out,
            id_field,
            ImageRef {
                id: 0xC0FFEE,
                width: 22,
                height: 26,
            },
        );
        assert_eq!(decode_inline(&out), std::vec![(1, 0xC0FFEE, 22, 26)]);
    }
}
