//! Table-specific pagination.
//!
//! Grid rows are wrapped cell-by-cell into visual row slices; stacked cells
//! reuse the ordinary text placer and add only their thin separator.

use alloc::vec::Vec;

use crate::doc::{Block, Position, TableRow, MAX_TABLE_COLUMNS};
use crate::typography::{char_width, Font, Slant, Weight};

use super::place::{measure_line, place_text, Metrics, Packer};
use super::{
    items_full, ImageAnchor, Items, Placed, PlacedTableCell, Placement, StyleMark,
    TABLE_CELL_PADDING,
};

const CELL_VERTICAL_PADDING: u32 = 2;
const STACKED_SEPARATOR_HEIGHT: u32 = 6;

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
    placed_cells: &mut Vec<PlacedTableCell>,
    row: &TableRow<'_>,
    metrics: Metrics,
    from: Position,
) -> Placement {
    let font = metrics.body;
    let line_height = font
        .line_advance()
        .saturating_add(2 * CELL_VERTICAL_PADDING);
    let (column_widths, table_x) = column_geometry(row, metrics);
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
        let _ = cursors.push(CellCursor {
            end: page.len(),
            pos: start,
            x: x as u16,
            width: width as u16,
            header: cell.header,
        });
        column += span;
    }

    for _ in 0..from.within {
        for cursor in &mut cursors {
            cursor.skip_line(page, font);
        }
    }

    let mut line = from.within;
    let mut first = true;
    loop {
        let has_text = cursors.iter().any(|cursor| cursor.pos < cursor.end);
        if line > 0 && !has_text {
            return Placement::Placed;
        }
        if !pack.fits(line_height)
            || items_full(items)
            || placed_cells.len() + cursors.len() > placed_cells.capacity()
        {
            if let Some(Placed::TableLine { bottom, .. }) = items.last_mut() {
                *bottom = true;
            }
            return Placement::Full(Position {
                block: from.block,
                within: line,
            });
        }

        let cells_at = placed_cells.len() as u16;
        for cursor in &mut cursors {
            let (start, len) = cursor.take_line(page, font);
            placed_cells.push(PlacedTableCell {
                start: start as u32,
                len: len as u16,
                x: cursor.x,
                width: cursor.width,
                header: cursor.header,
            });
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

struct CellCursor {
    end: usize,
    pos: usize,
    x: u16,
    width: u16,
    header: bool,
}

impl CellCursor {
    fn skip_line(&mut self, page: &[u8], font: Font) {
        let _ = self.take_line(page, font);
    }

    fn take_line(&mut self, page: &[u8], font: Font) -> (usize, usize) {
        if self.pos >= self.end {
            return (self.end, 0);
        }
        let Some(text) = page
            .get(self.pos..self.end)
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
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
        let (visible, consumed, _) =
            measure_line(text, inner.max(1), font, font.line_advance(), &[], weight);
        let start = self.pos;
        self.pos = (self.pos + consumed).min(self.end);
        (start, visible)
    }
}

fn column_geometry(row: &TableRow<'_>, metrics: Metrics) -> ([u16; MAX_TABLE_COLUMNS], u32) {
    let columns = row.columns as usize;
    let available = metrics.content_width;
    let average = char_width(metrics.body, Weight::Regular, Slant::Regular, 'n').max(1);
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
