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
    CornerRadii, CornerRadiiBuilder, PrimitiveStyle, PrimitiveStyleBuilder, Rectangle,
    RoundedRectangle,
};
use embedded_graphics::text::{Alignment, Text};
use ferris_hal::DeviceModel;
use u8g2_fonts::types::{FontColor, HorizontalAlignment, VerticalPosition};
use u8g2_fonts::FontRenderer;

use crate::framebuffer::FrameBuffer;
use crate::typography::{font_renderer, Align, Font, Slant, Weight};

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

/// Which two corners of a [`Element::TabOutline`] are rounded — the side its
/// rounded cap faces (the opposite, flat side sits flush on a screen edge).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundedCorners {
    Top,
    Left,
    Right,
    /// All four corners — a plain rounded rectangle (the clock setter's inactive
    /// digit box, matching the filled active one).
    All,
}

/// One element of a screen layout, positioned in logical (rotation-aware)
/// pixels. The screen is cleared to white paper before any element draws, so
/// there is no explicit clear element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Element<'a> {
    /// Filled rectangle. `color` is `On` (black ink) for the common case —
    /// rules, scrollbars, the home highlight — and `Off` (white paper) to knock
    /// a shape back out of an already-inked region, e.g. the white charging bolt
    /// over the battery's solid fill.
    Fill {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        color: BinaryColor,
    },
    /// Filled black rounded rectangle — the list-row selection highlight.
    FillRounded {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        radius: u32,
    },
    /// White-filled, black-outlined rectangle with one *side's* corners rounded
    /// (`corners`): a tab rising out of a screen edge, its flat side drawn one
    /// pixel past that edge so no line shows. `Top` is the button sheet (rises
    /// from the bottom); `Left`/`Right` are the clock setter's `-`/`+` buttons
    /// (rise from the side edges, rounded cap facing inward).
    TabOutline {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        radius: u32,
        corners: RoundedCorners,
    },
    /// Text anchored at `(x, y)`. For the u8g2 roles `y` is the vertical
    /// *center*; for [`Font::Mono`] it is the text baseline (matching how
    /// `embedded_graphics` and `u8g2-fonts` respectively anchor) — the same
    /// meaning the direct draw helpers already gave each. `slant` only affects
    /// the reading roles, which have italic faces; UI text draws upright.
    Text {
        text: Cow<'a, str>,
        font: Font,
        weight: Weight,
        slant: Slant,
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
            Element::Fill { x, y, w, h, color } => {
                let _ = Rectangle::new(Point::new(*x, *y), Size::new(*w, *h))
                    .into_styled(PrimitiveStyle::with_fill(*color))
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
            Element::TabOutline {
                x,
                y,
                w,
                h,
                radius,
                corners,
            } => {
                let style = PrimitiveStyleBuilder::new()
                    .fill_color(BinaryColor::Off)
                    .stroke_color(BinaryColor::On)
                    .stroke_width(1)
                    .build();
                let _ = RoundedRectangle::new(
                    Rectangle::new(Point::new(*x, *y), Size::new(*w, *h)),
                    rounded_side(*radius, *corners),
                )
                .into_styled(style)
                .draw(fb);
            }
            Element::Text {
                text,
                font,
                weight,
                slant,
                align,
                x,
                y,
                color,
            } => draw_text(fb, text, *font, *weight, *slant, *align, *x, *y, *color),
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

#[allow(clippy::too_many_arguments)]
fn draw_text(
    fb: &mut FrameBuffer,
    text: &str,
    font: Font,
    weight: Weight,
    slant: Slant,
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
    let renderer = font_renderer(font, weight, slant);
    match align {
        Align::Left => draw_left(&renderer, text, x, y, color, fb),
        Align::Center => draw_centered(&renderer, text, x, y, color, fb),
        Align::Right => draw_right(&renderer, text, x, y, color, fb),
    }
}

/// Corner radii that round only one side of a tab (see [`RoundedCorners`]).
fn rounded_side(radius: u32, corners: RoundedCorners) -> CornerRadii {
    let r = Size::new(radius, radius);
    let builder = CornerRadiiBuilder::new();
    match corners {
        RoundedCorners::Top => builder.top_left(r).top_right(r),
        RoundedCorners::Left => builder.top_left(r).bottom_left(r),
        RoundedCorners::Right => builder.top_right(r).bottom_right(r),
        RoundedCorners::All => builder.all(r),
    }
    .build()
}

fn mono_align(align: Align) -> Alignment {
    match align {
        Align::Left => Alignment::Left,
        Align::Center => Alignment::Center,
        Align::Right => Alignment::Right,
    }
}

/// Draw left-aligned text with its vertical center at `y`.
fn draw_left(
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
fn draw_right(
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
fn draw_centered(
    font: &FontRenderer,
    text: &str,
    center_x: i32,
    y: i32,
    color: BinaryColor,
    fb: &mut FrameBuffer,
) {
    // Rendering is infallible on our framebuffer (Error = Infallible); the only
    // failure is a glyph missing from the font, which we ignore like the
    // embedded-graphics draw calls elsewhere.
    let _ = font.render_aligned(
        text,
        Point::new(center_x, y),
        VerticalPosition::Center,
        HorizontalAlignment::Center,
        FontColor::Transparent(color),
        fb,
    );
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
                color: BinaryColor::On,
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
                slant: Slant::Regular,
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
    fn reading_face_covers_latin1_accented_text() {
        use crate::typography::ReadSize;
        // The reading face (`_tf` Luxi) must render accented Western-European
        // letters, which the entity decoder and UTF-8 text both produce.
        // (General Punctuation — em dash, curly quotes — is absent from every
        // u8g2 face, a separate pre-existing limitation, so it isn't asserted
        // here.) Rendering each and asserting ink proves the coverage on the
        // host, standing in for the on-glass check.
        for ch in ['é', 'ñ', 'ü', 'ç', 'à', 'ö'] {
            let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
            let mut buf = [0u8; 4];
            execute(
                &[Element::Text {
                    text: Cow::Owned(ch.encode_utf8(&mut buf).into()),
                    font: Font::Reading(ReadSize::Large),
                    weight: Weight::Regular,
                    slant: Slant::Regular,
                    align: Align::Left,
                    x: 40,
                    y: 60,
                    color: BinaryColor::On,
                }],
                &mut fb,
            );
            assert!(
                black_pixels(&fb) > 0,
                "reading face is missing accented glyph U+{:04X}",
                ch as u32
            );
        }
    }

    #[test]
    fn reading_italic_face_renders_distinctly_from_upright() {
        use crate::typography::ReadSize;
        // The italic Luxi face must actually draw a different shape than upright
        // (a real italic, not a fallback to the regular face) — assert the inked
        // pixels differ for the same word.
        let ink = |slant| {
            let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
            execute(
                &[Element::Text {
                    text: Cow::Borrowed("emphasis"),
                    font: Font::Reading(ReadSize::Large),
                    weight: Weight::Regular,
                    slant,
                    align: Align::Left,
                    x: 40,
                    y: 60,
                    color: BinaryColor::On,
                }],
                &mut fb,
            );
            black_pixels(&fb)
        };
        assert!(ink(Slant::Regular) > 0 && ink(Slant::Italic) > 0);
        assert_ne!(
            ink(Slant::Regular),
            ink(Slant::Italic),
            "italic must draw a distinct face, not fall back to upright"
        );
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
}
