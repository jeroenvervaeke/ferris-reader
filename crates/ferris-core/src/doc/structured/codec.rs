//! Byte-identical codec for the EPUB structured block cache.
//!
//! Wire format (little-endian), one record:
//!
//! ```text
//! u8 kind: 0 Paragraph | 1 Heading | 2 Rule | 3 Image |
//!          4 TableRow | 5 TableCell | 6 TableEnd | 7 Caption |
//!          8 ListItem | 9 ListEnd | 10 Quote | 11 Pre
//! u8 flags: bit0 = continues
//! kind-specific header
//! text: u8 run_count; run × { u8 style, u16 len, [u8; len] utf8 }
//!       u8 inline_count; inline × { u32 at, u32 id, u16 width, u16 height }
//! table row: u8 columns; columns × u16 width; u8 cell_count;
//!            cell × { u8 flags, u8 colspan, u16 len, [u8; len] utf8 }
//! ```
//!
//! This module is an ownership boundary only; moving the codec here does not
//! change bytes and therefore does not change `CACHE_FORMAT`.
//!
//! **v6 (`CACHE_FORMAT` 6):** text records gained the trailing inline-image
//! table. Each image is anchored by the byte offset of an
//! [`OBJECT_REPLACEMENT`](crate::doc::OBJECT_REPLACEMENT) sentinel; id zero is
//! a skipped tombstone. Block-level figures remain independent image records.
//!
//! **v9 (`CACHE_FORMAT` 9):** table rows, stacked cells, captions, and table
//! boundaries gained independent records.
//!
//! **v10 (`CACHE_FORMAT` 10):** list items gained marker and nesting metadata
//! plus an outer-list boundary.
//!
//! **v11 (`CACHE_FORMAT` 11):** blockquotes gained their nesting depth.
//!
//! **v12 (`CACHE_FORMAT` 12):** preformatted text gained an independent record
//! kind so whitespace-preserving layout survives cache reads and resume.

use alloc::collections::TryReserveError;
use alloc::vec::Vec;

use super::super::{
    Block, ImageId, ImageRef, InlineImage, InlineStyle, ListMarker, Run, StyleMark, TableCell,
    TableRow, Text, MAX_INLINE_IMAGES, MAX_RUNS, MAX_TABLE_COLUMNS,
};

/// Largest text payload a single record carries. Sized so a whole record stays
/// within the pager's per-block read buffer; the builder splits a longer block
/// into `continues`-flagged records, so this also bounds the builder's live
/// per-block memory during decode.
pub const MAX_BLOCK_TEXT: usize = 4096;

