//! The paginator: pack a [`Document`]'s block stream into screen pages against a
//! **height budget** — the reader's page widget.
//!
//! This is the measurable-widget model applied to the most demanding client. It
//! owns the book cursor and the back-navigation stack, streams blocks into a
//! single reused **page buffer**, and *pushes* each block's components (wrapped
//! text lines, an image, a rule) onto the page until the next one would overflow
//! the budget — that overflow is the signal to stop streaming. So a page turn
//! allocates nothing on the hot path (the memory discipline the whole project
//! runs on), and the rendered text borrows the page buffer directly (see
//! [`Pager::item`]).
//!
//! A page's laid-out contents are a list of [`PageItem`]s — each carries the
//! font it measured and lays out with, so the reader renders headings, rules and
//! images alongside body text with the same [`crate::layout`] machinery as every
//! other screen. The per-block packing against the budget lives in [`place`].

mod place;
mod table;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use super::{
    Block, Document, ImageRef, InlineStyle, ListMarker, Position, RecordWindow, StyleMark,
    MAX_INLINE_IMAGES, MAX_RUNS, MAX_TABLE_COLUMNS, OBJECT_REPLACEMENT,
};
use crate::typography::{Align, Font};
use place::{place_image, place_rule, place_spacer, place_text, Metrics, Packer};
use table::{place_table_cell, place_table_row, table_line_cells, TableLine};

/// Most components a page can hold. Comfortably above any device's items-per-page
/// (~15–25 body lines); the height budget stops layout well before this, so it
/// is only a runaway backstop.
const MAX_ITEMS: usize = 64;

/// Horizontal text inset inside a table cell. Shared with the final widget
/// lowering so wrapping and drawing use identical geometry.
pub(crate) const TABLE_CELL_PADDING: u32 = 3;

/// One laid-out component of the current page, borrowed from the reused page
/// buffer. The reader lowers each to a [`crate::layout::Widget`].
pub enum PageItem<'a> {
    /// A wrapped line of text in its role font; an empty string is a blank
    /// spacer between paragraphs. The whole line's text is contiguous here; its
    /// inline styling is read separately via [`Pager::line_spans`], so a
    /// text-only consumer can ignore styling.
    Line {
        text: &'a str,
        font: Font,
        align: Align,
        inset: u16,
        marker: Option<ListMarker>,
        quote_depth: u8,
    },
    /// One visual line of a bordered table row.
    TableLine {
        cells: heapless::Vec<TableLineCell<'a>, MAX_TABLE_COLUMNS>,
        font: Font,
        top: bool,
        bottom: bool,
        height: u16,
    },
    /// A whole image, laid out scaled-to-width by the layout pass.
    Image(ImageRef),
    /// A horizontal rule.
    Rule,
}

/// One styled span of a display line: a contiguous slice of the line's text and
/// the inline style it carries. Borrowed from the page buffer — no copy.
pub struct Span<'a> {
    pub text: &'a str,
    pub style: InlineStyle,
}

/// One borrowed cell fragment on a [`PageItem::TableLine`].
#[derive(Clone, Copy)]
pub struct TableLineCell<'a> {
    pub text: &'a str,
    pub x: u16,
    pub width: u16,
    pub header: bool,
}

/// An inline image placed *within* a display line, at the byte offset into the
/// page buffer where its invisible sentinel sits. Built as lines are placed,
/// read back by [`Pager::line_fragments`] to interleave images with the line's
/// text. (Own-row / figure images are [`Placed::Image`] instead.)
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ImageAnchor {
    pub at: u32,
    pub image: ImageRef,
}

/// One piece of a display line in reading order: a styled text span or an inline
/// image. A line with no inline images is all [`LineFragment::Text`] — the same
/// spans [`Pager::line_spans`] yields.
pub enum LineFragment<'a> {
    Text(Span<'a>),
    Image(ImageRef),
}

/// Most pieces one wrapped display line splits into: its style spans plus inline
/// images, with headroom for images splitting a span in two. A line that would
/// exceed this drops the tail (graceful; only pathological markup reaches it).
const MAX_LINE_FRAGMENTS: usize = MAX_RUNS + 2 * MAX_INLINE_IMAGES;

/// A laid-out page of a book, plus the cursor and history to move through it.
pub struct Pager {
    // `Send` so the emulator can drive the app from request threads (matching
    // its `Box<dyn Storage + Send>`); the firmware is single-threaded and
    // doesn't care.
    doc: Box<dyn Document + Send>,
    content_width: u32,
    /// The pixel height one page may fill — the budget components are packed
    /// against.
    page_height: u32,
    /// The reading face body text lays out in ([`Font::Reading`] at the user's
    /// size, or [`Font::Body`] for plain-text/tests); headings scale from it via
    /// [`Font::reading_heading`].
    body_font: Font,

    /// The current page's text, filtered (`\t`/`\r` → space) and reused every
    /// page — line spans index into this.
    page: Vec<u8>,
    /// Inline-style boundaries over [`page`](Self::page), reused every page — how
    /// [`line_spans`](Self::line_spans) recovers a line's styled spans without
    /// copying its text.
    marks: Vec<StyleMark>,
    /// Inline images placed within lines this page, by page-buffer offset —
    /// reused every page; how [`line_fragments`](Self::line_fragments) interleaves
    /// images with a line's text.
    image_anchors: Vec<ImageAnchor>,
    /// Structured-record read window, reused.
    scratch: Vec<u8>,
    /// Logical range currently held in `scratch` for consecutive record reads.
    window: RecordWindow,
    /// The current page's laid-out components, reused every page.
    items: Items,

    /// Start of the current page.
    position: Position,
    /// Start of the next page, or `None` if this is the last page.
    next: Option<Position>,
    /// Page-start positions already shown, newest at the back (Prev pops it).
    back: VecDeque<Position>,
    /// Set when a read failed mid-book (card pulled).
    error: Option<StorageError>,
}

/// A placed component; the text-bearing case stores a byte range into
/// [`Pager::page`] (`len == 0` is a blank spacer) plus the font it uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placed {
    Line {
        start: u32,
        len: u32,
        font: Font,
        align: Align,
        inset: PlacedInset,
        marker: Option<ListMarker>,
    },
    TableLine {
        cells_at: u16,
        cells: u8,
        font: Font,
        top: bool,
        bottom: bool,
        height: u16,
    },
    Image(ImageRef),
    Rule,
}

/// Pixel inset plus one internal quote bit. Device content is under 800 px
/// wide, so the high bit is otherwise unused; keeping it here preserves the
/// original placed-line size and avoids another write on every ordinary line.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PlacedInset(u16);

impl PlacedInset {
    const QUOTE: u16 = 1 << 15;
    const PIXELS: u16 = Self::QUOTE - 1;

    fn plain(pixels: u16) -> Self {
        Self(pixels.min(Self::PIXELS))
    }

    fn quote(pixels: u16) -> Self {
        Self(Self::plain(pixels).0 | Self::QUOTE)
    }

    fn pixels(self) -> u16 {
        self.0 & Self::PIXELS
    }

    fn quote_depth(self, font: Font) -> u8 {
        if self.0 & Self::QUOTE == 0 {
            return 0;
        }
        let step = crate::layout::quote_layout(font, 1, u32::MAX).step.max(1);
        self.pixels().div_ceil(step).clamp(1, u16::from(u8::MAX)) as u8
    }
}

/// The current page's laid-out components, reserved once and reused every page.
type Items = Vec<Placed>;

fn items_full(items: &Items) -> bool {
    items.len() >= MAX_ITEMS
}

/// Outcome of placing one block (or spacer) onto the page: either it fit and
/// streaming continues, or the budget is full and the next page begins at the
/// returned position (mid-block for a partially-placed text run).
enum Placement {
    Placed,
    Full(Position),
}

/// Structured-record read granularity, and the page-buffer ceiling.
const SCRATCH_BYTES: usize = 8192;

/// Open-time reserve for the page text buffer, and the ceiling it may never
/// grow past: the layout loop breaks a page early rather than exceed it.
/// Growing this buffer lazily was an *infallible* allocation mid-decode — a
/// 4380-byte `extend` panicked the tight heap and halted the executor.
/// Several times any real page's text (a page is geometry-bounded to ~2-4 KB).
const PAGE_TEXT_CAP: usize = 16 * 1024;

/// Ordinary pages reserve this many style boundaries up front. A page with
/// unusually dense inline styling may grow fallibly up to [`PAGE_MARKS_CAP`].
const PAGE_MARKS_INITIAL: usize = 128;

/// Hard style-boundary cap; a mark past it is dropped (a lost bold/italic
/// boundary on a hostile page, never an unbounded allocation).
const PAGE_MARKS_CAP: usize = 512;

/// Open-time reserve for the inline-image anchor list; same drop policy.
const PAGE_ANCHORS_CAP: usize = 64;

/// The Prev history's entry bound (see `push_bounded`), reserved at open so
/// turning pages never grows the deque either.
const BACK_CAP: usize = 1024;

impl Pager {
    /// Open `doc` at the start and lay out the first page. `page_height` is the
    /// pixel height available for page content; `body_font` is the reading face
    /// body text pages in.
    pub fn open(
        doc: Box<dyn Document + Send>,
        content_width: u32,
        page_height: u32,
        body_font: Font,
        storage: &mut dyn Storage,
    ) -> Self {
        crate::profile_scope!("pager.open");
        // Every per-page buffer takes its full capacity now, fallibly, on the
        // open-time heap — after this the pager never allocates: page turns
        // reuse these buffers, and the layout loop treats their capacity as a
        // hard page boundary. (The lazy warm-up growth this replaces was an
        // infallible mid-decode allocation that panicked the device.)
        let mut page = Vec::new();
        let mut marks = Vec::new();
        let mut image_anchors = Vec::new();
        let mut scratch = Vec::new();
        let mut items = Vec::new();
        let mut back = VecDeque::new();
        let reserved = page.try_reserve_exact(PAGE_TEXT_CAP).is_ok()
            && marks.try_reserve_exact(PAGE_MARKS_INITIAL).is_ok()
            && image_anchors.try_reserve_exact(PAGE_ANCHORS_CAP).is_ok()
            && items.try_reserve_exact(MAX_ITEMS).is_ok()
            && scratch.try_reserve_exact(SCRATCH_BYTES).is_ok()
            && back.try_reserve(BACK_CAP).is_ok();
        scratch.resize(scratch.capacity().min(SCRATCH_BYTES), 0);
        let mut pager = Self {
            doc,
            content_width,
            page_height,
            body_font,
            page,
            marks,
            image_anchors,
            scratch,
            window: RecordWindow::default(),
            items,
            position: Position::default(),
            next: None,
            back,
            error: None,
        };
        if !reserved {
            // No heap for a pager: surface as an unreadable book instead of
            // panicking later. Open runs on a fresh heap, so this is rare.
            pager.error = Some(ferris_hal::StorageError::Io);
            return pager;
        }
        pager.layout(storage, Position::default());
        pager
    }

