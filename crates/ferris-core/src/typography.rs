//! Typography: the font-role vocabulary and text *measurement* — the pure half
//! of what `render` used to own. Layout and pagination measure text through this
//! module without pulling in the framebuffer painter; only [`crate::render`]
//! turns these roles into pixels.
//!
//! Real font sizes for a ~190 DPI e-ink panel (the embedded-graphics built-in
//! fonts top out at 10x20 px ≈ 2.7 mm — unreadable on glass). Faces come from
//! `u8g2-fonts` (no_std bitmap fonts); sizes are the smallest that read
//! comfortably on the device. Pick by *role*, never by size at the call site.

use embedded_graphics::prelude::Point;
use u8g2_fonts::types::VerticalPosition;
use u8g2_fonts::{fonts, FontRenderer};

/// Font role, named as data so an element can carry one without holding a
/// `FontRenderer`. `Mono` is the compact built-in `FONT_10X20` the home menu
/// uses. Each u8g2 role has a bold weight (carried on
/// [`crate::render::Element::Text`]), used for headings and bold inline runs;
/// `Mono` has no bold face and renders regular either way.
///
/// The `Reading*` roles are the **book surface** — a Luxi serif family that,
/// unlike the UI faces, has a real italic and bold-italic and a size ladder, so
/// a book renders bold *and* italic emphasis (see [`Slant`]) at the reader's
/// chosen [`ReadSize`]. UI chrome keeps the size-fixed roles above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Font {
    Title,
    /// Section headings; a bold mid-size face (see [`crate::doc::Block::Heading`]).
    Heading,
    Body,
    Medium,
    Small,
    Mono,
    /// Book body text (Luxi serif) at the chosen reading size.
    Reading(ReadSize),
    /// Book section heading (Luxi serif bold), a step larger than the body at
    /// the same reading size.
    ReadingHeading(ReadSize),
}

/// The user's reading text size — a small preset ladder rather than a continuous
/// scale, each rung a concrete Luxi bitmap size (12/14/18/24 px). The reader
/// picks the body face from this; headings scale with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadSize {
    Small,
    Medium,
    #[default]
    Large,
    ExtraLarge,
}

impl ReadSize {
    /// All sizes small-to-large, for the settings cycle.
    pub const ALL: [ReadSize; 4] = [
        ReadSize::Small,
        ReadSize::Medium,
        ReadSize::Large,
        ReadSize::ExtraLarge,
    ];

    /// Short label for the settings row.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            ReadSize::Small => "Small",
            ReadSize::Medium => "Medium",
            ReadSize::Large => "Large",
            ReadSize::ExtraLarge => "X-Large",
        }
    }

    /// A stable `0..4` index for persistence — the page-map cache header stamps it
    /// so a map built at one size is not reused at another. Explicit (not the
    /// enum's memory discriminant) so reordering the variants can't silently
    /// change the on-disk meaning.
    #[must_use]
    pub fn index(self) -> u8 {
        match self {
            ReadSize::Small => 0,
            ReadSize::Medium => 1,
            ReadSize::Large => 2,
            ReadSize::ExtraLarge => 3,
        }
    }
}

impl Font {
    /// Vertical line advance for this role, in logical pixels — the height one
    /// line of this font occupies when [`crate::layout`] stacks it. A
    /// calibration knob against the real panel, not a derived value.
    #[must_use]
    pub fn line_advance(self) -> u32 {
        match self {
            Font::Title => 40,
            Font::Heading => 30,
            Font::Body => 28,
            Font::Medium => 24,
            Font::Small => 20,
            Font::Mono => 24,
            // Reading ladder — calibration knobs against the real panel, tuned
            // on glass; the Luxi cap heights differ from the Integral body face.
            Font::Reading(ReadSize::Small) => 24,
            Font::Reading(ReadSize::Medium) => 28,
            Font::Reading(ReadSize::Large) => 34,
            Font::Reading(ReadSize::ExtraLarge) => 44,
            Font::ReadingHeading(ReadSize::Small | ReadSize::Medium) => 34,
            Font::ReadingHeading(ReadSize::Large | ReadSize::ExtraLarge) => 46,
        }
    }

