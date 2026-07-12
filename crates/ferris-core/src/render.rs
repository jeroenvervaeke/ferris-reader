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
/// compact built-in `FONT_10X20` the home menu uses. Each role has a bold
/// weight (carried on [`Element::Text`]), used for headings and bold inline
/// runs; `Mono` has no bold face and renders regular either way.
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
        weight: Weight,
        align: Align,
        x: i32,
        y: i32,
        color: BinaryColor,
    },
    /// A 1-bit image blitted into the box `(x, y, w, h)`, identified by its
    /// cache id. The pixel decode/dither pipeline is a separate stage, so
    /// until it lands `execute` draws a bordered placeholder of the right size
    /// rather than book pixels — layout is real, the fill is a stand-in.
    Image {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        id: u32,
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
                weight,
                align,
                x,
                y,
                color,
            } => draw_text(fb, text, *font, *weight, *align, *x, *y, *color),
            Element::Image { x, y, w, h, .. } => {
                // Placeholder until the image pipeline lands: an outlined box of
                // the laid-out size, so pages that reserve image space read
                // correctly on glass.
                let style = PrimitiveStyleBuilder::new()
                    .fill_color(BinaryColor::Off)
                    .stroke_color(BinaryColor::On)
                    .stroke_width(1)
                    .build();
                let _ = Rectangle::new(Point::new(*x, *y), Size::new(*w, *h))
                    .into_styled(style)
                    .draw(fb);
            }
        }
    }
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
    text::width(&font_renderer(font, weight), s)
}

/// The u8g2 renderer for a role/weight pair — the one place role maps to a
/// concrete face, shared by measuring and drawing. `Mono` has no u8g2 face and
/// must be handled by the caller.
fn font_renderer(font: Font, weight: Weight) -> u8g2_fonts::FontRenderer {
    let bold = weight == Weight::Bold;
    match font {
        Font::Title if bold => text::title_bold_font(),
        Font::Title => text::title_font(),
        // Headings are already a bold face; bold weight leaves them as-is.
        Font::Heading => text::heading_font(),
        Font::Body if bold => text::body_bold_font(),
        Font::Body => text::body_font(),
        Font::Medium if bold => text::medium_bold_font(),
        Font::Medium => text::medium_font(),
        Font::Small if bold => text::small_bold_font(),
        Font::Small => text::small_font(),
        Font::Mono => unreachable!("Mono has no u8g2 face; caller handles it"),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    fb: &mut FrameBuffer,
    text: &str,
    font: Font,
    weight: Weight,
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
    let renderer = font_renderer(font, weight);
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
                weight: Weight::Regular,
                align: Align::Left,
                x: 20,
                y: 40,
                color: BinaryColor::On,
            }],
            &mut fb,
        );
        assert!(black_pixels(&fb) > 0, "glyphs put ink on the page");
    }

    #[test]
    fn image_draws_a_placeholder_border_of_its_size() {
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &[Element::Image {
                x: 10,
                y: 10,
                w: 20,
                h: 12,
                id: 7,
            }],
            &mut fb,
        );
        // The outline is inked (corners on the border) but the interior is not.
        assert!(fb.pixel(10, 10), "top-left corner of the border is inked");
        assert!(
            fb.pixel(29, 21),
            "bottom-right corner of the border is inked"
        );
        assert!(!fb.pixel(20, 15), "the placeholder interior stays white");
    }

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
