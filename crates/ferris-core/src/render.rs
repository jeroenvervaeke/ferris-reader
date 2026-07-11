//! Structured screen layout: a screen is a *list of elements* ([`Element`]) —
//! "a title here, a highlighted row there" — describing what is on screen,
//! not a pile of direct framebuffer writes. An activity builds the list from
//! its state; [`execute`] paints it onto the framebuffer (clearing to white
//! paper first, so a screen never has to say so).
//!
//! Why: layout logic (which row is highlighted, where the title sits) becomes
//! plain data a unit test asserts on — no framebuffer, no pixel scraping.
//!
//! Zero-copy: [`Element::Text`] borrows its string ([`Cow`] so a truncated or
//! owned label still fits, but the common `&'static str` case copies nothing).
//! The list is built and painted inside one render, so it never outlives the
//! activity state it points at.

use alloc::borrow::Cow;

use embedded_graphics::mono_font::ascii::FONT_10X20;
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{
    CornerRadiiBuilder, PrimitiveStyle, PrimitiveStyleBuilder, Rectangle, RoundedRectangle,
};
use embedded_graphics::text::{Alignment, Text};
use ferris_hal::DeviceModel;

use crate::framebuffer::FrameBuffer;
use crate::ui::text;

/// Logical screen size in pixels. A named pair so width and height can't be
/// silently swapped the way a bare `(u32, u32)` invites at a call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dimensions {
    pub width: u32,
    pub height: u32,
}

/// What a screen needs to lay itself out: the device model and the logical
/// screen size. Storage is deliberately absent — a scene is a pure function of
/// activity state plus this, never of the file store — so the type enforces
/// what a doc comment used to only ask for.
#[derive(Debug, Clone, Copy)]
pub struct RenderCtx {
    pub model: DeviceModel,
    pub dimensions: Dimensions,
}

/// Font role, named as data so an element can carry one without holding a
/// `FontRenderer`. Mirrors the roles in [`crate::ui::text`]; `Mono` is the
/// compact built-in `FONT_10X20` the home menu uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Font {
    Title,
    Body,
    Medium,
    Small,
    Mono,
}

/// Horizontal alignment of text about its anchor `x`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// One element of a screen layout, positioned in logical (rotation-aware)
/// pixels. The screen is cleared to white paper before any element draws, so
/// there is no explicit clear element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Element<'a> {
    /// Filled black rectangle (rules, scrollbars, the home highlight).
    Fill { x: i32, y: i32, w: u32, h: u32 },
    /// Filled black rounded rectangle — the list-row selection highlight.
    FillRounded {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        radius: u32,
    },
    /// White-filled, black-outlined rectangle with only the *top* corners
    /// rounded: a button-sheet tab rising out of the bottom edge. Drawn one
    /// pixel taller than its strip so the square bottom lands off-panel.
    TabOutline {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        radius: u32,
    },
    /// Text anchored at `(x, y)`. For the u8g2 roles `y` is the vertical
    /// *center*; for [`Font::Mono`] it is the text baseline (matching how
    /// `embedded_graphics` and `u8g2-fonts` respectively anchor) — the same
    /// meaning the direct draw helpers already gave each.
    Text {
        text: Cow<'a, str>,
        font: Font,
        align: Align,
        x: i32,
        y: i32,
        color: BinaryColor,
    },
}

/// Paint a screen layout onto the framebuffer: clear to white paper, then draw
/// each element in order. The single bridge from layout to pixels — everything
/// upstream stays testable data.
pub fn execute(elements: &[Element<'_>], fb: &mut FrameBuffer) {
    fb.clear_white();
    for element in elements {
        match element {
            Element::Fill { x, y, w, h } => {
                let _ = Rectangle::new(Point::new(*x, *y), Size::new(*w, *h))
                    .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
                    .draw(fb);
            }
            Element::FillRounded { x, y, w, h, radius } => {
                let r = Size::new(*radius, *radius);
                let _ = RoundedRectangle::new(
                    Rectangle::new(Point::new(*x, *y), Size::new(*w, *h)),
                    CornerRadiiBuilder::new().all(r).build(),
                )
                .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
                .draw(fb);
            }
            Element::TabOutline { x, y, w, h, radius } => {
                let r = Size::new(*radius, *radius);
                let corners = CornerRadiiBuilder::new().top_left(r).top_right(r).build();
                let style = PrimitiveStyleBuilder::new()
                    .fill_color(BinaryColor::Off)
                    .stroke_color(BinaryColor::On)
                    .stroke_width(1)
                    .build();
                let _ = RoundedRectangle::new(
                    Rectangle::new(Point::new(*x, *y), Size::new(*w, *h)),
                    corners,
                )
                .into_styled(style)
                .draw(fb);
            }
            Element::Text {
                text,
                font,
                align,
                x,
                y,
                color,
            } => draw_text(fb, text, *font, *align, *x, *y, *color),
        }
    }
}

fn draw_text(
    fb: &mut FrameBuffer,
    text: &str,
    font: Font,
    align: Align,
    x: i32,
    y: i32,
    color: BinaryColor,
) {
    if font == Font::Mono {
        let style = MonoTextStyle::new(&FONT_10X20, color);
        let _ = Text::with_alignment(text, Point::new(x, y), style, mono_align(align)).draw(fb);
        return;
    }
    let renderer = match font {
        Font::Title => text::title_font(),
        Font::Body => text::body_font(),
        Font::Medium => text::medium_font(),
        Font::Small => text::small_font(),
        Font::Mono => unreachable!("handled above"),
    };
    match align {
        Align::Left => text::draw_left(&renderer, text, x, y, color, fb),
        Align::Center => text::draw_centered(&renderer, text, x, y, color, fb),
        Align::Right => text::draw_right(&renderer, text, x, y, color, fb),
    }
}

fn mono_align(align: Align) -> Alignment {
    match align {
        Align::Left => Alignment::Left,
        Align::Center => Alignment::Center,
        Align::Right => Alignment::Right,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferris_hal::DeviceModel;

    use crate::framebuffer::Rotation;

    fn black_pixels(fb: &FrameBuffer) -> u32 {
        let (w, h) = fb.size();
        let mut count = 0;
        for y in 0..h {
            for x in 0..w {
                count += u32::from(fb.pixel(x, y));
            }
        }
        count
    }

    #[test]
    fn execute_clears_then_inks_only_the_rectangle() {
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        // Pre-dirty a pixel outside the fill: execute's implicit clear wipes it.
        fb.set_pixel(0, 0, true);
        execute(
            &[Element::Fill {
                x: 10,
                y: 20,
                w: 4,
                h: 3,
            }],
            &mut fb,
        );
        assert!(!fb.pixel(0, 0), "execute clears to white before drawing");
        assert!(fb.pixel(10, 20), "fill corner inked");
        assert!(fb.pixel(13, 22), "fill far corner inked");
        assert!(!fb.pixel(14, 20), "one past the fill stays white");
        assert_eq!(black_pixels(&fb), 4 * 3, "exactly the rect is inked");
    }

    #[test]
    fn text_command_inks_the_framebuffer() {
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &[Element::Text {
                text: Cow::Borrowed("Hi"),
                font: Font::Title,
                align: Align::Left,
                x: 20,
                y: 40,
                color: BinaryColor::On,
            }],
            &mut fb,
        );
        assert!(black_pixels(&fb) > 0, "glyphs put ink on the page");
    }
}