    /// The heading role that pairs with this body role: [`Font::Reading`] →
    /// [`Font::ReadingHeading`] at the same size, so a book's headings share the
    /// body's typeface a step larger. Any non-reading body falls back to the UI
    /// [`Font::Heading`] (the plain-text and test paths that page at
    /// [`Font::Body`]).
    #[must_use]
    pub fn reading_heading(self) -> Font {
        match self {
            Font::Reading(size) => Font::ReadingHeading(size),
            _ => Font::Heading,
        }
    }
}

/// Text weight. A separate axis from [`Font`] so bold applies to any role
/// (bold body, bold heading) without multiplying the role enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Weight {
    #[default]
    Regular,
    Bold,
}

/// Text slant — the italic axis, orthogonal to [`Weight`] so a run can be bold,
/// italic, or both. Only the [`Font::Reading`]/[`Font::ReadingHeading`] roles
/// have italic faces (Luxi); the UI roles ignore it and draw upright, so a
/// caller may set it freely and non-reading text simply stays regular.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Slant {
    #[default]
    Regular,
    Italic,
}

/// Horizontal alignment of text about its anchor `x`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Horizontal advance of `s` in the given role/weight (upright), in pixels — the
/// single measurer both [`crate::layout`] and text truncation call, so
/// measurement and painting always agree on width. UI text is never italic;
/// styled reading spans measure through [`text_width_styled`].
#[must_use]
pub fn text_width(font: Font, weight: Weight, s: &str) -> u32 {
    text_width_styled(font, weight, Slant::Regular, s)
}

/// Horizontal advance of `s` in the given role/weight/slant, in pixels. Italic
/// glyphs advance differently from upright ones, so a mixed reading line flows
/// its spans through this (see [`crate::layout::Widget::Line`]) to place each
/// span at the right `x`.
#[must_use]
pub fn text_width_styled(font: Font, weight: Weight, slant: Slant, s: &str) -> u32 {
    if font == Font::Mono {
        // FONT_10X20: a fixed 10px advance per character.
        return s.chars().count() as u32 * 10;
    }
    width(&font_renderer(font, weight, slant), s)
}

/// Horizontal advance of a **single** character, in pixels. The paginator wraps a
/// line by accumulating these (see [`crate::doc::paginate`]) rather than
/// re-measuring the whole growing prefix per character — so wrapping is `O(n)`
/// per line, and a glyph the face lacks costs one lookup, not a re-scan of every
/// prefix. A missing glyph falls back to a space's advance (matching
/// [`text_width_styled`]), so a line with an em dash still wraps.
#[must_use]
pub fn char_width(font: Font, weight: Weight, slant: Slant, ch: char) -> u32 {
    if font == Font::Mono {
        return 10;
    }
    let font = font_renderer(font, weight, slant);
    glyph_advance(&font, ch).unwrap_or_else(|| glyph_advance(&font, ' ').unwrap_or(8))
}

/// The u8g2 renderer for a role/weight/slant — the one place a role maps to a
/// concrete face, shared by measuring (here) and drawing ([`crate::render`]).
/// Only the reading roles honour `slant` (they have italic faces); the UI roles
/// draw upright regardless. `Mono` has no u8g2 face and must be handled by the
/// caller.
pub(crate) fn font_renderer(font: Font, weight: Weight, slant: Slant) -> FontRenderer {
    let bold = weight == Weight::Bold;
    let renderer = match font {
        Font::Title if bold => title_bold_font(),
        Font::Title => title_font(),
        // Headings are already a bold face; bold weight leaves them as-is.
        Font::Heading => heading_font(),
        Font::Body if bold => body_bold_font(),
        Font::Body => body_font(),
        Font::Medium if bold => medium_bold_font(),
        Font::Medium => medium_font(),
        Font::Small if bold => small_bold_font(),
        Font::Small => small_font(),
        Font::Reading(size) => reading_font(size, weight, slant),
        Font::ReadingHeading(size) => reading_heading_font(size, slant),
        Font::Mono => unreachable!("Mono has no u8g2 face; caller handles it"),
    };
    // A glyph missing from the face — em dash, curly quotes: General
    // Punctuation is absent from every bundled u8g2 face — must not kill the
    // whole line. `render_aligned` sizes the string before drawing, so without
    // this one unknown char errors that pass and the entire line silently
    // never inks (observed on device: any text carrying an em dash drew
    // nothing at all). Skip the glyph instead; the rest of the line renders.
    renderer.with_ignore_unknown_chars(true)
}

