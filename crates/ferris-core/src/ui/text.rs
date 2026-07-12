//! Font roles and aligned text drawing: real font sizes for a ~190 DPI
//! e-ink panel (the embedded-graphics built-in fonts top out at 10x20 px
//! ≈ 2.7 mm — unreadable on glass). Fonts come from `u8g2-fonts` (no_std
//! bitmap fonts); sizes here are the smallest that read comfortably on the
//! device. Pick by *role*, never by size at the call site.

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use u8g2_fonts::types::{FontColor, HorizontalAlignment, VerticalPosition};
use u8g2_fonts::{fonts, FontRenderer};

use crate::framebuffer::FrameBuffer;

/// Titles / headers: ~25 px cap height.
pub fn title_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inr24_mf>()
}

/// Bold title, for the bold weight of the title role.
pub fn title_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inb24_mf>()
}

/// Section headings (`Block::Heading`): a bold face between body and title.
/// One size for every heading level today — level→size is the upgrade path
/// once structured documents drive it (see [`crate::doc::Block::Heading`]).
pub fn heading_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inb19_mf>()
}

/// List row labels and reading surfaces: ~16 px cap height.
pub fn body_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inr16_mf>()
}

/// Bold body, for bold inline runs on a reading surface.
pub fn body_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inb16_mf>()
}

/// Prompts and helper sentences: ~14 px proportional — readable at arm's
/// length without competing with row labels.
pub fn medium_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvR14_tf>()
}

/// Bold medium, for emphasis in prompts.
pub fn medium_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvB14_tf>()
}

/// Small print (footers, row values, sheet tabs): ~11 px.
pub fn small_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvR10_tf>()
}

/// Bold small print.
pub fn small_bold_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvB10_tf>()
}

/// Horizontal advance of `text` in pixels — for fit checks before drawing
/// (row labels and the browser's path footer truncate to the space they
/// have instead of colliding with neighbors).
pub fn width(font: &FontRenderer, text: &str) -> u32 {
    font.get_rendered_dimensions(text, Point::zero(), VerticalPosition::Center)
        .map(|d| d.advance.x.max(0) as u32)
        .unwrap_or(0)
}

/// Draw left-aligned text with its vertical center at `y`.
pub fn draw_left(
    font: &FontRenderer,
    text: &str,
    x: i32,
    y: i32,
    color: BinaryColor,
    fb: &mut FrameBuffer,
) {
    let _ = font.render_aligned(
        text,
        Point::new(x, y),
        VerticalPosition::Center,
        HorizontalAlignment::Left,
        FontColor::Transparent(color),
        fb,
    );
}

/// Draw right-aligned text (ending at `x`) with its vertical center at `y`.
pub fn draw_right(
    font: &FontRenderer,
    text: &str,
    x: i32,
    y: i32,
    color: BinaryColor,
    fb: &mut FrameBuffer,
) {
    let _ = font.render_aligned(
        text,
        Point::new(x, y),
        VerticalPosition::Center,
        HorizontalAlignment::Right,
        FontColor::Transparent(color),
        fb,
    );
}

/// Draw horizontally centered text with its vertical center at `y`.
pub fn draw_centered(
    font: &FontRenderer,
    text: &str,
    center_x: i32,
    y: i32,
    color: BinaryColor,
    fb: &mut FrameBuffer,
) {
    // Rendering is infallible on our framebuffer (Error = Infallible); the
    // only failure is a glyph missing from the font, which we ignore like
    // the embedded-graphics draw calls elsewhere.
    let _ = font.render_aligned(
        text,
        Point::new(center_x, y),
        VerticalPosition::Center,
        HorizontalAlignment::Center,
        FontColor::Transparent(color),
        fb,
    );
}
