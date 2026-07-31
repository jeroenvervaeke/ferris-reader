//! The packing pass: fit one block (or spacer) onto a page against the height
//! budget. Each `place_*` helper reports [`Placement::Placed`] when the whole
//! block fit and [`Placement::Full`] with the resume position when the page is
//! out of budget. The streaming loop that calls these lives in the parent
//! [`super`] module.

use alloc::vec::Vec;

use crate::doc::{
    Block, ImageRef, InlineImage, InlineStyle, Position, MAX_INLINE_IMAGES, OBJECT_REPLACEMENT,
};
use crate::typography::{char_width, Align, Font, Slant, Weight};

use super::{
    items_full, ImageAnchor, Items, Placed, PlacedInset, Placement, StyleMark, PAGE_MARKS_CAP,
};

/// Height of a horizontal-rule component, in pixels.
const RULE_HEIGHT: u32 = 12;

/// How a page is measured: the width text wraps at and the reading body face it
/// lays out in (headings derive from the body via [`Font::reading_heading`]).
/// Fixed for a whole layout pass, so the `place_*` helpers share one value.
#[derive(Clone, Copy)]
pub struct Metrics {
    pub content_width: u32,
    pub body: Font,
}

/// Block-local memo of bitmap-font advances. Repeated prose has a tiny working
/// set, so a direct-mapped table avoids rebuilding the u8g2 renderer and walking
/// its glyph index for every occurrence without retaining memory in the pager.
pub(super) struct AdvanceCache {
    slots: [u32; 64],
    face: Option<(Font, Weight, Slant)>,
}

impl AdvanceCache {
    const OCCUPIED: u32 = 1 << 31;
    const ADVANCE_MASK: u32 = 0x7f;

    pub(super) const fn new() -> Self {
        Self {
            slots: [0; 64],
            face: None,
        }
    }

    #[inline]
    pub(super) fn width(&mut self, font: Font, weight: Weight, slant: Slant, ch: char) -> u32 {
        // Both monospace roles have a fixed 10px advance. They need no lookup
        // and must not evict the surrounding prose face when inline code ends.
        if matches!(font, Font::Mono | Font::ReadingCode) {
            return 10;
        }
        let face = (font, weight, slant);
        if self.face != Some(face) {
            self.slots.fill(0);
            self.face = Some(face);
        }

        let codepoint = ch as u32;
        let index = Self::index(codepoint);
        let Some(slot) = self.slots.get_mut(index) else {
            return char_width(font, weight, slant, ch);
        };
        let packed = *slot;
        if packed & Self::OCCUPIED != 0 && (packed >> 7) & 0x1f_ffff == codepoint {
            return packed & Self::ADVANCE_MASK;
        }

        let advance = char_width(font, weight, slant, ch);
        if advance <= Self::ADVANCE_MASK {
            *slot = Self::OCCUPIED | (codepoint << 7) | advance;
        }
        advance
    }

