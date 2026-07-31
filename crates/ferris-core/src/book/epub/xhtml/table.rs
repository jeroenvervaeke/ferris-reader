//! Streaming HTML-table extraction.
//!
//! This module owns table state only: it normalises cell text, samples a small
//! bounded prefix for column widths, and writes independent table records. The
//! paginator decides pixel geometry later, against the active font and screen.

use alloc::collections::TryReserveError;
use alloc::string::String;
use alloc::vec::Vec;

use crate::doc::structured::{self, MAX_BLOCK_TEXT};
use crate::doc::{TableCell as BorrowedCell, MAX_TABLE_COLUMNS};

use super::tokenize::TagKind;

const SAMPLE_ROWS: usize = 6;
const GRID_ROW_TEXT_MAX: usize = 1024;

pub struct Table {
    depth: u8,
    samples: Vec<Row>,
    layout: Option<Layout>,
    stacked: bool,
    row: Option<Row>,
    cell: Option<Cell>,
    caption: Option<Cell>,
}

impl Table {
    pub fn new() -> Self {
        Self {
            depth: 1,
            samples: Vec::new(),
            layout: None,
            stacked: false,
            row: None,
            cell: None,
            caption: None,
        }
    }

    /// Handle one tag. `true` means the outer `</table>` closed.
    pub fn tag(
        &mut self,
        name: &str,
        attrs: &str,
        kind: TagKind,
        out: &mut Vec<u8>,
    ) -> Result<bool, TryReserveError> {
        if name.eq_ignore_ascii_case("table") {
            if kind.is_close() {
                if self.depth > 1 {
                    self.depth -= 1;
                    self.boundary();
                    return Ok(false);
                }
                self.finish(out)?;
                return Ok(true);
            }
            self.boundary();
            if kind.is_open() {
                self.depth = self.depth.saturating_add(1);
            }
            return Ok(false);
        }

        if self.depth > 1 {
            if is_boundary(name) {
                self.boundary();
            }
            return Ok(false);
        }

        if name.eq_ignore_ascii_case("caption") {
            if kind.is_close() {
                self.finish_caption(out)?;
            } else {
                self.caption = Some(Cell::new(false, 1));
            }
        } else if name.eq_ignore_ascii_case("tr") {
            if kind.is_close() {
                self.finish_row(out)?;
            } else {
                self.finish_row(out)?;
                self.row = Some(Row::new(self.stacked));
            }
        } else if name.eq_ignore_ascii_case("td") || name.eq_ignore_ascii_case("th") {
            if kind.is_close() {
                self.finish_cell(out)?;
            } else {
                self.start_cell(name.eq_ignore_ascii_case("th"), colspan(attrs), out)?;
            }
        } else if is_boundary(name) {
            self.boundary();
        }
        Ok(false)
    }

    pub fn push_text(&mut self, text: &str, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        for ch in text.chars() {
            if let Some(caption) = self.caption.as_mut() {
                caption.push(ch)?;
                if caption.text.len() >= MAX_BLOCK_TEXT {
                    flush_piece(caption, out, structured::write_caption)?;
                }
                continue;
            }
            let Some(cell) = self.cell.as_mut() else {
                continue;
            };
            cell.push(ch)?;
            let heavy = self
                .row
                .as_ref()
                .is_some_and(|row| row.bytes() + cell.text.len() > GRID_ROW_TEXT_MAX);
            if heavy {
                self.make_row_stacked(out)?;
            }
            if self.row.as_ref().is_some_and(|row| row.stacked)
                && self
                    .cell
                    .as_ref()
                    .is_some_and(|cell| cell.text.len() >= MAX_BLOCK_TEXT)
            {
                self.flush_current_cell_piece(out)?;
            }
        }
        Ok(())
    }

    /// Best-effort close for malformed/truncated markup.
    pub fn finish(&mut self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        self.finish_caption(out)?;
        self.finish_row(out)?;
        self.decide(out)?;
        structured::write_table_end(out)
    }