    /// Lend the current page's reusable workspace to a foreground operation.
    /// The document, position, and navigation history remain intact.
    pub(crate) fn release_page_buffers(&mut self) {
        self.page = Vec::new();
        self.marks = Vec::new();
        self.image_anchors = Vec::new();
        self.scratch = Vec::new();
        self.items = Vec::new();
        self.window.clear();
    }

    /// Recreate workspace released by [`Self::release_page_buffers`] and lay
    /// out the same visible page again.
    pub(crate) fn restore_page_buffers(&mut self, storage: &mut dyn Storage) -> bool {
        let reserved = self.page.try_reserve_exact(PAGE_TEXT_CAP).is_ok()
            && self.marks.try_reserve_exact(PAGE_MARKS_INITIAL).is_ok()
            && self
                .image_anchors
                .try_reserve_exact(PAGE_ANCHORS_CAP)
                .is_ok()
            && self.items.try_reserve_exact(MAX_ITEMS).is_ok()
            && self.scratch.try_reserve_exact(SCRATCH_BYTES).is_ok();
        if !reserved {
            self.error = Some(ferris_hal::StorageError::Io);
            return false;
        }
        self.scratch.resize(SCRATCH_BYTES, 0);
        self.layout(storage, self.position);
        true
    }

    /// Resume at a saved page start: rebuild the back-stack by replaying page
    /// boundaries from the beginning up to `target`, then lay `target` out. A
    /// `target` past a shrunk book falls back to the start.
    pub fn resume(&mut self, storage: &mut dyn Storage, target: Position) {
        self.back.clear();
        let mut start = Position::default();
        while start < target {
            self.layout(storage, start);
            match self.next {
                Some(next) if next <= target => {
                    push_bounded(&mut self.back, start);
                    start = next;
                }
                // End of book, or the page at `start` already contains `target`.
                _ => break,
            }
        }
        self.layout(storage, start);
        // A saved place past an edited/shrunk book lays out empty: restart.
        if self.error.is_none() && self.items.is_empty() && start != Position::default() {
            self.back.clear();
            self.layout(storage, Position::default());
        }
    }

    /// Resume via a precomputed page-map: if `target` is one of the map's page
    /// starts, seed the Prev back-stack from the starts that precede it and lay
    /// `target` out. Unlike [`resume`], which re-lays every page from the start to
    /// rebuild that history — `O(pages)` of SD reads, seconds on a book read far
    /// in — this consumes the starts the persisted map already holds, so the only
    /// layout is `target` itself.
    ///
    /// `starts` must be this book's page starts, in reading order, at this
    /// geometry and font (the map loader validates the geometry/font). Crucially,
    /// the fast path is taken **only when `target` is an exact page start in the
    /// map**: a saved position can drift off the map's boundaries — e.g. a page
    /// break forced by the decode frontier while the book was still decoding lands
    /// *between* the fully-decoded book's boundaries — and seeding history from a
    /// `target` the map doesn't contain desyncs Prev. A readable mismatch is
    /// landed on directly; a stale offset that decodes to nothing falls back to
    /// the nearest earlier mapped page, never an unbounded synchronous replay.
    ///
    /// [`resume`]: Self::resume
    pub fn resume_from_starts(
        &mut self,
        storage: &mut dyn Storage,
        target: Position,
        starts: &[Position],
    ) {
        crate::profile_scope!("pager.resume");
        let idx = match starts.binary_search(&target) {
            Ok(idx) => idx,
            Err(insert) => {
                // A real off-map boundary can come from the partial-decode page
                // grid, so try it directly. An old cache-format offset instead
                // decodes to nothing; the valid map already has the closest
                // safe page and avoids replaying a whole large book on open.
                self.seek(storage, target);
                if !self.items.is_empty() || target == Position::default() {
                    return;
                }
                insert.saturating_sub(1)
            }
        };
        let mapped = starts.get(idx).copied().unwrap_or_default();
        self.back.clear();
        for &start in starts.get(..idx).unwrap_or(&[]) {
            push_bounded(&mut self.back, start);
        }
        self.layout(storage, mapped);
        // A cache the header check couldn't tell had shrunk/changed: recover with
        // one bounded read from the start rather than replaying every page.
        if self.error.is_none() && self.items.is_empty() && mapped != Position::default() {
            self.back.clear();
            self.layout(storage, Position::default());
        }
    }

    /// Re-lay-out the current page against a cache that has grown — a background
    /// decode appended more sections since the last layout. Appends only add
    /// content *after* the current page start, so `position` and the back-stack
    /// stay valid; only the last page (the one whose `next` was `None`) can gain
    /// lines or make a following page reachable. Returns whether the visible page
    /// changed, so the caller repaints only when something actually appeared.
    /// Meant to be called at the decoded edge ([`at_end`](Self::at_end)).
    pub fn refresh_tail(&mut self, storage: &mut dyn Storage) -> bool {
        let before_items = self.items.len();
        let before_at_end = self.next.is_none();
        self.layout(storage, self.position);
        self.items.len() != before_items || self.next.is_none() != before_at_end
    }

    /// Jump directly to the page starting at `target` — a single layout, no
    /// history replay. The Prev back-stack is cleared and rebuilt lazily on the
    /// first [`prev_page`], so a deep jump costs `O(1)` SD reads instead of the
    /// `O(pages)` a [`resume`] would. Used to land on a saved place the moment its
    /// content decodes (the reader's restore-across-a-rebuild path) without
    /// re-paginating the book. `target` must be a real page start.
    ///
    /// [`resume`]: Self::resume
    /// [`prev_page`]: Self::prev_page
    pub fn seek(&mut self, storage: &mut dyn Storage, target: Position) {
        crate::profile_scope!("pager.seek");
        self.back.clear();
        self.layout(storage, target);
    }

    /// Re-lay the current place at new page geometry. Reading positions are
    /// block/byte based rather than page-number based, so the same `target`
    /// remains valid when a font-size change moves page breaks.
    ///
    /// The live page is snapshotted fallibly, then the existing full-capacity
    /// buffers are reused. A read, truncation, or allocation failure restores
    /// the exact visible page and navigation state so the caller can offer Retry.
    pub fn reflow(
        &mut self,
        storage: &mut dyn Storage,
        content_width: u32,
        page_height: u32,
        body_font: Font,
        target: Position,
    ) -> bool {
        let mut old_page = Vec::new();
        let mut old_marks = Vec::new();
        let mut old_image_anchors = Vec::new();
        let mut old_items = Vec::new();
        let reserved = old_page.try_reserve_exact(self.page.len()).is_ok()
            && old_marks.try_reserve_exact(self.marks.len()).is_ok()
            && old_image_anchors
                .try_reserve_exact(self.image_anchors.len())
                .is_ok()
            && old_items.try_reserve_exact(self.items.len()).is_ok();
        if !reserved {
            return false;
        }
        old_page.extend_from_slice(&self.page);
        old_marks.extend_from_slice(&self.marks);
        old_image_anchors.extend_from_slice(&self.image_anchors);
        old_items.extend_from_slice(&self.items);

        let had_items = !self.items.is_empty();
        let old_geometry = (self.content_width, self.page_height, self.body_font);
        let old_position = self.position;
        let old_next = self.next;
        let old_error = self.error;

        // Re-read the old page first. A decoded EPUB cache can turn a missing or
        // truncated later record into `Ok(None)`; requiring the deterministic
        // old layout to retain the whole snapshot catches that silent short read.
        self.layout(storage, old_position);
        let source_readable = self.error.is_none()
            && self.page.starts_with(&old_page)
            && self.marks.starts_with(&old_marks)
            && self.image_anchors.starts_with(&old_image_anchors)
            && self.items.starts_with(&old_items);
        if source_readable {
            self.content_width = content_width;
            self.page_height = page_height;
            self.body_font = body_font;
            self.layout(storage, target);
        }
        if source_readable && self.error.is_none() && (!had_items || !self.items.is_empty()) {
            self.back.clear();
            return true;
        }

        self.page.clear();
        self.page.extend_from_slice(&old_page);
        self.marks.clear();
        self.marks.extend_from_slice(&old_marks);
        self.image_anchors.clear();
        self.image_anchors.extend_from_slice(&old_image_anchors);
        self.items.clear();
        self.items.extend_from_slice(&old_items);
        (self.content_width, self.page_height, self.body_font) = old_geometry;
        self.position = old_position;
        self.next = old_next;
        self.error = old_error;
        self.window.clear();
        false
    }

    /// The current page's start (persist this to resume here later).
    #[must_use]
    pub fn position(&self) -> Position {
        self.position
    }

    /// The first image laid out on the book's front page, without changing the
    /// visible page or its Prev/Next history. Used lazily by the reader menu so
    /// normal opens never pay to revisit the front page.
    pub(crate) fn front_page_image(&mut self, storage: &mut dyn Storage) -> Option<ImageRef> {
        let visible = self.position;
        let visible_next = self.next;
        if visible != Position::default() {
            self.layout(storage, Position::default());
        }
        let image = (0..self.item_count()).find_map(|index| match self.item(index) {
            Some(PageItem::Image(image)) => Some(image),
            Some(PageItem::Line { .. }) => {
                self.line_fragments(index)
                    .iter()
                    .find_map(|fragment| match fragment {
                        LineFragment::Image(image) => Some(*image),
                        LineFragment::Text(_) => None,
                    })
            }
            _ => None,
        });
        if visible != Position::default() {
            self.layout(storage, visible);
            // A previous-page turn may deliberately pin this boundary to the
            // exact page it came from; a re-layout computes a natural boundary
            // that can differ while an EPUB is still decoding.
            self.next = visible_next;
        }
        image
    }

    /// Visit the ordinary XHTML records in one cached spine section, reusing
    /// the pager's existing read window. The on-demand TOC resolver uses the
    /// ordinal emitted by the XHTML parser, deliberately ignoring image and
    /// table records on both sides so decoded image success cannot shift a
    /// fragment target.
    pub(crate) fn visit_section_records(
        &mut self,
        section: usize,
        storage: &mut dyn Storage,
        mut visit: impl FnMut(u32, Position),
    ) {
        let mut at = crate::doc::structured::section_position(section, 0);
        let mut ordinal = 0_u32;
        self.window.clear();
        loop {
            let read =
                match self
                    .doc
                    .block_at_windowed(at, storage, &mut self.scratch, &mut self.window)
                {
                    Ok(Some(read)) => read,
                    _ => break,
                };
            let next = read.next;
            if matches!(
                read.block,
                Block::Paragraph(_)
                    | Block::Pre(_)
                    | Block::Heading { .. }
                    | Block::ListItem { .. }
                    | Block::Quote { .. }
                    | Block::Rule
            ) {
                visit(
                    ordinal,
                    Position {
                        block: at,
                        within: 0,
                    },
                );
                ordinal = ordinal.saturating_add(1);
            }
            if crate::doc::structured::split_section_position(next)
                .is_some_and(|position| position.section != section)
            {
                break; // `SectionedDocument` chained through this section's EOF
            }
            if next == at {
                break;
            }
            at = next;
        }
        self.window.clear();
    }

