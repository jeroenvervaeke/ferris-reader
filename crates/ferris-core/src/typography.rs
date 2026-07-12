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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Font {
    Title,
    /// Section headings; a bold mid-size face (see [`crate::doc::Block::Heading`]).
    Heading,
    Body,
    Medium,
    Small,
    Mono,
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

/// Horizontal alignment of text about its anchor `x`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Horizontal advance of `s` in the given role/weight, in pixels — the single
/// measurer both [`crate::layout`] and text truncation call, so measurement and
/// painting always agree on width.
#[must_use]
pub fn text_width(font: Font, weight: Weight, s: &str) -> u32 {
    if font == Font::Mono {
        // FONT_10X20: a fixed 10px advance per character.
        return s.chars().count() as u32 * 10;
    }
    width(&font_renderer(font, weight), s)
}

/// The u8g2 renderer for a role/weight pair — the one place a role maps to a
/// concrete face, shared by measuring (here) and drawing ([`crate::render`]).
/// `Mono` has no u8g2 face and must be handled by the caller.
pub(crate) fn font_renderer(font: Font, weight: Weight) -> FontRenderer {
    let bold = weight == Weight::Bold;
    match font {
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
        Font::Mono => unreachable!("Mono has no u8g2 face; caller handles it"),
    }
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

/// Horizontal advance of `text` in pixels for a concrete face — the measurement
/// [`text_width`] performs for the u8g2 roles.
fn width(font: &FontRenderer, text: &str) -> u32 {
    font.get_rendered_dimensions(text, Point::zero(), VerticalPosition::Center)
        .map(|d| d.advance.x.max(0) as u32)
        .unwrap_or(0)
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
}