/// Append a paragraph record. `continues` is set when this record is the
/// non-final piece of a block too long for one record (its text flows into the
/// next), so the reader draws no paragraph break between them.
///
/// `marks` are inline-style boundaries over `text`, so the payload is written
/// as one run per span (see [`write_text_block`]). Pass `&[]` for uniformly
/// plain text.
pub fn write_paragraph(
    out: &mut Vec<u8>,
    text: &str,
    marks: &[StyleMark],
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

/// Append a whitespace-preserving preformatted text record.
pub fn write_pre(
    out: &mut Vec<u8>,
    text: &str,
    marks: &[StyleMark],
    inline: &[InlineImage],
    continues: bool,
) -> Result<(), TryReserveError> {
    write_text_block(
        out,
        KIND_PRE,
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
    marks: &[StyleMark],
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
    marks: &[StyleMark],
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
    marks: &[StyleMark],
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
    let marks = [StyleMark {
        at: 0,
        style: InlineStyle::BOLD,
    }];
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
/// Whitespace-preserving preformatted text.
const KIND_PRE: u8 = 11;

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
    marks: &[StyleMark],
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
    marks: &[StyleMark],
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
    for &StyleMark {
        at,
        style: next_style,
    } in marks
    {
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
pub(super) fn decode_block(buf: &[u8]) -> Option<(Block<'_>, usize, bool)> {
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
        KIND_PRE => {
            let (text, next) = decode_text(buf, pos)?;
            pos = next;
            Block::Pre(text)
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
            let id = ImageId::from_raw(u32_le(buf, pos)?);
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
        let id = ImageId::from_raw(u32_le(buf, pos + 4)?);
        let width = u16_le(buf, pos + 8)?;
        let height = u16_le(buf, pos + 10)?;
        pos += INLINE_ENTRY_BYTES;
        // Skip a tombstone (an image that failed to decode: id 0) and any anchor
        // beyond the text — both degrade to invisible, prose flows unbroken.
        if id == ImageId::NONE || at as usize > text_len {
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

    use super::super::StructuredDocument;
    use super::*;
    use crate::doc::{Block, Document};
    use crate::test_support::MemStorage;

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
                Block::Pre(t) => ("pre", t.runs.iter().map(|r| r.text).collect()),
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
                id: ImageId::from_raw(0xA1B2_C3D4),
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
                assert_eq!(image.id, ImageId::from_raw(0xA1B2_C3D4));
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
            StyleMark {
                at: 0,
                style: InlineStyle::PLAIN,
            },
            StyleMark {
                at: 2,
                style: InlineStyle::BOLD,
            },
            StyleMark {
                at: 6,
                style: InlineStyle::PLAIN,
            },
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
            &[StyleMark {
                at: 3,
                style: InlineStyle::ITALIC,
            }],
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
        let marks: Vec<StyleMark> = (0..text.len())
            .map(|i| {
                let style = if i % 2 == 0 {
                    InlineStyle::BOLD
                } else {
                    InlineStyle::PLAIN
                };
                StyleMark {
                    at: i as u32,
                    style,
                }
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
            .map(|i| (i.at, i.image.id.raw(), i.image.width, i.image.height))
            .collect()
    }

    fn inline(at: u32, id: u32, width: u16, height: u16) -> InlineImage {
        InlineImage {
            at,
            image: ImageRef {
                id: ImageId::from_raw(id),
                width,
                height,
            },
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
    fn every_record_kind_matches_the_v12_golden_bytes() {
        let mut out = Vec::new();
        write_paragraph(
            &mut out,
            "aB",
            &[
                StyleMark {
                    at: 0,
                    style: InlineStyle::PLAIN,
                },
                StyleMark {
                    at: 1,
                    style: InlineStyle::BOLD,
                },
            ],
            &[inline(1, 0x1122_3344, 0x5566, 0x7788)],
            true,
        )
        .unwrap();
        write_heading(&mut out, 2, "H", &[], &[], false).unwrap();
        write_rule(&mut out).unwrap();
        write_image(
            &mut out,
            ImageRef {
                id: ImageId::from_raw(0xA1B2_C3D4),
                width: 320,
                height: 200,
            },
        )
        .unwrap();
        let cells = [TableCell {
            text: "T",
            colspan: 1,
            header: true,
        }];
        write_table_row(&mut out, 1, &[7; MAX_TABLE_COLUMNS], &cells).unwrap();
        write_table_cell(&mut out, "C", false, true).unwrap();
        write_table_end(&mut out).unwrap();
        write_caption(&mut out, "K", false).unwrap();
        write_list_item(
            &mut out,
            Some(ListMarker::Ordinal(-2)),
            3,
            "L",
            &[],
            &[],
            false,
        )
        .unwrap();
        write_list_end(&mut out).unwrap();
        write_quote(&mut out, 2, "Q", &[], &[], false).unwrap();
        write_pre(&mut out, "P", &[], &[], false).unwrap();

        assert_eq!(
            out,
            [
                0, 1, 2, 0, 1, 0, b'a', 1, 1, 0, b'B', 1, 1, 0, 0, 0, 0x44, 0x33, 0x22, 0x11, 0x66,
                0x55, 0x88, 0x77, 1, 0, 2, 1, 0, 1, 0, b'H', 0, 2, 0, 3, 0, 0xD4, 0xC3, 0xB2, 0xA1,
                0x40, 0x01, 0xC8, 0x00, 4, 0, 1, 7, 0, 1, 2, 1, 1, 0, b'T', 5, 1, 1, 0, 1, 0, b'C',
                0, 6, 0, 7, 0, 1, 0, 1, 0, b'K', 0, 8, 0, 3, 2, 0xFE, 0xFF, 0xFF, 0xFF, 1, 0, 1, 0,
                b'L', 0, 9, 0, 10, 0, 2, 1, 0, 1, 0, b'Q', 0, 11, 0, 1, 0, 1, 0, b'P', 0,
            ]
        );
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
                id: ImageId::from_raw(0xC0FFEE),
                width: 22,
                height: 26,
            },
        );
        assert_eq!(decode_inline(&out), std::vec![(1, 0xC0FFEE, 22, 26)]);
    }
}
