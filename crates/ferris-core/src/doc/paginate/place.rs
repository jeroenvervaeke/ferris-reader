//! The packing pass: fit one block (or spacer) onto a page against the height
//! budget. Each `place_*` helper reports [`Placement::Placed`] when the whole
//! block fit and [`Placement::Full`] with the resume position when the page is
//! out of budget. The streaming loop that calls these lives in the parent
//! [`super`] module.

use alloc::vec::Vec;

use crate::doc::{Block, ImageRef, InlineStyle, Position};
use crate::typography::{text_width, Font, Weight};

use super::{Items, Placed, Placement, StyleMark};

/// Height of a horizontal-rule component, in pixels.
const RULE_HEIGHT: u32 = 12;

/// The running height cursor for one page: how much vertical space is used and
/// how much the budget allows. The first component on a page always fits (so an
/// oversized image or an over-tall line can never stall paging).
pub struct Packer {
    y: u32,
    budget: u32,
}

impl Packer {
    /// A fresh page cursor with `budget` pixels of vertical space.
    pub fn new(budget: u32) -> Self {
        Self { y: 0, budget }
    }

    /// Whether a component of height `h` fits the remaining budget. The first
    /// component (`y == 0`) always fits, guaranteeing forward progress.
    fn fits(&self, h: u32) -> bool {
        self.y == 0 || self.y + h <= self.budget
    }

    fn advance(&mut self, h: u32) {
        self.y += h;
    }
}

/// Place the blank spacer that separates a block from the previous paragraph.
/// `Full` (the page ends before this block) if it does not fit; the spacer is a
/// zero-length [`Placed::Line`] at the current page-buffer end.
pub fn place_spacer(
    pack: &mut Packer,
    items: &mut Items,
    page_len: u32,
    at: u64,
    within: usize,
) -> Placement {
    let adv = Font::Body.line_advance();
    if !pack.fits(adv) {
        return Placement::Full(Position {
            block: at,
            within: within as u32,
        });
    }
    let _ = items.push(Placed::Line {
        start: page_len,
        len: 0,
        font: Font::Body,
    });
    pack.advance(adv);
    Placement::Placed
}

/// Copy a text block's runs into `page` (normalising tabs / stray CRs to spaces,
/// byte-for-byte so offsets — and thus `within` — are preserved) and wrap it
/// from `within` into budget-limited display lines. Each run's inline style is
/// recorded into `marks` at its page offset so a wrapped line can later be split
/// back into styled spans (see [`super::Pager::line_spans`]) without copying its
/// text. `Full` at the first line that would overflow (the next page resumes
/// mid-block at that byte offset).
///
/// ponytail: line wrapping measures at [`Weight::Regular`]; a bold run is a few
/// percent wider, so a heavily-emphasised line can overhang the content width by
/// a handful of pixels (into the page margin, never off-screen). Measure per span
/// if that ever reads wrong on glass.
pub fn place_text(
    pack: &mut Packer,
    page: &mut Vec<u8>,
    items: &mut Items,
    marks: &mut Vec<StyleMark>,
    block: &Block<'_>,
    content_width: u32,
    from: Position,
) -> Placement {
    let within = from.within as usize;
    let font = block_font(block);
    let base = page.len();
    if let Some(text) = block.text() {
        for run in &text.runs {
            push_mark(marks, page.len() as u32, run.style);
            for &b in run.text.as_bytes() {
                page.push(if b == b'\t' || b == b'\r' { b' ' } else { b });
            }
        }
    }
    let block_len = page.len() - base;
    // `page` is filtered UTF-8 and `within` is a line boundary, so this is valid.
    let tail = core::str::from_utf8(&page[base + within..]).unwrap_or("");

    let adv = font.line_advance();
    let mut pos = 0;
    while pos < tail.len() {
        if !pack.fits(adv) || items.is_full() {
            return Placement::Full(Position {
                block: from.block,
                within: (within + pos) as u32,
            });
        }
        let (visible, consumed) = measure_line(&tail[pos..], content_width, font);
        let _ = items.push(Placed::Line {
            start: (base + within + pos) as u32,
            len: visible as u32,
            font,
        });
        pack.advance(adv);
        pos += consumed;
    }
    debug_assert_eq!(within + pos, block_len, "whole block consumed");
    Placement::Placed
}

/// Place a whole image, laid out scaled-to-width. `Full` if it does not fit
/// (the next page starts at this block).
pub fn place_image(
    pack: &mut Packer,
    items: &mut Items,
    image: ImageRef,
    content_width: u32,
    at: u64,
) -> Placement {
    let h =
        crate::layout::scaled_image_height(image.width as u32, image.height as u32, content_width);
    if !pack.fits(h) {
        return Placement::Full(Position {
            block: at,
            within: 0,
        });
    }
    let _ = items.push(Placed::Image(image));
    pack.advance(h);
    Placement::Placed
}

/// Place a horizontal rule. `Full` if it does not fit (the next page starts at
/// this block).
pub fn place_rule(pack: &mut Packer, items: &mut Items, at: u64) -> Placement {
    if !pack.fits(RULE_HEIGHT) {
        return Placement::Full(Position {
            block: at,
            within: 0,
        });
    }
    let _ = items.push(Placed::Rule);
    pack.advance(RULE_HEIGHT);
    Placement::Placed
}

/// Record a style boundary at page offset `at`, coalescing: no boundary is added
/// when the style is unchanged, so the mark list stays a minimal run description
/// over the page buffer.
fn push_mark(marks: &mut Vec<StyleMark>, at: u32, style: InlineStyle) {
    if marks.last().map(|m| m.style) == Some(style) {
        return;
    }
    marks.push(StyleMark { at, style });
}

/// The role font a block lays out in.
fn block_font(block: &Block<'_>) -> Font {
    match block {
        Block::Heading { .. } => Font::Heading,
        // Paragraph, list item and quote read as body text for now; distinct
        // list/quote treatment (markers, indent) is a later stage.
        _ => Font::Body,
    }
}

/// Take one display line off the front of `s`: characters up to `max_width`
/// pixels in `font`, broken at the last space where possible, else hard-broken
/// inside an over-long word. A `\n` ends the line and is consumed. Returns the
/// line's visible byte length and the bytes of `s` consumed (including any
/// trailing break character). `s` is tab/CR-free.
fn measure_line(s: &str, max_width: u32, font: Font) -> (usize, usize) {
    // Last soft break: (visible bytes to keep, bytes to consume through the space).
    let mut soft: Option<(usize, usize)> = None;

    for (i, ch) in s.char_indices() {
        if ch == '\n' {
            return (i, i + 1);
        }
        let end = i + ch.len_utf8();
        if i > 0 && text_width(font, Weight::Regular, &s[..end]) > max_width {
            // `ch` overflows the line; break before it.
            return soft.unwrap_or((i, i));
        }
        if ch == ' ' {
            soft = Some((i, end));
        }
    }
    (s.len(), s.len())
}