    /// Whether the current page is the last one.
    #[must_use]
    pub fn at_end(&self) -> bool {
        self.next.is_none()
    }

    /// Whether the last read failed (card pulled mid-book).
    #[must_use]
    pub fn errored(&self) -> bool {
        self.error.is_some()
    }

    /// Number of laid-out components on the current page.
    #[must_use]
    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    /// The `index`-th laid-out component, borrowing the page buffer for text.
    pub fn item(&self, index: usize) -> Option<PageItem<'_>> {
        match self.items.get(index)? {
            Placed::Line {
                start,
                len,
                font,
                align,
                inset,
                marker,
            } => {
                let bytes = self.page.get(*start as usize..(*start + *len) as usize)?;
                Some(PageItem::Line {
                    text: core::str::from_utf8(bytes).ok()?,
                    font: *font,
                    align: *align,
                    inset: inset.pixels(),
                    marker: *marker,
                    quote_depth: inset.quote_depth(*font),
                })
            }
            Placed::TableLine {
                cells_at,
                cells,
                font,
                top,
                bottom,
                height,
            } => Some(PageItem::TableLine {
                cells: table_line_cells(&self.page, *cells_at, *cells)?,
                font: *font,
                top: *top,
                bottom: *bottom,
                height: *height,
            }),
            Placed::Image(image) => Some(PageItem::Image(*image)),
            Placed::Rule => Some(PageItem::Rule),
        }
    }

    /// The `index`-th component's text, if it is a text line (empty string = a
    /// blank spacer). A convenience over [`Pager::item`] for the text-only paths.
    pub fn line(&self, index: usize) -> Option<&str> {
        match self.item(index)? {
            PageItem::Line { text, .. } => Some(text),
            _ => None,
        }
    }

    /// The styled spans of the `index`-th component, in reading order — the line's
    /// contiguous text split at inline-style boundaries. One span for a plain
    /// line, empty for a blank spacer or a non-text item. Each span's text
    /// borrows the page buffer (no copy). The cap matches [`MAX_RUNS`]: a line's
    /// spans come from one block record, whose runs the builder already bounds
    /// there.
    #[must_use]
    pub fn line_spans(&self, index: usize) -> heapless::Vec<Span<'_>, MAX_RUNS> {
        let mut spans = heapless::Vec::new();
        let Some(&Placed::Line { start, len, .. }) = self.items.get(index) else {
            return spans;
        };
        if len == 0 {
            return spans; // blank spacer
        }
        let (lo, hi) = (start, start + len);
        for (i, mark) in self.marks.iter().enumerate() {
            let region_end = self
                .marks
                .get(i + 1)
                .map_or(self.page.len() as u32, |next| next.at);
            let (a, b) = (mark.at.max(lo), region_end.min(hi));
            if a >= b {
                continue; // this run does not overlap the line
            }
            // `a`/`b` are line and run boundaries — both char boundaries — so the
            // slice is valid UTF-8; skip defensively if a corrupt offset isn't.
            let Some(text) = self
                .page
                .get(a as usize..b as usize)
                .and_then(|bytes| core::str::from_utf8(bytes).ok())
            else {
                continue;
            };
            if spans
                .push(Span {
                    text,
                    style: mark.style,
                })
                .is_err()
            {
                break; // more spans than a record's runs: cannot happen, stay total
            }
        }
        spans
    }

    /// The `index`-th component's pieces in reading order — styled text spans and
    /// inline images interleaved by position. A line with no inline images is the
    /// same styled spans as [`line_spans`](Self::line_spans), wrapped in
    /// [`LineFragment::Text`]; empty for a spacer or non-text item. The reader
    /// lowers these to a single row that flows text and pictures together.
    #[must_use]
    pub fn line_fragments(
        &self,
        index: usize,
    ) -> heapless::Vec<LineFragment<'_>, MAX_LINE_FRAGMENTS> {
        let mut frags = heapless::Vec::new();
        let Some(&Placed::Line { start, len, .. }) = self.items.get(index) else {
            return frags;
        };
        if len == 0 {
            return frags; // blank spacer
        }
        let (lo, hi) = (start, start + len);
        let sentinel = OBJECT_REPLACEMENT.len_utf8() as u32;
        // Walk the line, cutting at each inline image; between images, the text is
        // split into styled spans exactly as `line_spans` does. Anchors are stored
        // ascending as lines are placed, so those in `[lo, hi)` are in order.
        let mut cursor = lo;
        for anchor in self
            .image_anchors
            .iter()
            .filter(|a| a.at >= lo && a.at < hi)
        {
            self.push_line_text(cursor, anchor.at, &mut frags);
            if frags.push(LineFragment::Image(anchor.image)).is_err() {
                return frags;
            }
            cursor = anchor.at + sentinel;
        }
        self.push_line_text(cursor, hi, &mut frags);
        frags
    }

    /// Push the styled text spans of the page-buffer range `[lo, hi)` onto `out`
    /// as [`LineFragment::Text`], clipped to the marks that overlap it. Shared by
    /// [`line_fragments`](Self::line_fragments) across each inline-image gap.
    fn push_line_text<'a>(
        &'a self,
        lo: u32,
        hi: u32,
        out: &mut heapless::Vec<LineFragment<'a>, MAX_LINE_FRAGMENTS>,
    ) {
        if lo >= hi {
            return;
        }
        for (i, mark) in self.marks.iter().enumerate() {
            let region_end = self
                .marks
                .get(i + 1)
                .map_or(self.page.len() as u32, |next| next.at);
            let (a, b) = (mark.at.max(lo), region_end.min(hi));
            if a >= b {
                continue;
            }
            let Some(text) = self
                .page
                .get(a as usize..b as usize)
                .and_then(|bytes| core::str::from_utf8(bytes).ok())
            else {
                continue;
            };
            if out
                .push(LineFragment::Text(Span {
                    text,
                    style: mark.style,
                }))
                .is_err()
            {
                return; // more fragments than the cap: drop the tail, stay total
            }
        }
    }

    /// Advance to the next page; a no-op on the last page.
    pub fn next_page(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(next) = self.next else {
            return false;
        };
        push_bounded(&mut self.back, self.position);
        self.layout(storage, next);
        true
    }

    /// Advance, but only onto a *complete* page. With `require_complete` set (a
    /// background decode is still running), a candidate page whose content runs
    /// out early is only the decode frontier — a half-decoded page — so the move
    /// is refused and the reader stays put rather than showing a partial page
    /// that would later fill in. With it clear (the book is fully decoded) the
    /// genuinely-short last page is shown. Returns whether the page advanced.
    pub fn advance_if_complete(
        &mut self,
        storage: &mut dyn Storage,
        require_complete: bool,
    ) -> bool {
        let Some(next) = self.next else {
            return false;
        };
        let previous = self.position;
        self.layout(storage, next);
        // After laying out the candidate page, `self.next` is `Some` exactly when
        // that page filled the height budget (there is a page after it) — i.e. it
        // is a complete page, not the ragged decode frontier.
        if self.next.is_some() || !require_complete {
            push_bounded(&mut self.back, previous);
            true
        } else {
            // Not a full page yet: stay put — restoring the *whole* state,
            // including the forward boundary we tried (which may be a
            // [`prev_page`](Self::prev_page) pin the re-layout would otherwise
            // replace with `previous`'s natural, possibly drifted, boundary —
            // silently skipping the pinned page on the next press).
            self.layout(storage, previous);
            self.next = Some(next);
            false
        }
    }

    /// Go back to the previous page; a no-op on the first page.
    pub fn prev_page(&mut self, storage: &mut dyn Storage) -> bool {
        // After a [`seek`](Self::seek) the history is empty; the first Prev rebuilds
        // it from the start of the book to here (deferred so the jump stayed O(1)),
        // unless we are already at the first page.
        if self.back.is_empty() && self.position != Position::default() {
            self.rebuild_back(storage);
        }
        let Some(previous) = self.back.pop_back() else {
            return false;
        };
        let came_from = self.position;
        self.layout(storage, previous);
        // Turning forward again must land exactly on the page we just left —
        // not on the laid-out page's natural boundary, which can drift from it
        // when the history was rebuilt over a partially-decoded range (the
        // restore window) whose page grid differs from the canonical one.
        self.next = Some(came_from);
        true
    }

    /// Rebuild the Prev back-stack: replay page boundaries from as far back as
    /// the document can walk (the start of the book, or — mid an out-of-order
    /// decode — the start of the contiguous readable range holding the current
    /// page) up to the current page, recording each page start, then re-lay the
    /// current page (the replay overwrote it). `O(pages-to-here)` of SD reads,
    /// paid once when Prev is first pressed after a [`seek`](Self::seek). A
    /// partial-range history exhausts at the range's first page; the next Prev
    /// there rebuilds again, reaching further once more has decoded.
    fn rebuild_back(&mut self, storage: &mut dyn Storage) {
        let current = self.position;
        self.back.clear();
        let mut start = Position {
            block: self.doc.walk_origin(current.block, storage),
            within: 0,
        };
        while start < current {
            self.layout(storage, start);
            match self.next {
                Some(next) if next <= current => {
                    push_bounded(&mut self.back, start);
                    start = next;
                }
                // End of book, or the page at `start` already contains `current`.
                _ => break,
            }
        }
        self.layout(storage, current);
    }

    /// Lay out the page starting at `from`: stream blocks in, delegate each to a
    /// `place_*` helper against the height budget, and record where the next page
    /// begins. The helpers do the packing; this loop only streams and stops on
    /// the first [`Placement::Full`]. Allocates nothing (the page buffer and item
    /// list are reused).
    fn layout(&mut self, storage: &mut dyn Storage, from: Position) {
        self.position = from;
        self.page.clear();
        self.marks.clear();
        self.image_anchors.clear();
        self.items.clear();
        self.error = None;
        self.next = None;
        self.window.clear();
        if self.items.capacity() < MAX_ITEMS {
            self.error = Some(ferris_hal::StorageError::Io);
            return;
        }

        let mut pack = Packer::new(self.page_height);
        let metrics = Metrics {
            content_width: self.content_width,
            body: self.body_font,
        };
        let mut at = from.block;
        let mut within = from.within as usize;
        // No blank line before the first block on the page.
        let mut leading_blank = false;

        loop {
            if items_full(&self.items) {
                self.next = Some(Position {
                    block: at,
                    within: within as u32,
                });
                return;
            }

            // The page buffer never grows past its reserve: a block that
            // could overflow it ends the page early instead (see
            // PAGE_TEXT_CAP — the lazy growth here panicked the device).
            if self.page.len() + crate::doc::structured::MAX_BLOCK_TEXT > self.page.capacity() {
                self.next = Some(Position {
                    block: at,
                    within: within as u32,
                });
                return;
            }

            let read =
                match self
                    .doc
                    .block_at_windowed(at, storage, &mut self.scratch, &mut self.window)
                {
                    Ok(read) => read,
                    Err(super::DocError::Storage(e)) => {
                        self.error = Some(e);
                        self.next = None;
                        return;
                    }
                };
            let Some(read) = read else {
                self.next = None; // end of document
                return;
            };
            // Copied out so the borrow of `read` (and thus `scratch`) can end
            // before the next iteration reads the following block.
            let next = read.next;
            let ends_paragraph = read.ends_paragraph;

            // EPUB spine sections are separate content documents and normally
            // chapters. Keep the first block of each on a fresh screen, unless
            // this page already starts there.
            if let Some(block) = read.page_break_before.filter(|_| !self.items.is_empty()) {
                self.next = Some(Position { block, within: 0 });
                return;
            }

            // A blank spacer separating this block from the previous paragraph.
            if leading_blank {
                if let Placement::Full(pos) = place_spacer(
                    &mut pack,
                    &mut self.items,
                    self.page.len() as u32,
                    metrics,
                    at,
                    within,
                ) {
                    self.next = Some(pos);
                    return;
                }
            }

            let placement = match &read.block {
                Block::TableRow(row) => place_table_row(
                    &mut pack,
                    &mut self.page,
                    &mut self.items,
                    row,
                    metrics,
                    at,
                    TableLine::new(within as u32),
                ),
                Block::TableCell { last, .. } => place_table_cell(
                    &mut pack,
                    &mut self.page,
                    &mut self.items,
                    &mut self.marks,
                    &mut self.image_anchors,
                    &read.block,
                    *last,
                    metrics,
                    Position {
                        block: at,
                        within: within as u32,
                    },
                ),
                // `text().is_some()` covers every text-bearing variant; the arms
                // below cover the rest. The final arm is unreachable, kept total.
                block if block.text().is_some() => place_text(
                    &mut pack,
                    &mut self.page,
                    &mut self.items,
                    &mut self.marks,
                    &mut self.image_anchors,
                    block,
                    metrics,
                    Position {
                        block: at,
                        within: within as u32,
                    },
                ),
                Block::Image(image) => place_image(&mut pack, &mut self.items, *image, metrics, at),
                Block::Rule => place_rule(&mut pack, &mut self.items, at),
                _ => Placement::Placed,
            };
            if let Placement::Full(pos) = placement {
                self.next = Some(pos);
                return;
            }

            // Whole block laid out: on to the next.
            at = next;
            within = 0;
            leading_blank = ends_paragraph;
        }
    }
}