    #[inline]
    const fn index(codepoint: u32) -> usize {
        ((codepoint ^ (codepoint >> 6) ^ (codepoint >> 12) ^ (codepoint >> 18)) & 63) as usize
    }
}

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
    pub(super) fn fits(&self, h: u32) -> bool {
        self.y == 0 || self.y + h <= self.budget
    }

    pub(super) fn advance(&mut self, h: u32) {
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
    metrics: Metrics,
    at: u64,
    within: usize,
) -> Placement {
    let adv = metrics.body.line_advance();
    if !pack.fits(adv) {
        return Placement::Full(Position {
            block: at,
            within: within as u32,
        });
    }
    items.push(Placed::Line {
        start: page_len,
        len: 0,
        font: metrics.body,
        align: Align::Left,
        inset: PlacedInset::plain(0),
        marker: None,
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
#[allow(clippy::too_many_arguments)]
pub fn place_text(
    pack: &mut Packer,
    page: &mut Vec<u8>,
    items: &mut Items,
    marks: &mut Vec<StyleMark>,
    image_anchors: &mut Vec<ImageAnchor>,
    block: &Block<'_>,
    metrics: Metrics,
    from: Position,
) -> Placement {
    let within = from.within as usize;
    let font = block_font(block, metrics.body);
    let preformatted = matches!(block, Block::Pre(_));
    let mut has_code = false;
    let base = page.len();
    let (inset, marker) = block_layout(block, font, metrics.content_width);
    let cw = metrics
        .content_width
        .saturating_sub(u32::from(inset.pixels()))
        .max(1);
    let adv = font.line_advance();
    let mut advances = AdvanceCache::new();
    // Inline images anchored in this block, copied out (each is `Copy`) so the
    // wrapping loop below borrows only `page`. Their `at` is a byte offset into
    // the block text, i.e. into `page` from `base`.
    let anchors: heapless::Vec<InlineImage, MAX_INLINE_IMAGES> = block
        .text()
        .map(|t| t.inline_images().iter().copied().collect())
        .unwrap_or_default();
    if let Some(text) = block.text() {
        for run in &text.runs {
            has_code |= !preformatted && run.style.has(InlineStyle::CODE);
            push_mark(marks, page.len() as u32, run.style);
            for &b in run.text.as_bytes() {
                page.push(if b == b'\t' || b == b'\r' { b' ' } else { b });
            }
        }
    }
    let block_len = page.len() - base;
    // Whether an inline image at block offset `o` is oversized — it takes its own
    // row rather than flowing in a line.
    let is_own_row = |image: ImageRef| {
        crate::layout::inline_image_size(image.width as u32, image.height as u32, cw, adv).is_none()
    };
    // `pos` is a byte offset into the block text, always at a line boundary.
    let mut pos = within;
    let mut segment_start = pos;
    let mut segment_end = pos;
    let mut segment = "";
    while pos < block_len {
        // An oversized inline image anchored here gets its own row: the invisible
        // sentinel is not drawn, the image is (scaled to the content width).
        if let Some(anchor) = anchors.iter().find(|a| a.at as usize == pos) {
            if is_own_row(anchor.image) {
                let h = crate::layout::scaled_image_height(
                    anchor.image.width as u32,
                    anchor.image.height as u32,
                    cw,
                );
                if !pack.fits(h) || items_full(items) {
                    return Placement::Full(Position {
                        block: from.block,
                        within: pos as u32,
                    });
                }
                items.push(Placed::Image(anchor.image));
                pack.advance(h);
                pos += OBJECT_REPLACEMENT.len_utf8();
                continue;
            }
        }
        // Pack an in-line line from `pos`, up to the next own-row image (which
        // starts a fresh row). Small inline images flow within the line and grow
        // its height. `segment_end`/`pos` stay on char boundaries.
        // Validate each span between own-row images once. Every following line
        // is a boundary-checked slice of that `str`, instead of revalidating the
        // overlapping remaining byte suffix on every wrap.
        if pos >= segment_end {
            segment_start = pos;
            segment_end = anchors
                .iter()
                .filter(|a| a.at as usize > pos && is_own_row(a.image))
                .map(|a| a.at as usize)
                .min()
                .unwrap_or(block_len);
            let Some(valid) = page
                .get(base + segment_start..base + segment_end)
                .and_then(|bytes| core::str::from_utf8(bytes).ok())
            else {
                break;
            };
            segment = valid;
        }
        // Inline images inside this slice, at offsets relative to `pos`.
        let mut line_anchors: heapless::Vec<(usize, u32, u32), MAX_INLINE_IMAGES> =
            heapless::Vec::new();
        for a in &anchors {
            let o = a.at as usize;
            if o >= pos && o < segment_end {
                if let Some((iw, ih)) = crate::layout::inline_image_size(
                    a.image.width as u32,
                    a.image.height as u32,
                    cw,
                    adv,
                ) {
                    let _ = line_anchors.push((o - pos, iw, ih));
                }
            }
        }
        let Some(rest) = segment.get(pos - segment_start..) else {
            break;
        };
        let code_marks = has_code.then_some((marks.as_slice(), (base + pos) as u32));
        let (visible, consumed, height) = measure_line(
            rest,
            cw,
            font,
            adv,
            &line_anchors,
            Weight::Regular,
            preformatted,
            code_marks,
            &mut advances,
        );
        if !pack.fits(height) || items_full(items) {
            return Placement::Full(Position {
                block: from.block,
                within: pos as u32,
            });
        }
        items.push(Placed::Line {
            start: (base + pos) as u32,
            len: visible as u32,
            font,
            align: block_align(block),
            inset,
            marker: (pos == 0).then_some(marker).flatten(),
        });
        // Record the inline images that actually landed on this line so the
        // reader can interleave them with the line's text.
        for a in &anchors {
            let o = a.at as usize;
            if o >= pos && o < pos + visible && !is_own_row(a.image) {
                // Capacity-bounded like the marks: never grow mid-decode.
                if image_anchors.len() < image_anchors.capacity() {
                    image_anchors.push(ImageAnchor {
                        at: (base + o) as u32,
                        image: a.image,
                    });
                }
            }
        }
        pack.advance(height);
        pos += consumed;
    }
    debug_assert_eq!(pos, block_len, "whole block consumed");
    Placement::Placed
}

/// Place a whole image, laid out scaled-to-width. `Full` if it does not fit
/// (the next page starts at this block).
pub fn place_image(
    pack: &mut Packer,
    items: &mut Items,
    image: ImageRef,
    metrics: Metrics,
    at: u64,
) -> Placement {
    // A zeroed tombstone — a figure whose dimension probe failed (see the cache
    // builder's paced probes) — lays out as nothing, like an inline tombstone:
    // it must never count as page content.
    if image.width == 0 || image.height == 0 {
        return Placement::Placed;
    }
    let h = crate::layout::scaled_image_height(
        image.width as u32,
        image.height as u32,
        metrics.content_width,
    );
    if !pack.fits(h) {
        return Placement::Full(Position {
            block: at,
            within: 0,
        });
    }
    items.push(Placed::Image(image));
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
    items.push(Placed::Rule);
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
    // Ordinary pages fit the open-time reserve. Grow only for a genuinely
    // style-dense page, fallibly and up to the hard cap; refusal drops one
    // boundary rather than panicking mid-page.
    if marks.len() == marks.capacity() && marks.len() < PAGE_MARKS_CAP {
        let more = marks.capacity().max(1).min(PAGE_MARKS_CAP - marks.len());
        let _ = marks.try_reserve_exact(more);
    }
    if marks.len() < marks.capacity() && marks.len() < PAGE_MARKS_CAP {
        marks.push(StyleMark { at, style });
    }
}

/// The role font a block lays out in: the reading `body` face for prose, its
/// paired heading face ([`Font::reading_heading`]) for headings — so heading and
/// body share a typeface and scale together with the reader's size.
fn block_font(block: &Block<'_>, body: Font) -> Font {
    match block {
        Block::Pre(_) => Font::ReadingCode,
        Block::Heading { level, .. } => body.reading_heading(*level),
        Block::Caption(_) => body.reading_heading(2),
        _ => body,
    }
}

fn block_layout(
    block: &Block<'_>,
    font: Font,
    content_width: u32,
) -> (PlacedInset, Option<crate::doc::ListMarker>) {
    match block {
        Block::ListItem { marker, depth, .. } => {
            let advance = font.line_advance();
            // ponytail: cap pathological nesting at half the line width; widen
            // this only if real books need deeper visual hierarchy.
            let inset = (advance + u32::from(*depth) * advance.div_ceil(2)).min(content_width / 2);
            (PlacedInset::plain(inset as u16), *marker)
        }
        Block::Quote { depth, .. } => {
            let inset = crate::layout::quote_layout(font, *depth, content_width).inset;
            (PlacedInset::quote(inset), None)
        }
        _ => (PlacedInset::plain(0), None),
    }
}

fn block_align(block: &Block<'_>) -> Align {
    if matches!(block, Block::Caption(_)) {
        Align::Center
    } else {
        Align::Left
    }
}

/// Take one display line off the front of `s`: characters (and any inline
/// images, given as `anchors` of `(offset in s, draw_w, draw_h)`) up to
/// `max_width` pixels, broken at the last space or after an image where
/// possible, else hard-broken inside an over-long word. A `\n` ends the line and
/// is consumed. Returns `(visible byte length, bytes consumed, line height)` —
/// the height grows to the tallest inline image on the line (`line_advance`
/// otherwise). `s` is tab/CR-free; an image sentinel measures its image's width,
/// not zero. Images that landed on the line are all *before* the break, so the
/// height is exactly the tallest of them.
#[allow(clippy::too_many_arguments)]
pub(super) fn measure_line(
    s: &str,
    max_width: u32,
    font: Font,
    line_advance: u32,
    anchors: &[(usize, u32, u32)],
    weight: Weight,
    preformatted: bool,
    code_marks: Option<(&[StyleMark], u32)>,
    advances: &mut AdvanceCache,
) -> (usize, usize, u32) {
    if let Some((marks, line_at)) = code_marks {
        let mut mark_index = marks.partition_point(|mark| mark.at <= line_at);
        let mut style = mark_index
            .checked_sub(1)
            .and_then(|index| marks.get(index))
            .map_or(InlineStyle::PLAIN, |mark| mark.style);
        return measure_line_with(
            s,
            max_width,
            line_advance,
            anchors,
            preformatted,
            core::convert::identity,
            |i, ch| {
                let at = line_at.saturating_add(i as u32);
                while let Some(mark) = marks.get(mark_index) {
                    if mark.at > at {
                        break;
                    }
                    style = mark.style;
                    mark_index += 1;
                }
                let char_font = style.font(font);
                (
                    advances.width(char_font, weight, Slant::Regular, ch),
                    char_font.line_advance(),
                )
            },
        );
    }
    measure_line_with(
        s,
        max_width,
        line_advance,
        anchors,
        preformatted,
        core::convert::identity,
        |_, ch| {
            (
                advances.width(font, weight, Slant::Regular, ch),
                line_advance,
            )
        },
    )
}

/// Table cells are measured from their already-validated source `str`, while
/// their displayed page-buffer copy has tabs/CRs replaced by spaces. Apply the
/// same one-byte mapping without putting a branch in ordinary prose layout.
pub(super) fn measure_table_line(
    s: &str,
    max_width: u32,
    font: Font,
    weight: Weight,
    advances: &mut AdvanceCache,
) -> (usize, usize, u32) {
    let line_advance = font.line_advance();
    measure_line_with(
        s,
        max_width,
        line_advance,
        &[],
        false,
        |ch| {
            if ch == '\t' || ch == '\r' {
                ' '
            } else {
                ch
            }
        },
        |_, ch| {
            (
                advances.width(font, weight, Slant::Regular, ch),
                line_advance,
            )
        },
    )
}

#[inline]
fn measure_line_with(
    s: &str,
    max_width: u32,
    line_advance: u32,
    anchors: &[(usize, u32, u32)],
    preformatted: bool,
    mut normalise_char: impl FnMut(char) -> char,
    mut measure_char: impl FnMut(usize, char) -> (u32, u32),
) -> (usize, usize, u32) {
    // Last soft break: (visible bytes to keep, bytes to consume through the space
    // or past the image).
    let mut soft: Option<(usize, usize)> = None;
    // Running width of the chars kept so far — accumulated one advance at a time
    // (bitmap-font advances are additive, no kerning) instead of re-measuring the
    // whole prefix per char, which was `O(n²)` and, for a line with a face-missing
    // glyph, `O(n³)` under the per-char measurement fallback.
    let mut width = 0u32;
    let mut height = line_advance;
    let sentinel = OBJECT_REPLACEMENT.len_utf8();

    let mut i = 0;
    while i < s.len() {
        // An inline image occupies its display width and can break after it.
        if let Some(&(_, draw_w, draw_h)) = anchors.iter().find(|&&(o, _, _)| o == i) {
            if i > 0 && width + draw_w > max_width {
                return with_height(soft.unwrap_or((i, i)), height);
            }
            width += draw_w;
            height = height.max(draw_h);
            let after = i + sentinel;
            soft = Some((after, after));
            i = after;
            continue;
        }
        let Some(source_ch) = s.get(i..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        let source_len = source_ch.len_utf8();
        let ch = normalise_char(source_ch);
        if ch == '\n' {
            return (i, i + source_len, height);
        }
        let (advance, char_height) = measure_char(i, ch);
        height = height.max(char_height);
        // The first unit always fits (guarantees forward progress); after that,
        // break before a char that would overflow.
        if i > 0 && width + advance > max_width {
            return with_height(soft.unwrap_or((i, i)), height);
        }
        width += advance;
        if ch == ' ' && !preformatted {
            soft = Some((i, i + ch.len_utf8()));
        }
        i += source_len;
    }
    (s.len(), s.len(), height)
}

/// Attach the line height to a `(visible, consumed)` break.
fn with_height(break_at: (usize, usize), height: u32) -> (usize, usize, u32) {
    (break_at.0, break_at.1, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUPPLEMENT_RANGES: [(u32, u32); 9] = [
        (0x0384, 0x03CE),
        (0x2000, 0x200B),
        (0x2010, 0x2027),
        (0x202F, 0x202F),
        (0x2030, 0x203A),
        (0x2044, 0x2044),
        (0x20AC, 0x20AC),
        (0x2122, 0x2122),
        (0x2212, 0x2212),
    ];

    #[test]
    fn a_style_dense_page_grows_past_the_initial_mark_reserve() {
        let mut marks = Vec::new();
        marks.try_reserve_exact(1).unwrap();
        push_mark(&mut marks, 0, InlineStyle::PLAIN);
        push_mark(&mut marks, 1, InlineStyle::BOLD);
        push_mark(&mut marks, 2, InlineStyle::ITALIC);
        assert_eq!(marks.len(), 3);
        assert!(marks.capacity() <= PAGE_MARKS_CAP);
    }

    #[test]
    fn cached_advances_equal_the_canonical_measurer_for_every_reading_face() {
        for size in crate::typography::ReadSize::ALL {
            for font in [
                Font::Reading(size),
                Font::ReadingTitle(size),
                Font::ReadingHeading(size),
                Font::ReadingSubheading(size),
            ] {
                for weight in [Weight::Regular, Weight::Bold] {
                    for slant in [Slant::Regular, Slant::Italic] {
                        let mut cache = AdvanceCache::new();
                        for scalar in (0..=0xff).chain(
                            SUPPLEMENT_RANGES
                                .iter()
                                .flat_map(|&(start, end)| start..=end),
                        ) {
                            let ch = char::from_u32(scalar).unwrap();
                            let expected = char_width(font, weight, slant, ch);
                            assert!(
                                expected <= AdvanceCache::ADVANCE_MASK,
                                "U+{scalar:04X} advance {expected} exceeds packed range"
                            );
                            assert_eq!(cache.width(font, weight, slant, ch), expected);
                            assert_eq!(
                                cache.width(font, weight, slant, ch),
                                expected,
                                "cached U+{scalar:04X} in {font:?}/{weight:?}/{slant:?}"
                            );
                        }
                        for ch in ['\u{4E2D}', '\u{1F642}'] {
                            assert_eq!(char_width(font, weight, slant, ch), 0);
                            assert_eq!(cache.width(font, weight, slant, ch), 0);
                            assert_eq!(cache.width(font, weight, slant, ch), 0);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cache_keeps_zero_widths_and_replaces_hash_collisions_exactly() {
        let face = (
            Font::Reading(crate::typography::ReadSize::Large),
            Weight::Regular,
            Slant::Regular,
        );
        let missing = '\u{4E2D}';
        assert_eq!(
            AdvanceCache::index(missing as u32),
            AdvanceCache::index('P' as u32)
        );
        let index = AdvanceCache::index('P' as u32);
        let mut cache = AdvanceCache::new();

        let p = cache.width(face.0, face.1, face.2, 'P');
        assert_eq!(p, char_width(face.0, face.1, face.2, 'P'));
        assert_eq!(
            (cache.slots.get(index).copied().unwrap() >> 7) & 0x1f_ffff,
            'P' as u32
        );

        assert_eq!(cache.width(face.0, face.1, face.2, missing), 0);
        assert_ne!(
            cache.slots.get(index).copied().unwrap() & AdvanceCache::OCCUPIED,
            0
        );
        assert_eq!(
            (cache.slots.get(index).copied().unwrap() >> 7) & 0x1f_ffff,
            missing as u32
        );
        assert_eq!(cache.width(face.0, face.1, face.2, missing), 0);

        assert_eq!(cache.width(face.0, face.1, face.2, 'P'), p);
        assert_eq!(
            (cache.slots.get(index).copied().unwrap() >> 7) & 0x1f_ffff,
            'P' as u32
        );
    }

    #[test]
    fn face_switches_clear_slots_but_monospace_does_not() {
        let first = (
            Font::Reading(crate::typography::ReadSize::Small),
            Weight::Regular,
            Slant::Regular,
        );
        let second = (
            Font::ReadingTitle(crate::typography::ReadSize::ExtraLarge),
            Weight::Bold,
            Slant::Italic,
        );
        let mut cache = AdvanceCache::new();
        cache.width(first.0, first.1, first.2, 'A');
        cache.width(first.0, first.1, first.2, 'B');
        assert_eq!(cache.slots.iter().filter(|&&slot| slot != 0).count(), 2);

        cache.width(second.0, second.1, second.2, 'C');
        assert_eq!(cache.face, Some(second));
        assert_eq!(cache.slots.iter().filter(|&&slot| slot != 0).count(), 1);

        let slots = cache.slots;
        assert_eq!(
            cache.width(Font::ReadingCode, Weight::Regular, Slant::Regular, 'x'),
            10
        );
        assert_eq!(cache.face, Some(second));
        assert_eq!(cache.slots, slots);
    }

    #[test]
    fn advance_cache_stays_within_the_stack_budget() {
        assert!(core::mem::size_of::<AdvanceCache>() <= 264);
    }
}
