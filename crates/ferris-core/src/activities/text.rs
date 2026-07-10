//! Shared text rendering for the built-in screens: real font sizes for a
//! ~190 DPI e-ink panel (the embedded-graphics built-in fonts top out at
//! 10x20 px ≈ 2.7 mm — unreadable on glass). Fonts come from `u8g2-fonts`
//! (no_std bitmap fonts); sizes here are the smallest that read comfortably
//! on the device.

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use u8g2_fonts::types::{FontColor, HorizontalAlignment, VerticalPosition};
use u8g2_fonts::{fonts, FontRenderer};

use crate::framebuffer::FrameBuffer;

/// Title / menu rows: ~25 px cap height.
pub fn title_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inr24_mf>()
}

/// Body text: ~16 px cap height.
pub fn body_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_inr16_mf>()
}

/// Small print (footer/device line): ~11 px.
pub fn small_font() -> FontRenderer {
    FontRenderer::new::<fonts::u8g2_font_helvR10_tf>()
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