    fn start_cell(
        &mut self,
        header: bool,
        colspan: u8,
        out: &mut Vec<u8>,
    ) -> Result<(), TryReserveError> {
        self.finish_cell(out)?;
        if self.row.is_none() {
            self.row = Some(Row::new(self.stacked)); // malformed `<td>`: implicit row
        }
        let used = self.row.as_ref().map_or(0, Row::columns);
        let columns = used.saturating_add(colspan as usize);
        let sampled = self.layout.as_ref().map(|layout| layout.columns as usize);
        if columns > MAX_TABLE_COLUMNS || sampled.is_some_and(|count| columns > count) {
            self.make_row_stacked(out)?;
        }
        self.cell = Some(Cell::new(header, colspan));
        Ok(())
    }

    fn finish_cell(&mut self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        let Some(cell) = self.cell.take() else {
            return Ok(());
        };
        let Some(row) = self.row.as_mut() else {
            return Ok(());
        };
        if row.stacked {
            emit_cell(cell, out)
        } else {
            row.cells.try_reserve(1)?;
            row.cells.push(cell);
            Ok(())
        }
    }

    fn finish_row(&mut self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        self.finish_cell(out)?;
        let Some(row) = self.row.take() else {
            return Ok(());
        };
        if row.stacked || row.cells.is_empty() {
            return Ok(());
        }
        if self.stacked {
            return emit_stacked(row, out);
        }
        if let Some(layout) = self.layout {
            return if row.columns() <= layout.columns as usize {
                emit_grid(&row, layout, out)
            } else {
                emit_stacked(row, out)
            };
        }
        self.samples.try_reserve(1)?;
        self.samples.push(row);
        if self.samples.len() >= SAMPLE_ROWS {
            self.decide(out)?;
        }
        Ok(())
    }

    fn finish_caption(&mut self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        let Some(mut caption) = self.caption.take() else {
            return Ok(());
        };
        if caption.text.is_empty() && !caption.streamed {
            return Ok(());
        }
        structured::write_caption(out, &caption.text, false)?;
        caption.text.clear();
        Ok(())
    }

    fn make_row_stacked(&mut self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        if self.row.as_ref().is_some_and(|row| row.stacked) {
            return Ok(());
        }
        if self.layout.is_none() && !self.stacked {
            if self.samples.is_empty() {
                self.stacked = true;
            } else {
                self.decide(out)?;
            }
        }
        let cells = if let Some(row) = self.row.as_mut() {
            row.stacked = true;
            core::mem::take(&mut row.cells)
        } else {
            Vec::new()
        };
        for cell in cells {
            emit_cell(cell, out)?;
        }
        Ok(())
    }

    fn flush_current_cell_piece(&mut self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        if let Some(cell) = self.cell.as_mut() {
            let header = cell.header;
            flush_piece(cell, out, |out, text, continues| {
                structured::write_table_cell(out, text, header, continues)
            })?;
        }
        Ok(())
    }

    fn decide(&mut self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        if self.layout.is_some() || self.stacked {
            if self.stacked {
                for row in core::mem::take(&mut self.samples) {
                    emit_stacked(row, out)?;
                }
            }
            return Ok(());
        }
        let rows = core::mem::take(&mut self.samples);
        let Some(layout) = Layout::from_rows(&rows) else {
            self.stacked = true;
            for row in rows {
                emit_stacked(row, out)?;
            }
            return Ok(());
        };
        self.layout = Some(layout);
        for row in &rows {
            emit_grid(row, layout, out)?;
        }
        Ok(())
    }

    fn boundary(&mut self) {
        if let Some(caption) = self.caption.as_mut() {
            caption.boundary();
        } else if let Some(cell) = self.cell.as_mut() {
            cell.boundary();
        }
    }
}

struct Cell {
    text: String,
    header: bool,
    colspan: u8,
    pending_space: bool,
    streamed: bool,
}

impl Cell {
    fn new(header: bool, colspan: u8) -> Self {
        Self {
            text: String::new(),
            header,
            colspan: colspan.max(1),
            pending_space: false,
            streamed: false,
        }
    }

    fn push(&mut self, ch: char) -> Result<(), TryReserveError> {
        if ch.is_whitespace() {
            self.boundary();
            return Ok(());
        }
        let space = usize::from(self.pending_space && !self.text.is_empty());
        let need = space + ch.len_utf8();
        if self.text.capacity() - self.text.len() < need {
            self.text.try_reserve(need)?;
        }
        if space != 0 {
            self.text.push(' ');
        }
        self.text.push(ch);
        self.pending_space = false;
        Ok(())
    }