/// Push `value` as the newest history entry, dropping the oldest past the cap.
fn push_bounded(stack: &mut VecDeque<Position>, value: Position) {
    const MAX_BACK: usize = 1024;
    if stack.len() >= MAX_BACK {
        stack.pop_front();
    }
    stack.push_back(value);
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::{String, ToString};

    use super::*;
    use crate::doc::text::TextDocument;
    use crate::test_support::{CountingStorage, MemStorage};
    use crate::typography::{text_width, Weight};

    /// A page height that holds `rows` body lines exactly — so the tests read as
    /// "this many lines per page" against the new pixel budget.
    fn budget(rows: u32) -> u32 {
        rows * Font::Body.line_advance()
    }

    fn pager(text: &[u8], width: u32, rows: u32) -> (Pager, MemStorage) {
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", text);
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let pager = Pager::open(doc, width, budget(rows), Font::Body, &mut storage);
        (pager, storage)
    }

    /// The current page as a single string, blank lines included.
    fn page(p: &Pager) -> String {
        (0..p.item_count())
            .map(|i| p.line(i).unwrap())
            .collect::<std::vec::Vec<_>>()
            .join("\n")
    }

    fn text_pages(mut pager: Pager, storage: &mut MemStorage) -> std::vec::Vec<(u32, String)> {
        let mut pages = std::vec::Vec::new();
        loop {
            pages.push((pager.position().within, page(&pager)));
            if !pager.next_page(storage) {
                return pages;
            }
        }
    }

    /// Independent one-block wrapping reference: the same line measurer, but no
    /// cache decode, page buffer, placement loop, or UTF-8 byte revalidation.
    fn reference_text_pages(text: &str, width: u32, rows: u32) -> std::vec::Vec<(u32, String)> {
        let mut pages = std::vec::Vec::new();
        let mut pos = 0;
        let mut advances = place::AdvanceCache::new();
        while pos < text.len() {
            let start = pos;
            let mut lines = std::vec::Vec::new();
            for _ in 0..rows {
                if pos == text.len() {
                    break;
                }
                let rest = text.get(pos..).expect("reference stays on char boundaries");
                let (visible, consumed, _) = place::measure_line(
                    rest,
                    width,
                    Font::Body,
                    Font::Body.line_advance(),
                    &[],
                    Weight::Regular,
                    false,
                    None,
                    &mut advances,
                );
                assert!(consumed > 0, "reference must make progress");
                lines.push(rest.get(..visible).unwrap().to_string());
                pos += consumed;
            }
            pages.push((start as u32, lines.join("\n")));
        }
        pages
    }

    #[test]
    fn sectioned_pages_read_one_structured_window() {
        use crate::doc::structured::{write_paragraph, SectionedDocument};

        let mut records = std::vec::Vec::new();
        for _ in 0..200 {
            write_paragraph(
                &mut records,
                "A compact cache record stays on one line.",
                &[],
                &[],
                false,
            )
            .unwrap();
        }
        let mut storage = CountingStorage::default();
        storage.inner.seed(
            "/cache.don",
            std::format!("{} 1 1", crate::book::CACHE_FORMAT).as_bytes(),
        );
        storage
            .inner
            .seed(&crate::book::section_file("/cache", 0), &records);
        let doc = Box::new(SectionedDocument::new(
            "/cache".to_string(),
            "/cache.don".to_string(),
            &mut storage,
        ));
        storage.take(); // exclude opening the marker from page-layout I/O

        let mut pager = Pager::open(doc, 480, budget(30), Font::Body, &mut storage);
        let first = storage.take();
        assert!(!pager.at_end(), "fixture must span pages");
        assert_eq!((first.ops, first.bytes), (1, SCRATCH_BYTES as u64));

        let ((next_ok, next, prev_ok, prev), allocations) = crate::book::count_allocations(|| {
            let next_ok = pager.next_page(&mut storage);
            let next = storage.take();
            let prev_ok = pager.prev_page(&mut storage);
            let prev = storage.take();
            (next_ok, next, prev_ok, prev)
        });
        assert!(next_ok);
        assert_eq!((next.ops, next.bytes), (1, SCRATCH_BYTES as u64));
        assert!(prev_ok);
        assert_eq!((prev.ops, prev.bytes), (1, SCRATCH_BYTES as u64));
        assert_eq!(
            allocations, 0,
            "cached section paths and page buffers must make turns allocation-free"
        );
    }

    #[test]
    fn spine_sections_start_on_fresh_pages_and_skip_empty_sections() {
        use crate::doc::structured::{section_position, write_paragraph, SectionedDocument};

        let mut first = std::vec::Vec::new();
        write_paragraph(&mut first, "Chapter one.", &[], &[], false).unwrap();
        let mut third = std::vec::Vec::new();
        write_paragraph(&mut third, "Chapter three.", &[], &[], false).unwrap();

        let mut storage = MemStorage::default();
        storage.seed(
            "/cache.don",
            std::format!("{} 3 3", crate::book::CACHE_FORMAT).as_bytes(),
        );
        storage.seed(&crate::book::section_file("/cache", 0), &first);
        storage.seed(&crate::book::section_file("/cache", 1), &[]);
        storage.seed(&crate::book::section_file("/cache", 2), &third);
        let doc = Box::new(SectionedDocument::new(
            "/cache".to_string(),
            "/cache.don".to_string(),
            &mut storage,
        ));
        let mut pager = Pager::open(doc, 480, budget(10), Font::Body, &mut storage);

        assert_eq!(page(&pager), "Chapter one.");
        assert_eq!(
            pager.next,
            Some(Position {
                block: section_position(2, 0),
                within: 0,
            }),
            "the next page uses the non-empty section's canonical start"
        );
        assert!(pager.next_page(&mut storage));
        assert_eq!(page(&pager), "Chapter three.");
        assert!(pager.at_end());
        assert!(pager.prev_page(&mut storage));
        assert_eq!(page(&pager), "Chapter one.");
    }

    #[test]
    fn a_newly_decoded_section_appears_as_a_new_page() {
        use crate::doc::structured::{write_paragraph, SectionedDocument};

        let mut first = std::vec::Vec::new();
        write_paragraph(&mut first, "Chapter one.", &[], &[], false).unwrap();
        let mut storage = MemStorage::default();
        storage.seed(
            "/cache.don",
            std::format!("{} 1 2", crate::book::CACHE_FORMAT).as_bytes(),
        );
        storage.seed(&crate::book::section_file("/cache", 0), &first);
        let doc = Box::new(SectionedDocument::new(
            "/cache".to_string(),
            "/cache.don".to_string(),
            &mut storage,
        ));
        let mut pager = Pager::open(doc, 480, budget(10), Font::Body, &mut storage);
        assert_eq!(page(&pager), "Chapter one.");
        assert!(pager.at_end());

        let mut second = std::vec::Vec::new();
        write_paragraph(&mut second, "Chapter two.", &[], &[], false).unwrap();
        storage.seed(&crate::book::section_file("/cache", 1), &second);
        storage.seed(
            "/cache.don",
            std::format!("{} 2 2", crate::book::CACHE_FORMAT).as_bytes(),
        );

        assert!(pager.refresh_tail(&mut storage));
        assert_eq!(
            page(&pager),
            "Chapter one.",
            "new content does not fill the preceding chapter's page"
        );
        assert!(pager.next_page(&mut storage));
        assert_eq!(page(&pager), "Chapter two.");
    }

    #[test]
    fn wraps_words_without_splitting_them() {
        let (p, _) = pager(b"the quick brown fox jumps over the lazy dog", 120, 10);
        for i in 0..p.item_count() {
            assert!(text_width(Font::Body, Weight::Regular, p.line(i).unwrap()) <= 120);
        }
        let flat = page(&p).replace('\n', " ");
        assert_eq!(
            flat.split_whitespace().collect::<std::vec::Vec<_>>(),
            "the quick brown fox jumps over the lazy dog"
                .split_whitespace()
                .collect::<std::vec::Vec<_>>()
        );
    }

    #[test]
    fn list_items_keep_a_hanging_indent_across_wrapped_lines() {
        use crate::doc::structured::{
            write_list_end, write_list_item, write_paragraph, StructuredDocument,
        };

        let mut bytes = std::vec::Vec::new();
        write_list_item(
            &mut bytes,
            Some(ListMarker::Ordinal(-2)),
            1,
            "A deliberately long list item that wraps onto several display lines.",
            &[],
            &[],
            false,
        )
        .unwrap();
        write_list_end(&mut bytes).unwrap();
        write_paragraph(&mut bytes, "After.", &[], &[], false).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/b.fbk", &bytes);
        let pager = Pager::open(
            Box::new(StructuredDocument::new("/b.fbk".to_string())),
            150,
            budget(20),
            Font::Body,
            &mut storage,
        );

        let lines: std::vec::Vec<_> = (0..pager.item_count())
            .filter_map(|index| match pager.item(index) {
                Some(PageItem::Line {
                    text,
                    inset,
                    marker,
                    ..
                }) if !text.is_empty() && text != "After." => {
                    Some((text.to_string(), inset, marker))
                }
                _ => None,
            })
            .collect();
        assert!(lines.len() > 1, "fixture must wrap");
        assert_eq!(lines[0].2, Some(ListMarker::Ordinal(-2)));
        assert!(lines.iter().skip(1).all(|line| line.2.is_none()));
        assert!(lines.iter().all(|line| line.1 == lines[0].1 && line.1 > 0));
        assert!(
            (0..pager.item_count())
                .any(|index| matches!(pager.item(index), Some(PageItem::Line { text: "", .. }))),
            "the outer-list boundary restores paragraph spacing"
        );
    }

    #[test]
    fn blockquotes_keep_depth_and_indent_across_wrapped_lines() {
        use crate::doc::structured::{write_paragraph, write_quote, StructuredDocument};

        let mut bytes = std::vec::Vec::new();
        write_quote(
            &mut bytes,
            2,
            "A deliberately long nested quotation that wraps onto several display lines.",
            &[],
            &[],
            false,
        )
        .unwrap();
        write_paragraph(&mut bytes, "After.", &[], &[], false).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/b.fbk", &bytes);
        let pager = Pager::open(
            Box::new(StructuredDocument::new("/b.fbk".to_string())),
            150,
            budget(20),
            Font::Body,
            &mut storage,
        );

        let quoted: std::vec::Vec<_> = (0..pager.item_count())
            .filter_map(|index| match pager.item(index) {
                Some(PageItem::Line {
                    text,
                    inset,
                    quote_depth,
                    ..
                }) if !text.is_empty() && text != "After." => {
                    Some((text.to_string(), inset, quote_depth))
                }
                _ => None,
            })
            .collect();
        assert!(quoted.len() > 1, "fixture must wrap");
        assert!(quoted
            .iter()
            .all(|(_, inset, depth)| *inset > 0 && *depth == 2));
        assert!(matches!(
            (0..pager.item_count()).find_map(|index| match pager.item(index) {
                Some(PageItem::Line {
                    text: "After.",
                    inset,
                    quote_depth,
                    ..
                }) => Some((inset, quote_depth)),
                _ => None,
            }),
            Some((0, 0))
        ));
    }

    #[test]
    fn blank_line_separates_paragraphs() {
        let (p, _) = pager(b"one\n\nthree", 1000, 10);
        assert_eq!(page(&p), "one\n\nthree");
        assert!(p.at_end());
    }

    #[test]
    fn refresh_tail_reveals_appended_content() {
        // A one-line book, showing its only (and last) page.
        let (mut p, mut storage) = pager(b"one", 1000, 1);
        assert!(p.at_end());
        assert_eq!(page(&p), "one");

        // A background decode appended more sections: refresh_tail re-lays the
        // current page, reveals that a next page now exists, and reports change.
        storage.seed("/b.txt", b"one\n\ntwo\n\nthree");
        assert!(p.refresh_tail(&mut storage), "appended content revealed");
        assert!(!p.at_end(), "no longer the last page");
        assert_eq!(page(&p), "one", "page start is preserved");
        // Idempotent: with no further growth it reports no change.
        assert!(!p.refresh_tail(&mut storage));
    }

    #[test]
    fn single_newline_is_a_hard_line_break() {
        let (p, _) = pager(b"one\ntwo\n\nfour", 1000, 10);
        assert_eq!(page(&p), "one\ntwo\n\nfour");
    }

    #[test]
    fn hard_breaks_a_word_longer_than_the_line() {
        let (p, _) = pager(b"supercalifragilisticexpialidocious", 80, 10);
        assert!(p.item_count() > 1, "long word must wrap");
        assert_eq!(
            page(&p).replace('\n', ""),
            "supercalifragilisticexpialidocious"
        );
    }

    #[test]
    fn a_page_holds_only_what_the_height_budget_allows() {
        // Six one-word paragraphs, each its own line plus a blank spacer: with a
        // 3-line budget the first page can only hold "a", blank, "b".
        let (p, _) = pager(b"a\n\nb\n\nc\n\nd", 1000, 3);
        assert_eq!(page(&p), "a\n\nb");
        assert!(!p.at_end(), "more pages follow the budget-filled first one");
    }

    #[test]
    fn pages_forward_and_back_land_on_the_same_pages() {
        let body: String = (0..40)
            .map(|i| std::format!("Paragraph {i} has a fair amount of text to wrap.\n\n"))
            .collect();
        let (mut p, mut s) = pager(body.as_bytes(), 200, 6);
        let p0 = page(&p);
        assert!(p.next_page(&mut s));
        let p1 = page(&p);
        assert_ne!(p0, p1, "next turns the page");
        assert!(p.next_page(&mut s));
        let p2 = page(&p);
        assert!(p.prev_page(&mut s));
        assert_eq!(page(&p), p1, "prev returns to the previous page");
        assert!(p.prev_page(&mut s));
        assert_eq!(page(&p), p0, "prev returns to the first page");
        assert_ne!(p1, p2);
    }

    #[test]
    fn prev_on_the_first_page_is_inert() {
        let (mut p, mut s) = pager(b"only a little text", 500, 10);
        assert!(!p.prev_page(&mut s));
    }

    #[test]
    fn resume_lands_on_the_saved_page_and_back_works() {
        let body: String = (0..40)
            .map(|i| {
                std::format!("Paragraph {i} with enough words to fill several lines here.\n\n")
            })
            .collect();
        let (mut p, mut s) = pager(body.as_bytes(), 200, 6);
        p.next_page(&mut s);
        p.next_page(&mut s);
        let saved = p.position();
        let expected = page(&p);

        // Fresh pager, resume at the saved position.
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let mut q = Pager::open(doc, 200, budget(6), Font::Body, &mut s);
        q.resume(&mut s, saved);
        assert_eq!(page(&q), expected, "resume lands on the saved page");
        // And back-navigation works after a resume.
        assert!(q.prev_page(&mut s));
        assert!(q.prev_page(&mut s));
        assert!(!q.prev_page(&mut s), "reached the first page");
    }

    /// Every page start of the `/b.txt` a `pager(..)` seeded, in reading order —
    /// the data a persisted page-map holds. Built the honest way, by paging
    /// forward to the end.
    fn all_starts(width: u32, rows: u32, storage: &mut MemStorage) -> Vec<Position> {
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let mut p = Pager::open(doc, width, budget(rows), Font::Body, storage);
        let mut starts = std::vec![p.position()];
        while p.next_page(storage) {
            starts.push(p.position());
        }
        starts
    }

    #[test]
    fn resume_from_starts_matches_plain_resume_and_back_works() {
        let body: String = (0..40)
            .map(|i| {
                std::format!("Paragraph {i} with enough words to fill several lines here.\n\n")
            })
            .collect();
        let (mut p, mut s) = pager(body.as_bytes(), 200, 6);
        p.next_page(&mut s);
        p.next_page(&mut s);
        p.next_page(&mut s);
        let saved = p.position();
        let expected = page(&p);

        let starts = all_starts(200, 6, &mut s);

        // A map-driven resume lands on exactly the page a plain resume would, and
        // its seeded back-stack steps back through every prior page to the first.
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let mut q = Pager::open(doc, 200, budget(6), Font::Body, &mut s);
        q.resume_from_starts(&mut s, saved, &starts);
        assert_eq!(page(&q), expected, "mapped resume lands on the saved page");
        assert!(q.prev_page(&mut s));
        assert!(q.prev_page(&mut s));
        assert!(q.prev_page(&mut s));
        assert!(!q.prev_page(&mut s), "stepped back to the first page");
    }

    #[test]
    fn resume_from_starts_on_the_first_page_leaves_no_history() {
        let (mut p, mut s) = pager(b"short book, one page", 500, 10);
        let starts = std::vec![Position::default()];
        p.resume_from_starts(&mut s, Position::default(), &starts);
        assert!(!p.prev_page(&mut s), "first page has nothing behind it");
    }

    #[test]
    fn resume_from_starts_seeks_when_target_is_off_the_map() {
        // A saved position can fall *between* the map's page starts (e.g. a
        // page break forced by the decode frontier before the book was fully
        // decoded). Trusting the map there desynced Prev; and the original
        // fallback — re-paginating the whole book — froze the open for minutes
        // on a large one. The resume now jumps straight to the place (`O(1)`)
        // and lets Prev rebuild history lazily, retracing onto real earlier
        // pages rather than off into the void.
        let body: String = (0..40)
            .map(|i| std::format!("Paragraph {i} with enough words to fill several lines.\n\n"))
            .collect();
        let (_p, mut s) = pager(body.as_bytes(), 200, 6);
        let starts = all_starts(200, 6, &mut s);
        assert!(starts.len() > 5, "need several pages for the test");
        // A byte past the 4th page start, not itself a page boundary.
        let anchor = starts[3];
        let off_map = Position {
            block: anchor.block,
            within: anchor.within + 2,
        };
        assert!(
            !starts.contains(&off_map),
            "the crafted target must be off the map"
        );

        let mut mapped = Pager::open(
            Box::new(TextDocument::new("/b.txt".to_string())),
            200,
            budget(6),
            Font::Body,
            &mut s,
        );
        mapped.resume_from_starts(&mut s, off_map, &starts);
        assert_eq!(
            mapped.position(),
            off_map,
            "an off-map place is landed on directly, not re-paginated to"
        );
        assert!(mapped.item_count() > 0, "the landed page has content");

        // Prev walks back onto a canonical earlier page — the previous
        // *distinct* one (the page at `anchor` overlaps the landed page in all
        // but two bytes, so history holds the page before it) — and Next
        // returns exactly to the place we left.
        let landed = page(&mapped);
        assert!(mapped.prev_page(&mut s), "Prev turns back");
        assert_eq!(
            mapped.position(),
            starts[2],
            "Prev lands on the previous distinct canonical page"
        );
        mapped.next_page(&mut s);
        assert_eq!(mapped.position(), off_map, "Next returns to the place");
        assert_eq!(page(&mapped), landed);
    }

    #[test]
    fn resume_from_starts_bounds_a_stale_offset() {
        let body: String = (0..200)
            .map(|i| std::format!("Paragraph {i} with enough words to fill several lines.\n\n"))
            .collect();
        let mut storage = CountingStorage::default();
        storage.inner.seed("/b.txt", body.as_bytes());

        let mut mapped = Pager::open(
            Box::new(TextDocument::new("/b.txt".to_string())),
            200,
            budget(6),
            Font::Body,
            &mut storage,
        );
        let mut starts = std::vec![mapped.position()];
        while mapped.next_page(&mut storage) {
            starts.push(mapped.position());
        }
        assert!(starts.len() > 20, "fixture must expose an expensive replay");

        let stale = Position {
            block: body.len() as u64 + 1_000,
            within: 0,
        };
        storage.take();
        mapped.resume_from_starts(&mut storage, stale, &starts);
        let reads = storage.take().ops;

        assert_eq!(mapped.position(), *starts.last().unwrap());
        assert!(mapped.item_count() > 0);
        assert!(reads <= 8, "stale restore performed {reads} storage reads");
    }

    #[test]
    fn a_refused_advance_keeps_the_pinned_forward_boundary() {
        // Prev pins the forward boundary to the page it came from. A Next that
        // is *refused* (require_complete and the candidate is the ragged
        // frontier / short last page) must keep that pin when it re-lays the
        // current page — recomputing the natural boundary instead silently
        // replaced the pin, and the next successful Next skipped the pinned
        // page.
        let body: String = (0..12)
            .map(|i| std::format!("Paragraph {i} with enough words to wrap lines.\n\n"))
            .collect();
        let (mut p, mut s) = pager(body.as_bytes(), 200, 6);
        // Walk to the last page (its layout has no `next`).
        while p.next_page(&mut s) {}
        assert!(p.at_end());
        let last = p.position();

        // Prev pins `next` to the last page; a require_complete advance onto
        // the (short) last page is refused — and must keep the pin.
        assert!(p.prev_page(&mut s));
        assert!(
            !p.advance_if_complete(&mut s, true),
            "short last page refused"
        );
        assert_eq!(
            p.next,
            Some(last),
            "the refusal must not clobber the pinned boundary"
        );
        // Once completeness is no longer required, Next lands exactly there.
        assert!(p.advance_if_complete(&mut s, false));
        assert_eq!(p.position(), last);
    }

    #[test]
    fn seek_lands_directly_and_prev_rebuilds_history() {
        let body: String = (0..40)
            .map(|i| std::format!("Paragraph {i} with enough words to fill several lines.\n\n"))
            .collect();
        let (_p, mut s) = pager(body.as_bytes(), 200, 6);
        let starts = all_starts(200, 6, &mut s);
        assert!(starts.len() > 5, "need several pages for the test");

        // Capture the true page contents by walking forward.
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let mut walk = Pager::open(doc, 200, budget(6), Font::Body, &mut s);
        let mut pages = std::vec![page(&walk)];
        while walk.next_page(&mut s) {
            pages.push(page(&walk));
        }

        // A fresh pager: seek straight to the 4th page with no history.
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let mut q = Pager::open(doc, 200, budget(6), Font::Body, &mut s);
        q.seek(&mut s, starts[3]);
        assert_eq!(page(&q), pages[3], "seek lands directly on the target page");

        // The first Prev rebuilds the history lazily; Prev then retraces every
        // earlier page back to the first.
        for expected in (0..3).rev() {
            assert!(q.prev_page(&mut s));
            assert_eq!(
                page(&q),
                pages[expected],
                "Prev retraces page {expected} after a seek"
            );
        }
        assert!(!q.prev_page(&mut s), "reached the first page");
    }

    /// A document of one of each non-paragraph block, so the packer's
    /// heading / image / rule arms are exercised (the plain-text and EPUB paths
    /// only ever produce paragraphs today).
    struct MixedDoc;

    impl Document for MixedDoc {
        fn block_at<'b>(
            &mut self,
            at: u64,
            _storage: &mut dyn Storage,
            buf: &'b mut [u8],
        ) -> Result<Option<super::super::Read<'b>>, super::super::DocError> {
            use super::super::{Block, ImageRef, Read, Text};
            let read = |block, next| {
                Some(Read {
                    block,
                    next,
                    page_break_before: None,
                    ends_paragraph: false, // no blank spacers, so kinds are adjacent
                })
            };
            Ok(match at {
                0 => {
                    let s = b"A Heading";
                    buf[..s.len()].copy_from_slice(s);
                    let text = core::str::from_utf8(&buf[..s.len()]).unwrap();
                    read(
                        Block::Heading {
                            level: 1,
                            text: Text::plain(text),
                        },
                        1,
                    )
                }
                1 => read(Block::Rule, 2),
                2 => read(
                    Block::Image(ImageRef {
                        id: crate::doc::ImageId::from_raw(7),
                        width: 100,
                        height: 60,
                    }),
                    3,
                ),
                3 => {
                    let s = b"body";
                    buf[..s.len()].copy_from_slice(s);
                    let text = core::str::from_utf8(&buf[..s.len()]).unwrap();
                    read(Block::Paragraph(Text::plain(text)), 4)
                }
                _ => None,
            })
        }
    }

    #[test]
    fn packs_headings_rules_and_images_with_their_own_kinds() {
        let mut storage = MemStorage::default();
        let mut p = Pager::open(
            Box::new(MixedDoc),
            400,
            budget(20),
            Font::Body,
            &mut storage,
        );
        p.resume(&mut storage, Position::default());

        let kinds: std::vec::Vec<&str> = (0..p.item_count())
            .map(|i| match p.item(i).unwrap() {
                PageItem::Line {
                    font: Font::Heading,
                    ..
                } => "heading",
                PageItem::Line {
                    font: Font::Body, ..
                } => "body",
                PageItem::Line { .. } => "line",
                PageItem::TableLine { .. } => "table",
                PageItem::Image(_) => "image",
                PageItem::Rule => "rule",
            })
            .collect();
        assert_eq!(kinds, ["heading", "rule", "image", "body"]);
        assert!(p.at_end(), "the whole mixed document fits one page");
    }

    /// A single zero-dimension image record — the tombstone a failed figure
    /// probe leaves in the cache (see the book builder's paced probes).
    struct TombstoneDoc;

    impl Document for TombstoneDoc {
        fn block_at<'b>(
            &mut self,
            at: u64,
            _storage: &mut dyn Storage,
            _buf: &'b mut [u8],
        ) -> Result<Option<super::super::Read<'b>>, super::super::DocError> {
            use super::super::{Block, ImageRef, Read};
            Ok((at == 0).then_some(Read {
                block: Block::Image(ImageRef {
                    id: crate::doc::ImageId::NONE,
                    width: 0,
                    height: 0,
                }),
                next: 1,
                page_break_before: None,
                ends_paragraph: false,
            }))
        }
    }

    #[test]
    fn a_zero_dim_image_tombstone_lays_out_as_nothing() {
        let mut storage = MemStorage::default();
        let p = Pager::open(
            Box::new(TombstoneDoc),
            400,
            budget(20),
            Font::Body,
            &mut storage,
        );
        assert_eq!(
            p.item_count(),
            0,
            "a tombstone must not count as page content"
        );
        assert!(p.at_end());
    }

    /// A pager over a single styled paragraph, built straight from a cache record
    /// so the style marks flow through the real decode + placement path.
    fn styled_pager(text: &str, marks: &[StyleMark], width: u32, rows: u32) -> (Pager, MemStorage) {
        use crate::doc::structured::{write_paragraph, StructuredDocument};
        let mut records = std::vec::Vec::new();
        write_paragraph(&mut records, text, marks, &[], false).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/b.fbk", &records);
        let doc = Box::new(StructuredDocument::new("/b.fbk".to_string()));
        let pager = Pager::open(doc, width, budget(rows), Font::Body, &mut storage);
        (pager, storage)
    }

    /// A pager over a single paragraph carrying inline images, built straight
    /// from a cache record so the whole decode + placement path runs.
    fn inline_pager(
        text: &str,
        images: &[crate::doc::InlineImage],
        width: u32,
        rows: u32,
    ) -> (Pager, MemStorage) {
        use crate::doc::structured::{write_paragraph, StructuredDocument};
        let mut records = std::vec::Vec::new();
        write_paragraph(&mut records, text, &[], images, false).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/b.fbk", &records);
        let doc = Box::new(StructuredDocument::new("/b.fbk".to_string()));
        let pager = Pager::open(doc, width, budget(rows), Font::Body, &mut storage);
        (pager, storage)
    }

    #[test]
    fn long_structured_ascii_matches_reference_pages_and_positions() {
        let text: String = (0..48)
            .map(|i| {
                std::format!(
                    "line {i:02}: alpha beta gamma delta epsilon zeta eta theta iota kappa\n"
                )
            })
            .collect();
        assert!(text.len() <= crate::doc::structured::MAX_BLOCK_TEXT);
        let width = 180;
        let rows = 7;
        let expected = reference_text_pages(&text, width, rows);
        let (pager, mut storage) = styled_pager(&text, &[], width, rows);

        assert_eq!(text_pages(pager, &mut storage), expected);
    }

    #[test]
    fn long_multibyte_run_seams_match_reference_pages_and_positions() {
        let text = "東京🙂café東京🙂naïve\n".repeat(96);
        assert!(text.len() <= crate::doc::structured::MAX_BLOCK_TEXT);
        let seam = text.find('東').unwrap();
        let marks = [
            StyleMark {
                at: seam as u32,
                style: InlineStyle::BOLD,
            },
            StyleMark {
                at: (seam + '東'.len_utf8()) as u32,
                style: InlineStyle::PLAIN,
            },
        ];
        let width = 120;
        let rows = 7;
        let expected = reference_text_pages(&text, width, rows);
        let (pager, mut storage) = styled_pager(&text, &marks, width, rows);
        let actual = text_pages(pager, &mut storage);

        assert!(actual
            .iter()
            .all(|(within, _)| text.is_char_boundary(*within as usize)));
        assert_eq!(actual, expected);
    }

    #[test]
    fn malformed_structured_tail_keeps_the_valid_prefix_and_recovers() {
        use crate::doc::structured::{write_paragraph, StructuredDocument};

        let mut records = std::vec::Vec::new();
        write_paragraph(&mut records, "valid prefix", &[], &[], false).unwrap();
        let tail = records.len();
        let recovered = "recovered café tail";
        write_paragraph(&mut records, recovered, &[], &[], false).unwrap();
        let mut corrupt = records.clone();
        let continuation = recovered.find('é').unwrap() + 1;
        // kind + flags + run count + style + run byte length.
        const PLAIN_TEXT_OFFSET: usize = 2 + 1 + 1 + 2;
        corrupt[tail + PLAIN_TEXT_OFFSET + continuation] = 0xFF;

        let mut storage = MemStorage::default();
        storage.seed("/b.fbk", &corrupt);
        let doc = Box::new(StructuredDocument::new("/b.fbk".to_string()));
        let mut pager = Pager::open(doc, 100_000, budget(10), Font::Body, &mut storage);
        assert_eq!(page(&pager), "valid prefix");
        assert!(pager.at_end(), "the malformed record is an unreadable tail");

        storage.seed("/b.fbk", &records);
        assert!(pager.refresh_tail(&mut storage));
        assert_eq!(page(&pager), "valid prefix\n\nrecovered café tail");
    }

    #[test]
    fn narrow_table_headers_never_overflow_their_cells() {
        use crate::doc::structured::{write_table_end, write_table_row, StructuredDocument};
        use crate::doc::TableCell;
        use crate::typography::{text_width_styled, Slant, Weight};

        let labels = [
            "Management DTE",
            "Probability of Profit",
            "Average P/L",
            "Daily P/L",
            "Standard Deviation",
            "Conditional Value at Risk",
        ];
        let cells: heapless::Vec<TableCell<'_>, MAX_TABLE_COLUMNS> = labels
            .iter()
            .map(|text| TableCell {
                text,
                colspan: 1,
                header: true,
            })
            .collect();
        let mut records = std::vec::Vec::new();
        write_table_row(&mut records, 6, &[12; MAX_TABLE_COLUMNS], &cells).unwrap();
        write_table_end(&mut records).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/table.fbk", &records);
        let doc = Box::new(StructuredDocument::new("/table.fbk".to_string()));
        let pager = Pager::open(doc, 240, budget(20), Font::Body, &mut storage);

        let mut lines = 0;
        for index in 0..pager.item_count() {
            let Some(PageItem::TableLine { cells, font, .. }) = pager.item(index) else {
                continue;
            };
            lines += 1;
            for cell in cells {
                assert!(
                    text_width_styled(font, Weight::Bold, Slant::Regular, cell.text)
                        <= cell.width as u32 - 2 * TABLE_CELL_PADDING,
                    "{:?} overflows its {}px cell",
                    cell.text,
                    cell.width
                );
            }
        }
        assert!(lines > 1, "narrow headers must wrap");
    }

    fn table_page(pager: &Pager) -> String {
        let mut text = String::new();
        for index in 0..pager.item_count() {
            if let Some(PageItem::TableLine { cells, .. }) = pager.item(index) {
                for cell in cells {
                    text.push_str(cell.text);
                }
            }
        }
        text
    }

    fn table_lines(pager: &Pager) -> std::vec::Vec<std::vec::Vec<(String, u16, u16, bool)>> {
        (0..pager.item_count())
            .filter_map(|index| match pager.item(index) {
                Some(PageItem::TableLine { cells, .. }) => Some(
                    cells
                        .iter()
                        .map(|cell| (cell.text.to_string(), cell.x, cell.width, cell.header))
                        .collect(),
                ),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn long_multibyte_table_row_resume_matches_unskipped_layout() {
        use crate::doc::structured::{write_table_row, StructuredDocument};
        use crate::doc::TableCell;

        let left = "café\talpha 東京🙂 beta\rgamma delta ".repeat(6);
        let right = "naïve résumé 東京🙂 epsilon zeta eta theta ".repeat(6);
        let cells = [
            TableCell {
                text: &left,
                colspan: 1,
                header: false,
            },
            TableCell {
                text: &right,
                colspan: 1,
                header: true,
            },
        ];
        let mut records = std::vec::Vec::new();
        let mut widths = [0; MAX_TABLE_COLUMNS];
        widths[..2].copy_from_slice(&[8, 7]);
        write_table_row(&mut records, 2, &widths, &cells).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/table.fbk", &records);

        let doc = Box::new(StructuredDocument::new("/table.fbk".to_string()));
        let whole = Pager::open(doc, 240, 100_000, Font::Body, &mut storage);
        let expected = table_lines(&whole);
        assert!(whole.at_end());
        assert!(expected.len() > 10, "fixture must wrap many visual lines");
        assert!(
            expected.len() < MAX_ITEMS,
            "fixture must fit one reference page"
        );
        assert!(expected.iter().flatten().all(|cell| {
            let text = cell.0.as_str();
            !text.contains(['\t', '\r']) && core::str::from_utf8(text.as_bytes()).is_ok()
        }));

        let doc = Box::new(StructuredDocument::new("/table.fbk".to_string()));
        let mut paged = Pager::open(doc, 240, budget(1), Font::Body, &mut storage);
        for (line, expected_line) in expected.iter().enumerate() {
            assert_eq!(
                paged.position(),
                Position {
                    block: 0,
                    within: line as u32
                }
            );
            assert_eq!(
                table_lines(&paged).as_slice(),
                core::slice::from_ref(expected_line)
            );
            assert_eq!(paged.next_page(&mut storage), line + 1 < expected.len());
        }

        let doc = Box::new(StructuredDocument::new("/table.fbk".to_string()));
        let mut resumed = Pager::open(doc, 240, budget(1), Font::Body, &mut storage);
        for (line, expected_line) in expected.iter().enumerate() {
            let target = Position {
                block: 0,
                within: line as u32,
            };
            resumed.seek(&mut storage, target);
            assert_eq!(resumed.position(), target);
            assert_eq!(
                table_lines(&resumed).as_slice(),
                core::slice::from_ref(expected_line)
            );
        }
    }

    #[test]
    fn malformed_multibyte_table_cell_stays_an_unreadable_tail() {
        use crate::doc::structured::{write_paragraph, write_table_row, StructuredDocument};
        use crate::doc::TableCell;

        let mut records = std::vec::Vec::new();
        write_paragraph(&mut records, "valid prefix", &[], &[], false).unwrap();
        let tail = records.len();
        let text = "recovered café cell";
        let cells = [TableCell {
            text,
            colspan: 1,
            header: false,
        }];
        write_table_row(&mut records, 1, &[40; MAX_TABLE_COLUMNS], &cells).unwrap();
        let mut corrupt = records.clone();
        let continuation = text.find('é').unwrap() + 1;
        // kind + flags + column count/widths + cell count + flags/colspan/length.
        const CELL_TEXT_OFFSET: usize = 2 + 1 + 2 + 1 + 1 + 1 + 2;
        corrupt[tail + CELL_TEXT_OFFSET + continuation] = 0xFF;

        let mut storage = MemStorage::default();
        storage.seed("/table.fbk", &corrupt);
        let doc = Box::new(StructuredDocument::new("/table.fbk".to_string()));
        let mut pager = Pager::open(doc, 240, budget(10), Font::Body, &mut storage);
        assert_eq!(pager.item_count(), 1);
        assert_eq!(pager.line(0), Some("valid prefix"));
        assert!(pager.at_end());

        storage.seed("/table.fbk", &records);
        assert!(pager.refresh_tail(&mut storage));
        let visible: String = table_lines(&pager)
            .iter()
            .flatten()
            .map(|cell| cell.0.as_str())
            .collect();
        assert_eq!(
            visible.split_whitespace().collect::<String>(),
            text.split_whitespace().collect::<String>()
        );
    }

    #[test]
    fn valid_table_line_resume_still_starts_at_the_next_visual_line() {
        use crate::doc::structured::{write_table_row, StructuredDocument};
        use crate::doc::TableCell;

        let cells = [TableCell {
            text: "alpha beta gamma delta epsilon",
            colspan: 1,
            header: false,
        }];
        let mut records = std::vec::Vec::new();
        write_table_row(&mut records, 1, &[4; MAX_TABLE_COLUMNS], &cells).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/table.fbk", &records);
        let doc = Box::new(StructuredDocument::new("/table.fbk".to_string()));
        let mut pager = Pager::open(doc, 90, budget(1), Font::Body, &mut storage);

        let first = table_page(&pager);
        let resume = pager.next.expect("the row wraps onto another page");
        assert_eq!(resume.within, 1, "table positions count visual lines");
        pager.seek(&mut storage, resume);
        let second = table_page(&pager);

        assert!(!first.is_empty());
        assert!(!second.is_empty());
        assert_ne!(second, first, "the resumed row must not repeat line zero");
        assert_eq!(pager.position(), resume);
    }

    #[test]
    fn hostile_persisted_table_line_is_bounded_by_the_rows_text() {
        use crate::doc::structured::{write_paragraph, write_table_row, StructuredDocument};
        use crate::doc::TableCell;
        use crate::state_paths::PROGRESS_PATH;

        let cells = [TableCell {
            text: "short row",
            colspan: 1,
            header: false,
        }];
        let mut records = std::vec::Vec::new();
        write_table_row(&mut records, 1, &[8; MAX_TABLE_COLUMNS], &cells).unwrap();
        write_paragraph(&mut records, "after table", &[], &[], false).unwrap();
        let progress = std::format!("0.{}@{} /table.fbk\n", u32::MAX, crate::book::CACHE_FORMAT);
        let mut storage = MemStorage::default();
        storage.seed("/table.fbk", &records);
        storage.seed(PROGRESS_PATH, progress.as_bytes());
        let target = crate::progress::Progress::load(&mut storage)
            .expect("progress loads")
            .position_for("/table.fbk")
            .expect("hostile position parses");
        let doc = Box::new(StructuredDocument::new("/table.fbk".to_string()));
        let mut pager = Pager::open(doc, 120, budget(2), Font::Body, &mut storage);

        pager.seek(&mut storage, target);

        assert_eq!(page(&pager).replace('\n', " "), "after table");
    }

    #[test]
    fn persisted_text_byte_resume_is_unchanged() {
        use crate::doc::structured::{write_paragraph, StructuredDocument};

        let mut records = std::vec::Vec::new();
        write_paragraph(
            &mut records,
            "alpha beta gamma delta epsilon",
            &[],
            &[],
            false,
        )
        .unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/text.fbk", &records);
        let doc = Box::new(StructuredDocument::new("/text.fbk".to_string()));
        let mut pager = Pager::open(doc, 90, budget(1), Font::Body, &mut storage);
        let resume = pager.next.expect("paragraph wraps");
        assert!(resume.within > 0, "text positions remain byte offsets");
        assert!(pager.next_page(&mut storage));
        let expected = page(&pager);
        let mut progress = crate::progress::Progress::default();
        progress.set("/text.fbk", resume);
        progress.save(&mut storage).unwrap();
        let saved = crate::progress::Progress::load(&mut storage)
            .expect("progress loads")
            .position_for("/text.fbk")
            .unwrap();

        pager.seek(&mut storage, saved);

        assert_eq!(page(&pager), expected);
        assert_eq!(pager.position(), resume);
    }

    #[test]
    fn pre_wraps_in_mono_and_resumes_at_the_exact_byte() {
        use crate::doc::structured::{write_pre, StructuredDocument};

        let mut records = std::vec::Vec::new();
        write_pre(&mut records, "    0123456789\n  tail", &[], &[], false).unwrap();
        let mut storage = MemStorage::default();
        storage.seed("/pre.fbk", &records);
        let doc = Box::new(StructuredDocument::new("/pre.fbk".to_string()));
        let mut pager = Pager::open(
            doc,
            60,
            Font::ReadingCode.line_advance(),
            Font::Body,
            &mut storage,
        );

        assert!(matches!(
            pager.item(0),
            Some(PageItem::Line {
                text: "    01",
                font: Font::ReadingCode,
                ..
            })
        ));
        let resume = pager.next.expect("the pre wraps");
        assert_eq!(
            resume.within, 6,
            "the next page starts after six source bytes"
        );
        assert!(pager.next_page(&mut storage));
        let expected = page(&pager);

        pager.seek(&mut storage, resume);

        assert_eq!(page(&pager), expected);
        assert_eq!(pager.position(), resume);
        assert_eq!(pager.line(0), Some("234567"));
    }

    #[test]
    fn failed_reflow_after_a_later_read_keeps_the_current_page() {
        let (mut pager, mut storage) = pager(b"alpha page\n\nbravo page\n\ncharlie page", 480, 10);
        let before_page = page(&pager);
        let before_position = pager.position;
        let before_next = pager.next;
        let before_geometry = (pager.content_width, pager.page_height, pager.body_font);

        storage.fail_read_at_after = Some(1);
        assert!(
            !pager.reflow(&mut storage, 320, budget(10), Font::Body, before_position),
            "the second block read fails"
        );
        assert_eq!(page(&pager), before_page);
        assert_eq!(pager.position, before_position);
        assert_eq!(pager.next, before_next);
        assert_eq!(
            (pager.content_width, pager.page_height, pager.body_font),
            before_geometry
        );
        assert!(!pager.errored(), "the old readable page remains healthy");

        assert!(
            pager.reflow(&mut storage, 320, budget(10), Font::Body, before_position),
            "Retry succeeds after storage recovers"
        );
    }

    #[test]
    fn truncated_decoded_tail_cannot_commit_a_short_reflow() {
        use crate::doc::structured::{write_paragraph, SectionedDocument};

        let mut records = std::vec::Vec::new();
        write_paragraph(&mut records, "first record", &[], &[], false).unwrap();
        let first_len = records.len();
        write_paragraph(&mut records, "second record", &[], &[], false).unwrap();
        let mut storage = MemStorage::default();
        storage.seed(
            "/cache.don",
            std::format!("{} 1 1", crate::book::CACHE_FORMAT).as_bytes(),
        );
        storage.seed("/cache/0.fbk", &records);
        let doc = Box::new(SectionedDocument::new(
            "/cache".to_string(),
            "/cache.don".to_string(),
            &mut storage,
        ));
        let mut pager = Pager::open(doc, 480, budget(10), Font::Body, &mut storage);
        let before = page(&pager);
        assert!(before.contains("second record"));

        storage.seed("/cache/0.fbk", &records[..first_len]);
        assert!(
            !pager.reflow(&mut storage, 320, budget(10), Font::Body, pager.position()),
            "a decoded section shortened after its first record is not a complete layout"
        );
        assert_eq!(page(&pager), before);
        assert!(!pager.errored(), "the retained page remains readable");
    }

    #[test]
    fn reflow_does_not_allocate_a_second_full_page_buffer() {
        let (mut pager, mut storage) = pager(b"one\n\ntwo\n\nthree", 480, 10);
        let layout = std::alloc::Layout::array::<u8>(PAGE_TEXT_CAP).unwrap();

        let (reflowed, refused) = crate::book::with_refused_layout(layout, || {
            pager.reflow(&mut storage, 320, budget(10), Font::Body, pager.position())
        });

        assert!(reflowed);
        assert!(
            !refused,
            "reflow snapshots live bytes instead of reserving another 16 KiB page"
        );
    }

    #[test]
    fn a_refused_item_buffer_never_grows_during_refresh() {
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", b"one");
        let layout = std::alloc::Layout::array::<Placed>(MAX_ITEMS).unwrap();
        let (mut pager, refused) = crate::book::with_refused_layout(layout, || {
            Pager::open(
                Box::new(TextDocument::new("/b.txt".to_string())),
                200,
                200,
                Font::Body,
                &mut storage,
            )
        });
        assert!(refused);
        assert!(pager.errored());
        assert!(!pager.refresh_tail(&mut storage));
        assert!(pager.errored());
    }

    fn inline_image(at: u32, width: u16, height: u16) -> crate::doc::InlineImage {
        crate::doc::InlineImage {
            at,
            image: ImageRef {
                id: crate::doc::ImageId::from_raw(1),
                width,
                height,
            },
        }
    }

    /// The item kinds of the current page ("line"/"spacer"/"image"/"rule").
    fn item_kinds(p: &Pager) -> std::vec::Vec<&'static str> {
        (0..p.item_count())
            .map(|i| match p.item(i).unwrap() {
                PageItem::Line { text: "", .. } => "spacer",
                PageItem::Line { .. } => "line",
                PageItem::TableLine { .. } => "table",
                PageItem::Image(_) => "image",
                PageItem::Rule => "rule",
            })
            .collect()
    }

    /// The fragments of line `index` as `"text:<s>"` / `"image"` strings.
    fn fragment_kinds(p: &Pager, index: usize) -> std::vec::Vec<String> {
        p.line_fragments(index)
            .iter()
            .map(|f| match f {
                crate::doc::paginate::LineFragment::Text(span) => {
                    std::format!("text:{}", span.text)
                }
                crate::doc::paginate::LineFragment::Image(_) => "image".to_string(),
            })
            .collect()
    }

    #[test]
    fn a_small_inline_image_flows_within_the_line() {
        // A line-sized image on a multibyte boundary flows in the line, not on
        // its own row — one line item whose fragments interleave text and image.
        let images = [inline_image("é".len() as u32, 40, 30)];
        let (p, _) = inline_pager("é\u{FFFC}東京", &images, 100_000, 20);
        assert_eq!(
            item_kinds(&p),
            ["line"],
            "one continuous line, image within"
        );
        assert_eq!(fragment_kinds(&p, 0), ["text:é", "image", "text:東京"]);
        assert!(p.at_end());
    }

    #[test]
    fn an_oversized_inline_image_takes_its_own_row() {
        // Taller than three text lines (28 * 3): demoted to its own row, with the
        // prose flowing continuously above and below it (no blank spacer).
        let images = [inline_image(1, 40, 200)];
        let (p, _) = inline_pager("a\u{FFFC}b", &images, 100_000, 20);
        assert_eq!(item_kinds(&p), ["line", "image", "line"]);
        assert_eq!(p.line(0), Some("a"));
        assert_eq!(p.line(2), Some("b"));
        assert!(p.at_end());
    }

    #[test]
    fn a_page_break_at_an_own_row_image_resumes_on_the_image() {
        // A budget holding one component with an own-row (oversized) image: the
        // page breaks right at the sentinel, the next page resumes on the image,
        // and the trailing text follows on a third — nothing lost across breaks.
        let images = [inline_image(1, 40, 200)];
        let (mut p, mut storage) = inline_pager("a\u{FFFC}b", &images, 100_000, 1);
        assert_eq!(p.position().within, 0);
        assert_eq!(item_kinds(&p), ["line"]);
        assert_eq!(p.line(0), Some("a"));
        assert!(!p.at_end(), "the image does not fit this page");

        assert!(p.next_page(&mut storage));
        assert_eq!(p.position().within, 1);
        assert_eq!(item_kinds(&p), ["image"], "resumes on the image row");

        assert!(p.next_page(&mut storage));
        assert_eq!(p.position().within, 4);
        assert_eq!(item_kinds(&p), ["line"]);
        assert_eq!(p.line(0), Some("b"));
        assert!(p.at_end());

        // The whole block is recoverable backwards too (Position round-trips).
        assert!(p.prev_page(&mut storage));
        assert_eq!(p.position().within, 1);
        assert_eq!(item_kinds(&p), ["image"]);
        assert!(p.prev_page(&mut storage));
        assert_eq!(p.position().within, 0);
        assert_eq!(p.line(0), Some("a"));
    }

    /// The `(text, style)` spans of display line `index`.
    fn spans_of(p: &Pager, index: usize) -> std::vec::Vec<(String, InlineStyle)> {
        p.line_spans(index)
            .iter()
            .map(|s| (s.text.to_string(), s.style))
            .collect()
    }

    #[test]
    fn line_spans_split_a_line_at_its_style_boundaries() {
        // "aaa " plain, "bbb" bold, " ccc" plain — one wide line.
        let marks = [
            StyleMark {
                at: 0,
                style: InlineStyle::PLAIN,
            },
            StyleMark {
                at: 4,
                style: InlineStyle::BOLD,
            },
            StyleMark {
                at: 7,
                style: InlineStyle::PLAIN,
            },
        ];
        let (p, _) = styled_pager("aaa bbb ccc", &marks, 100_000, 10);
        assert_eq!(
            spans_of(&p, 0),
            std::vec![
                ("aaa ".to_string(), InlineStyle::PLAIN),
                ("bbb".to_string(), InlineStyle::BOLD),
                (" ccc".to_string(), InlineStyle::PLAIN),
            ]
        );
    }

    #[test]
    fn line_spans_clip_a_run_that_straddles_a_wrap() {
        // Narrow enough to wrap "aaa bbb ccc" after "bbb"; the bold run ends on
        // the first line and the plain tail opens the second.
        let marks = [
            StyleMark {
                at: 0,
                style: InlineStyle::PLAIN,
            },
            StyleMark {
                at: 4,
                style: InlineStyle::BOLD,
            },
            StyleMark {
                at: 7,
                style: InlineStyle::PLAIN,
            },
        ];
        let (p, _) = styled_pager("aaa bbb ccc", &marks, 120, 10);
        assert!(p.item_count() >= 2, "must wrap onto a second line");
        assert_eq!(
            spans_of(&p, 0),
            std::vec![
                ("aaa ".to_string(), InlineStyle::PLAIN),
                ("bbb".to_string(), InlineStyle::BOLD),
            ]
        );
        assert_eq!(
            spans_of(&p, 1),
            std::vec![("ccc".to_string(), InlineStyle::PLAIN)]
        );
    }

    #[test]
    fn line_spans_of_a_plain_line_is_one_plain_span() {
        let (p, _) = pager(b"hello world", 100_000, 10);
        assert_eq!(
            spans_of(&p, 0),
            std::vec![("hello world".to_string(), InlineStyle::PLAIN)]
        );
    }

    #[test]
    fn line_spans_of_a_blank_spacer_is_empty() {
        let (p, _) = pager(b"one\n\ntwo", 100_000, 10);
        // Item 1 is the blank spacer between the two paragraphs.
        assert_eq!(p.line(1), Some(""), "the middle item is the spacer");
        assert!(p.line_spans(1).is_empty());
    }
}