/// Titles / headers: ~25 px cap height.
fn title_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inr24_mf>()
}

/// Bold title, for the bold weight of the title role.
fn title_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inb24_mf>()
}

/// Section headings (`Block::Heading`): a bold face between body and title.
/// One size for every heading level today — level→size is the upgrade path
/// once structured documents drive it (see [`crate::doc::Block::Heading`]).
fn heading_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inb19_mf>()
}

/// List row labels and reading surfaces: ~16 px cap height.
fn body_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inr16_mf>()
}

/// Bold body, for bold inline runs on a reading surface.
fn body_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inb16_mf>()
}

/// Prompts and helper sentences: ~14 px proportional — readable at arm's
/// length without competing with row labels.
fn medium_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvR14_tf>()
}

/// Bold medium, for emphasis in prompts.
fn medium_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvB14_tf>()
}

/// Small print (footers, row values, sheet tabs): ~11 px.
fn small_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvR10_tf>()
}

/// Bold small print.
fn small_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvB10_tf>()
}

/// The book body face: Luxi serif at the reading size, in the requested
/// weight/slant. Unlike the UI Integral face this family carries regular, bold,
/// italic *and* bold-italic across a size ladder (12/14/18/24 px), so a book
/// renders every emphasis combination in its true style. The `_tf` variants
/// cover ASCII + Latin-1 (accented Western-European text); no u8g2 face carries
/// General Punctuation (em dash, curly quotes, ellipsis), so those codepoints —
/// which the entity decoder emits — render blank, a pre-existing limitation the
/// `_te` variants share but at ~2× the flash, so they aren't worth it.
fn reading_font(size: ReadSize, weight: Weight, slant: Slant) -> FontRenderer {
    use fonts::*;
    let bold = weight == Weight::Bold;
    let italic = slant == Slant::Italic;
    match (size, bold, italic) {
        (ReadSize::Small, false, false) => FontRenderer::new::<u8g2_font_lubR12_tf>(),
        (ReadSize::Small, true, false) => FontRenderer::new::<u8g2_font_lubB12_tf>(),
        (ReadSize::Small, false, true) => FontRenderer::new::<u8g2_font_lubI12_tf>(),
        (ReadSize::Small, true, true) => FontRenderer::new::<u8g2_font_lubBI12_tf>(),
        (ReadSize::Medium, false, false) => FontRenderer::new::<u8g2_font_lubR14_tf>(),
        (ReadSize::Medium, true, false) => FontRenderer::new::<u8g2_font_lubB14_tf>(),
        (ReadSize::Medium, false, true) => FontRenderer::new::<u8g2_font_lubI14_tf>(),
        (ReadSize::Medium, true, true) => FontRenderer::new::<u8g2_font_lubBI14_tf>(),
        (ReadSize::Large, false, false) => FontRenderer::new::<u8g2_font_lubR18_tf>(),
        (ReadSize::Large, true, false) => FontRenderer::new::<u8g2_font_lubB18_tf>(),
        (ReadSize::Large, false, true) => FontRenderer::new::<u8g2_font_lubI18_tf>(),
        (ReadSize::Large, true, true) => FontRenderer::new::<u8g2_font_lubBI18_tf>(),
        (ReadSize::ExtraLarge, false, false) => FontRenderer::new::<u8g2_font_lubR24_tf>(),
        (ReadSize::ExtraLarge, true, false) => FontRenderer::new::<u8g2_font_lubB24_tf>(),
        (ReadSize::ExtraLarge, false, true) => FontRenderer::new::<u8g2_font_lubI24_tf>(),
        (ReadSize::ExtraLarge, true, true) => FontRenderer::new::<u8g2_font_lubBI24_tf>(),
    }
}