    fn boundary(&mut self) {
        if !self.text.is_empty() {
            self.pending_space = true;
        }
    }
}

struct Row {
    cells: Vec<Cell>,
    stacked: bool,
}

impl Row {
    fn new(stacked: bool) -> Self {
        Self {
            cells: Vec::new(),
            stacked,
        }
    }

    fn columns(&self) -> usize {
        self.cells.iter().map(|cell| cell.colspan as usize).sum()
    }

    fn bytes(&self) -> usize {
        self.cells.iter().map(|cell| cell.text.len()).sum()
    }
}

#[derive(Clone, Copy)]
struct Layout {
    columns: u8,
    widths: [u16; MAX_TABLE_COLUMNS],
}

impl Layout {
    fn from_rows(rows: &[Row]) -> Option<Self> {
        let columns = rows.iter().map(Row::columns).max()?;
        if !(2..=MAX_TABLE_COLUMNS).contains(&columns) {
            return None;
        }
        let mut widths = [1; MAX_TABLE_COLUMNS];
        for row in rows {
            let mut column = 0;
            for cell in &row.cells {
                let span = (cell.colspan as usize).min(columns - column);
                if span == 0 {
                    break;
                }
                let natural = cell.text.chars().count().clamp(1, u16::MAX as usize);
                let per_column = natural.div_ceil(span) as u16;
                for width in widths.iter_mut().skip(column).take(span) {
                    *width = (*width).max(per_column);
                }
                column += span;
            }
        }
        Some(Self {
            columns: columns as u8,
            widths,
        })
    }
}

fn emit_grid(row: &Row, layout: Layout, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
    let mut cells: heapless::Vec<BorrowedCell<'_>, MAX_TABLE_COLUMNS> = heapless::Vec::new();
    for cell in &row.cells {
        let _ = cells.push(BorrowedCell {
            text: &cell.text,
            colspan: cell.colspan,
            header: cell.header,
        });
    }
    structured::write_table_row(out, layout.columns, &layout.widths, &cells)
}

fn emit_stacked(row: Row, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
    for cell in row.cells {
        emit_cell(cell, out)?;
    }
    Ok(())
}

fn emit_cell(mut cell: Cell, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
    while cell.text.len() >= MAX_BLOCK_TEXT {
        let header = cell.header;
        flush_piece(&mut cell, out, |out, text, continues| {
            structured::write_table_cell(out, text, header, continues)
        })?;
    }
    structured::write_table_cell(out, &cell.text, cell.header, false)
}

fn flush_piece(
    cell: &mut Cell,
    out: &mut Vec<u8>,
    write: impl FnOnce(&mut Vec<u8>, &str, bool) -> Result<(), TryReserveError>,
) -> Result<(), TryReserveError> {
    let (cut, keep) = split_point(&cell.text);
    if cut == 0 {
        return Ok(());
    }
    write(out, cell.text.get(..cut).unwrap_or(""), true)?;
    cell.text.drain(..keep);
    cell.streamed = true;
    Ok(())
}

fn split_point(text: &str) -> (usize, usize) {
    match text
        .get(..MAX_BLOCK_TEXT.min(text.len()))
        .unwrap_or(text)
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
    {
        Some((at, ch)) if at > 0 => (at, at + ch.len_utf8()),
        _ => {
            let mut at = MAX_BLOCK_TEXT.min(text.len());
            while at > 0 && !text.is_char_boundary(at) {
                at -= 1;
            }
            (at, at)
        }
    }
}

fn colspan(attrs: &str) -> u8 {
    super::super::attr(attrs, "colspan")
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(1)
        .clamp(1, u8::MAX as u16) as u8
}

fn is_boundary(name: &str) -> bool {
    const BOUNDARY: &[&str] = &[
        "br",
        "p",
        "div",
        "li",
        "ul",
        "ol",
        "dl",
        "dd",
        "dt",
        "blockquote",
        "pre",
        "tr",
        "td",
        "th",
        "caption",
        "section",
        "article",
        "figure",
        "figcaption",
    ];
    BOUNDARY.iter().any(|tag| name.eq_ignore_ascii_case(tag))
}
