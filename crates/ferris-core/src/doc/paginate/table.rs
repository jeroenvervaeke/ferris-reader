//! Table-specific pagination.
//!
//! Grid rows are wrapped cell-by-cell into visual row slices; stacked cells
//! reuse the ordinary text placer and add only their thin separator.

use alloc::vec::Vec;

use crate::doc::{Block, Position, TableRow, MAX_TABLE_COLUMNS};
use crate::typography::{Font, Slant, Weight};

use super::place::{measure_table_line, place_text, AdvanceCache, Metrics, Packer};
use super::{
    items_full, ImageAnchor, Items, Placed, Placement, StyleMark, TableLineCell, TABLE_CELL_PADDING,
};

const CELL_VERTICAL_PADDING: u32 = 2;
const STACKED_SEPARATOR_HEIGHT: u32 = 6;
const CELL_META_BYTES: usize = 2 + 2 + 2 + 2 + 1;

/// A grid row resumes by visual line, unlike every text block's byte offset.
#[derive(Clone, Copy)]
pub(super) struct TableLine(u32);

impl TableLine {
    pub(super) fn new(line: u32) -> Self {
        Self(line)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn place_table_cell(
    pack: &mut Packer,
    page: &mut Vec<u8>,
    items: &mut Items,
    marks: &mut Vec<StyleMark>,
    image_anchors: &mut Vec<ImageAnchor>,
    block: &Block<'_>,
    last: bool,
    metrics: Metrics,
    from: Position,
) -> Placement {
    let text_len = block
        .text()
        .map(|text| text.runs.iter().map(|run| run.text.len()).sum())
        .unwrap_or(0);
    let placed = place_text(
        pack,
        page,
        items,
        marks,
        image_anchors,
        block,
        metrics,
        from,
    );
    if !matches!(placed, Placement::Placed) || !last {
        return placed;
    }
    if !pack.fits(STACKED_SEPARATOR_HEIGHT) || items_full(items) {
        return Placement::Full(Position {
            block: from.block,
            within: text_len as u32,
        });
    }
    items.push(Placed::Rule);
    pack.advance(STACKED_SEPARATOR_HEIGHT);
    Placement::Placed
}

#[inline(never)]
pub fn place_table_row(
    pack: &mut Packer,
    page: &mut Vec<u8>,
    items: &mut Items,
    row: &TableRow<'_>,
    metrics: Metrics,
    block: u64,
    from: TableLine,
) -> Placement {
    let font = metrics.body;
    let line_height = font
        .line_advance()
        .saturating_add(2 * CELL_VERTICAL_PADDING);
    let mut advances = AdvanceCache::new();
    let (column_widths, table_x) = column_geometry(row, metrics, &mut advances);
    let mut cursors: heapless::Vec<CellCursor, MAX_TABLE_COLUMNS> = heapless::Vec::new();
    let mut column = 0usize;
    for cell in &row.cells {
        let span = (cell.colspan as usize).min(row.columns as usize - column);
        if span == 0 {
            break;
        }
        let x = table_x
            + column_widths
                .iter()
                .take(column)
                .map(|&width| width as u32)
                .sum::<u32>();
        let width = column_widths
            .iter()
            .skip(column)
            .take(span)
            .map(|&width| width as u32)
            .sum::<u32>();
        let start = page.len();
        for &byte in cell.text.as_bytes() {
            page.push(if byte == b'\t' || byte == b'\r' {
                b' '
            } else {
                byte
            });
        }
        // `cell.text` was checked once by the structured decoder. Replacing
        // one-byte tabs/CRs above preserves every UTF-8 boundary and page offset,
        // so the cursor can slice this source `str` without rescanning suffixes.
        let _ = cursors.push(CellCursor {
            text: cell.text,
            start,
            end: page.len(),
            pos: start,
            x: x as u16,
            width: width as u16,
            header: cell.header,
        });
        column += span;
    }

    let mut line = 0;
    while line < from.0 && cursors.iter().any(|cursor| cursor.pos < cursor.end) {
        for cursor in &mut cursors {
            cursor.skip_line(font, &mut advances);
        }
        line += 1;
    }

    if line < from.0 {
        return Placement::Placed;
    }
    let mut first = true;
    loop {
        let has_text = cursors.iter().any(|cursor| cursor.pos < cursor.end);
        if line > 0 && !has_text {
            return Placement::Placed;
        }
        if !pack.fits(line_height)
            || items_full(items)
            || page.len() + cursors.len() * CELL_META_BYTES > page.capacity()
        {
            if let Some(Placed::TableLine { bottom, .. }) = items.last_mut() {
                *bottom = true;
            }
            return Placement::Full(Position {
                block,
                within: line,
            });
        }

        let cells_at = page.len() as u16;
        for cursor in &mut cursors {
            let (start, len) = cursor.take_line(font, &mut advances);
            page.extend_from_slice(&(start as u16).to_le_bytes());
            page.extend_from_slice(&(len as u16).to_le_bytes());
            page.extend_from_slice(&cursor.x.to_le_bytes());
            page.extend_from_slice(&cursor.width.to_le_bytes());
            page.push(u8::from(cursor.header));
        }
        let bottom = cursors.iter().all(|cursor| cursor.pos >= cursor.end);
        items.push(Placed::TableLine {
            cells_at,
            cells: cursors.len() as u8,
            font,
            top: first,
            bottom,
            height: line_height as u16,
        });
        pack.advance(line_height);
        line += 1;
        first = false;
        if bottom {
            return Placement::Placed;
        }
    }
}

pub fn table_line_cells(
    page: &[u8],
    cells_at: u16,
    cells: u8,
) -> Option<heapless::Vec<TableLineCell<'_>, MAX_TABLE_COLUMNS>> {
    let start = cells_at as usize;
    let bytes = page.get(start..start + cells as usize * CELL_META_BYTES)?;
    let mut out = heapless::Vec::new();
    for cell in bytes.chunks_exact(CELL_META_BYTES) {
        let &[start_lo, start_hi, len_lo, len_hi, x_lo, x_hi, width_lo, width_hi, header] = cell
        else {
            return None;
        };
        let text_start = u16::from_le_bytes([start_lo, start_hi]) as usize;
        let text_len = u16::from_le_bytes([len_lo, len_hi]) as usize;
        out.push(TableLineCell {
            text: core::str::from_utf8(page.get(text_start..text_start + text_len)?).ok()?,
            x: u16::from_le_bytes([x_lo, x_hi]),
            width: u16::from_le_bytes([width_lo, width_hi]),
            header: header != 0,
        })
        .ok()?;
    }
    Some(out)
}

struct CellCursor<'a> {
    text: &'a str,
    start: usize,
    end: usize,
    pos: usize,
    x: u16,
    width: u16,
    header: bool,
}