/// The book heading face: Luxi serif bold a step larger than the body, so
/// chapter titles share the reading typeface. Bold always; italic only when an
/// emphasis span inside a heading calls for it (rare but real).
fn reading_heading_font(size: ReadSize, slant: Slant) -> FontRenderer {
    use fonts::*;
    // The two smaller body sizes share an 18px heading; the two larger share 24.
    let big = matches!(size, ReadSize::Large | ReadSize::ExtraLarge);
    match (big, slant == Slant::Italic) {
        (false, false) => FontRenderer::new::<u8g2_font_lubB18_tf>(),
        (false, true) => FontRenderer::new::<u8g2_font_lubBI18_tf>(),
        (true, false) => FontRenderer::new::<u8g2_font_lubB24_tf>(),
        (true, true) => FontRenderer::new::<u8g2_font_lubBI24_tf>(),
    }
}

/// Horizontal advance of `text` in pixels for a concrete face — the measurement
/// [`text_width`] performs for the u8g2 roles.
///
/// `get_rendered_dimensions` fails the **whole** string if any glyph is absent
/// from the face (u8g2 aborts on the first missing glyph), which would make a
/// line carrying an em dash or curly quote — glyphs no bundled face has —
/// measure `0` and never wrap, so the paragraph runs off-screen. The fast path
/// measures the whole string; on failure it falls back to summing per character,
/// standing a missing glyph in at a space's advance so the width still tracks the
/// rendering (a readable gap) and the line still breaks.
fn width(font: &FontRenderer, text: &str) -> u32 {
    if let Ok(d) = font.get_rendered_dimensions(text, Point::zero(), VerticalPosition::Center) {
        return d.advance.x.max(0) as u32;
    }
    let fallback = glyph_advance(font, ' ').unwrap_or(8);
    text.chars()
        .map(|c| glyph_advance(font, c).unwrap_or(fallback))
        .sum()
}

/// The advance of a single character in `font`, or `None` if the face has no
/// glyph for it (so [`width`] can substitute a fallback).
fn glyph_advance(font: &FontRenderer, ch: char) -> Option<u32> {
    font.get_rendered_dimensions(ch, Point::zero(), VerticalPosition::Center)
        .ok()
        .map(|d| d.advance.x.max(0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_width_scales_with_length_and_weight() {
        assert!(
            text_width(Font::Body, Weight::Regular, "iii")
                < text_width(Font::Body, Weight::Regular, "iiiii")
        );
        // Mono is a fixed 10px advance per character.
        assert_eq!(text_width(Font::Mono, Weight::Regular, "abcd"), 40);
        // A non-empty string measures wider than the empty string in every role.
        assert!(text_width(Font::Title, Weight::Bold, "X") > 0);
    }

    #[test]
    fn a_missing_glyph_does_not_zero_the_whole_line_width() {
        // The reading face has no em dash / curly quote glyph. A word carrying
        // one must still measure a non-zero, sensible width (near the same word
        // without it) — otherwise the paginator can't wrap the line and it runs
        // off-screen. This is what a `0` width used to cause.
        let f = Font::Reading(ReadSize::Large);
        let plain = text_width(f, Weight::Regular, "the quick brown fox jumps");
        let dashed = text_width(f, Weight::Regular, "the quick\u{2014}brown fox jumps");
        let quoted = text_width(f, Weight::Regular, "the \u{2018}quick\u{2019} brown fox");
        assert!(plain > 0);
        assert!(dashed > 0, "a line with an em dash must not measure zero");
        assert!(quoted > 0, "a line with curly quotes must not measure zero");
        // The dashed word is close to the plain one (a space stands in for the
        // absent glyph), not zero and not wildly off.
        assert!(dashed > plain / 2, "dashed={dashed} plain={plain}");
    }
}