impl CellCursor<'_> {
    fn skip_line(&mut self, font: Font, advances: &mut AdvanceCache) {
        let _ = self.take_line(font, advances);
    }

    fn take_line(&mut self, font: Font, advances: &mut AdvanceCache) -> (usize, usize) {
        if self.pos >= self.end {
            return (self.end, 0);
        }
        let Some(text) = self
            .pos
            .checked_sub(self.start)
            .and_then(|offset| self.text.get(offset..))
        else {
            self.pos = self.end;
            return (self.end, 0);
        };
        let weight = if self.header {
            Weight::Bold
        } else {
            Weight::Regular
        };
        let inner = (self.width as u32).saturating_sub(2 * TABLE_CELL_PADDING);
        let (visible, consumed, _) = measure_table_line(text, inner.max(1), font, weight, advances);
        let start = self.pos;
        self.pos = (self.pos + consumed).min(self.end);
        (start, visible)
    }
}

fn column_geometry(
    row: &TableRow<'_>,
    metrics: Metrics,
    advances: &mut AdvanceCache,
) -> ([u16; MAX_TABLE_COLUMNS], u32) {
    let columns = row.columns as usize;
    let available = metrics.content_width;
    let average = advances
        .width(metrics.body, Weight::Regular, Slant::Regular, 'n')
        .max(1);
    let minimum = average + 2 * TABLE_CELL_PADDING + 2;
    let mut desired = [0u32; MAX_TABLE_COLUMNS];
    for (slot, &units) in desired.iter_mut().zip(row.widths.iter()).take(columns) {
        *slot = (units as u32)
            .saturating_mul(average)
            .saturating_add(2 * TABLE_CELL_PADDING + 2)
            .max(minimum);
    }
    let desired_total: u32 = desired.iter().take(columns).sum();
    let mut widths = [0u16; MAX_TABLE_COLUMNS];
    let table_width = if desired_total <= available {
        for (out, &width) in widths.iter_mut().zip(&desired).take(columns) {
            *out = width as u16;
        }
        desired_total
    } else if minimum.saturating_mul(columns as u32) >= available {
        let base = available / columns as u32;
        let mut used = 0;
        for (index, out) in widths.iter_mut().take(columns).enumerate() {
            let width = if index + 1 == columns {
                available - used
            } else {
                base
            };
            *out = width as u16;
            used += width;
        }
        available
    } else {
        let base_total = minimum * columns as u32;
        let remaining = available - base_total;
        let extra_total: u32 = desired
            .iter()
            .take(columns)
            .map(|&width| width - minimum)
            .sum();
        let mut used = 0;
        for (index, (out, &desired_width)) in
            widths.iter_mut().zip(&desired).take(columns).enumerate()
        {
            let width = if index + 1 == columns {
                available - used
            } else {
                minimum
                    + remaining
                        .saturating_mul(desired_width - minimum)
                        .checked_div(extra_total)
                        .unwrap_or(0)
            };
            *out = width as u16;
            used += width;
        }
        available
    };
    (widths, available.saturating_sub(table_width) / 2)
}
