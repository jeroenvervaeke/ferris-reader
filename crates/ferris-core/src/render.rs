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
use crate::typography::{
    font_renderer, needs_supplement, supplement_renderer, Align, Font, Slant, Weight,
};

/// The four tones an element can paint in — the panel's 4-level grayscale
/// palette, not `embedded_graphics`' 1-bit `BinaryColor`. Screens declare
/// intent (`DarkGray` caption, `LightGray` band) and [`execute`] lowers it per
/// render pass: grays paint *black* in the BW base frame, then the grayscale
/// nudge refresh (see [`ferris_hal::EinkPanel::push_gray_plane`]) lifts them
/// to their level. On a screen with no gray ink nothing changes — one BW pass,
/// exactly as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
    White,
    LightGray,
    DarkGray,
    Black,
}

impl Ink {
    /// Whether this tone needs the grayscale pass (i.e. is not pure B/W).
    #[must_use]
    pub fn is_gray(self) -> bool {
        matches!(self, Ink::LightGray | Ink::DarkGray)
    }

    /// The 1-bit color this ink paints in the given pass. The mapping *is* the
    /// 4-level scheme (mirroring CrossPoint's `renderCharImpl` plane packing):
    /// - **Bw**: grays paint black — the base state the gray drive lifts from;
    /// - **GrayLsb**: flags dark-gray pixels only;
    /// - **GrayMsb**: flags both grays.
    ///
    /// White always maps to `Off`, so white-over-ink knockouts also *unflag*
    /// the pixels they cover in the plane passes.
    fn for_pass(self, pass: RenderPass) -> BinaryColor {
        let on = match pass {
            RenderPass::Bw => self != Ink::White,
            RenderPass::GrayLsb => self == Ink::DarkGray,
            RenderPass::GrayMsb => self.is_gray(),
        };
        if on {
            BinaryColor::On
        } else {
            BinaryColor::Off
        }
    }
}

/// Which frame [`execute`] is painting: the BW base, or one of the two
/// grayscale nudge planes (bit set = "pixel participates in the gray drive").
/// The planes reuse the framebuffer, so a gray present renders the same
/// element list once per pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderPass {
    Bw,
    GrayLsb,
    GrayMsb,
}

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

/// A decoded book image as 4-level gray pixels: one 2-bit level per pixel,
/// row-major, 4 pixels per byte (MSB-first). Levels are quantised luminance —
/// `0` black … `3` white — mapped to [`Ink`] at draw time, so the same buffer
/// renders through all three passes of the gray lowering. Produced by the
/// decode/dither stage ([`crate::book::image`]) and loaded whole by the reader
/// for the images on the visible page.
#[derive(Clone, PartialEq, Eq)]
pub struct GrayImage {
    width: u16,
    height: u16,
    /// Any pixel is level 1 or 2 — presenting this image needs the gray passes.
    /// Derived once at construction so [`uses_gray`] never rescans the buffer.
    has_gray: bool,
    /// Packed rows, `ceil(width / 4)` bytes each.
    bits: alloc::vec::Vec<u8>,
}

impl GrayImage {
    /// Wrap packed 2bpp rows. Returns `None` unless `bits` holds exactly
    /// `row_stride(width) * height` bytes, so a truncated cache file can never
    /// become an out-of-bounds sample.
    #[must_use]
    pub fn new(width: u16, height: u16, bits: alloc::vec::Vec<u8>) -> Option<Self> {
        if bits.len() != Self::stride(width) * height as usize {
            return None;
        }
        let has_gray = bits
            .iter()
            .any(|&byte| (0..4).any(|shift| matches!((byte >> (shift * 2)) & 0b11, 1 | 2)));
        Some(Self {
            width,
            height,
            has_gray,
            bits,
        })
    }

    /// Packed bytes per row for a given pixel width (4 pixels per byte).
    #[must_use]
    pub fn stride(width: u16) -> usize {
        (width as usize).div_ceil(4)
    }

    #[must_use]
    pub fn width(&self) -> u16 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Whether any pixel needs the grayscale pass (level 1 or 2).
    #[must_use]
    pub fn has_gray(&self) -> bool {
        self.has_gray
    }

    /// Heap bytes the pixel buffer holds — the reader budgets its per-page
    /// image cache with this.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bits.len()
    }

    /// Collapse the two gray levels to pure black/white in place — dark gray
    /// (1) becomes black, light gray (2) white — so presenting the image
    /// skips the panel's second (grayscale) refresh entirely. The "B&W"
    /// [`ImageTones`](crate::settings::ImageTones) modes apply this as the
    /// reader loads an image; the cache keeps the 4-tone pixels, so the
    /// setting costs no re-decode. On a Bayer-dithered source the 1/2 mix of
    /// a mid-tone collapses to its black/white checkerboard — i.e. ordinary
    /// two-level dither — and antialiased glyph edges snap to the nearer
    /// extreme.
    pub fn collapse_to_bw(&mut self) {
        self.remap_grays(|level| if level == 1 { 0 } else { 3 });
    }

    /// Collapse both grays to *black* in place — every non-white pixel inks —
    /// so the image renders exactly like the BW base pass of the gray
    /// pipeline, in a single refresh. The right collapse for equation-sized
    /// images: their grays are antialiasing on already-thin strokes, and the
    /// midpoint threshold of [`collapse_to_bw`] erases the light-gray half of
    /// every stroke (measured on device: small formulas became unreadable).
    /// Darkening thickens instead — bold but legible.
    pub fn darken_to_bw(&mut self) {
        self.remap_grays(|_| 0);
    }

    /// Rewrite the two gray levels through `map` (black and white always keep
    /// their level) and clear the gray flag.
    fn remap_grays(&mut self, map: impl Fn(u8) -> u8) {
        if !self.has_gray {
            return;
        }
        for byte in &mut self.bits {
            let mut collapsed = 0u8;
            for field in 0..4 {
                let level = match (*byte >> (field * 2)) & 0b11 {
                    gray @ (1 | 2) => map(gray),
                    keep => keep,
                };
                collapsed |= level << (field * 2);
            }
            *byte = collapsed;
        }
        self.has_gray = false;
    }

    /// The 2-bit level (0 black … 3 white) at `(x, y)`; white outside bounds.
    #[must_use]
    pub fn level(&self, x: u16, y: u16) -> u8 {
        if x >= self.width || y >= self.height {
            return LEVEL_WHITE;
        }
        let idx = y as usize * Self::stride(self.width) + x as usize / 4;
        let shift = (3 - (x as usize % 4)) * 2;
        self.bits
            .get(idx)
            .map_or(LEVEL_WHITE, |byte| (byte >> shift) & 0b11)
    }

    /// The [`Ink`] a level renders as: the 4-level palette in luminance order.
    #[must_use]
    pub fn ink_at(&self, x: u16, y: u16) -> Ink {
        match self.level(x, y) {
            0 => Ink::Black,
            1 => Ink::DarkGray,
            2 => Ink::LightGray,
            _ => Ink::White,
        }
    }
}

/// The 2-bit level for white paper (the clamp value outside an image's bounds).
pub const LEVEL_WHITE: u8 = 3;

/// The scene dump prints elements via `Debug`; a full pixel buffer would bury
/// it, so print the shape and whether the gray passes fire.
impl core::fmt::Debug for GrayImage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "GrayImage({}x{}{})",
            self.width,
            self.height,
            if self.has_gray { " gray" } else { "" }
        )
    }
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
    /// Filled rectangle. `color` is [`Ink::Black`] for the common case —
    /// rules, scrollbars, the home highlight — and [`Ink::White`] to knock
    /// a shape back out of an already-inked region, e.g. the white charging bolt
    /// over the battery's solid fill. The gray tones render through the
    /// grayscale pass.
    Fill {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        color: Ink,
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
        color: Ink,
    },
    /// A 4-level gray image blitted into the box `(x, y, w, h)`, identified by
    /// its cache id. `data` borrows the decoded pixels the reader preloaded for
    /// the visible page; when it is absent (pixels not cached yet, load failed,
    /// or over the page's image budget) `execute` draws a bordered placeholder
    /// of the laid-out size instead, so the page geometry stays truthful.
    Image {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        id: u32,
        data: Option<&'a GrayImage>,
    },
}

/// Paint a screen layout onto the framebuffer: clear to white paper, then draw
/// each element in order. The single bridge from layout to pixels — everything
/// upstream stays testable data. This is the BW base pass; a screen carrying
/// gray ink is additionally lowered into its two nudge planes with
/// [`execute_pass`].
pub fn execute(elements: &[Element<'_>], fb: &mut FrameBuffer) {
    execute_pass(elements, fb, RenderPass::Bw);
}

/// Whether any element paints in a gray tone — i.e. presenting this scene
/// needs the grayscale plane passes after the BW base frame.
#[must_use]
pub fn uses_gray(elements: &[Element<'_>]) -> bool {
    elements.iter().any(|element| match element {
        Element::Fill { color, .. } | Element::Text { color, .. } => color.is_gray(),
        Element::Image { data, .. } => data.is_some_and(|image| image.has_gray()),
        Element::FillRounded { .. } | Element::TabOutline { .. } => false,
    })
}

/// Paint one render pass of a screen layout (see [`RenderPass`]). Every pass
/// clears first — for the plane passes "white" doubles as "unflagged", so the
/// same clear serves both meanings — then lowers each element's [`Ink`]
/// through [`Ink::for_pass`] and draws in order, letting later white/knockout
/// elements unflag pixels exactly as they un-ink them in the base pass.
pub fn execute_pass(elements: &[Element<'_>], fb: &mut FrameBuffer, pass: RenderPass) {
    fb.clear_white();
    for element in elements {
        match element {
            Element::Fill { x, y, w, h, color } => {
                let _ = Rectangle::new(Point::new(*x, *y), Size::new(*w, *h))
                    .into_styled(PrimitiveStyle::with_fill(color.for_pass(pass)))
                    .draw(fb);
            }
            Element::FillRounded { x, y, w, h, radius } => {
                let r = Size::new(*radius, *radius);
                let _ = RoundedRectangle::new(
                    Rectangle::new(Point::new(*x, *y), Size::new(*w, *h)),
                    CornerRadiiBuilder::new().all(r).build(),
                )
                .into_styled(PrimitiveStyle::with_fill(Ink::Black.for_pass(pass)))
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
                    .fill_color(Ink::White.for_pass(pass))
                    .stroke_color(Ink::Black.for_pass(pass))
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
            } => draw_text(
                fb,
                text,
                *font,
                *weight,
                *slant,
                *align,
                *x,
                *y,
                color.for_pass(pass),
            ),
            Element::Image {
                x,
                y,
                w,
                h,
                data: Some(image),
                ..
            } => draw_image(fb, image, *x, *y, *w, *h, pass),
            Element::Image {
                x,
                y,
                w,
                h,
                data: None,
                ..
            } => {
                // No pixels available (not preloaded, load failed, or over the
                // page's image budget): an outlined box of the laid-out size, so
                // pages that reserve image space read correctly on glass.
                let style = PrimitiveStyleBuilder::new()
                    .fill_color(Ink::White.for_pass(pass))
                    .stroke_color(Ink::Black.for_pass(pass))
                    .stroke_width(1)
                    .build();
                let _ = Rectangle::new(Point::new(*x, *y), Size::new(*w, *h))
                    .into_styled(style)
                    .draw(fb);
            }
        }
    }
}

/// Blit a [`GrayImage`] into the box `(x, y, w, h)` for one render pass:
/// nearest-neighbour sample each destination pixel's source level, lower it to
/// this pass's 1-bit colour via [`Ink::for_pass`], and write it. Every pixel of
/// the box is written (white included), so the image region overprints whatever
/// lies under it — and, in the plane passes, unflags what its white covers —
/// exactly like the other filled elements.
fn draw_image(
    fb: &mut FrameBuffer,
    image: &GrayImage,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    pass: RenderPass,
) {
    if w == 0 || h == 0 || image.width() == 0 || image.height() == 0 {
        return;
    }
    for dy in 0..h {
        let py = y + dy as i32;
        if py < 0 {
            continue;
        }
        // Nearest source row for this destination row (dy * src_h / h).
        let sy = ((dy as u64 * image.height() as u64) / h as u64).min(u64::from(image.height() - 1))
            as u16;
        for dx in 0..w {
            let px = x + dx as i32;
            if px < 0 {
                continue;
            }
            let sx = ((dx as u64 * image.width() as u64) / w as u64)
                .min(u64::from(image.width() - 1)) as u16;
            let color = image.ink_at(sx, sy).for_pass(pass);
            fb.set_pixel(px as u32, py as u32, color == BinaryColor::On);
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
    // A line carrying glyphs past Latin-1 (em dash, curly quotes, Greek…)
    // interleaves the primary face with the reading roles' supplement face
    // (see `typography::supplement_renderer`); everything else takes the
    // single-face fast path.
    if text.chars().any(needs_supplement) {
        if let Some(supplement) = supplement_renderer(font, weight, slant) {
            let supplement = supplement.with_ignore_unknown_chars(true);
            draw_mixed(
                fb,
                &renderer,
                &supplement,
                text,
                align,
                Point::new(x, y),
                color,
            );
            return;
        }
    }
    match align {
        Align::Left => draw_left(&renderer, text, x, y, color, fb),
        Align::Center => draw_centered(&renderer, text, x, y, color, fb),
        Align::Right => draw_right(&renderer, text, x, y, color, fb),
    }
}

/// Draw a line that mixes primary-face and supplement-face glyphs: split it
/// into single-face runs at every coverage boundary and lay the runs out
/// left-to-right, each starting where the previous one's advance ended. Both
/// faces share the vertical header metrics (the generator clones them), so
/// `VerticalPosition::Center` lands every run on the same baseline.
fn draw_mixed(
    fb: &mut FrameBuffer,
    primary: &FontRenderer,
    supplement: &FontRenderer,
    text: &str,
    align: Align,
    anchor: Point,
    color: BinaryColor,
) {
    let face = |run: &str| {
        if run.chars().next().is_some_and(needs_supplement) {
            supplement
        } else {
            primary
        }
    };
    let run_width = |run: &str| -> i32 {
        face(run)
            .get_rendered_dimensions(run, Point::zero(), VerticalPosition::Center)
            .map_or(0, |d| d.advance.x.max(0))
    };

    // Alignment needs the whole line's width before anything is placed; both
    // faces measure advances the same way `typography::text_width_styled`
    // does, so layout and paint agree.
    let total: i32 = face_runs(text).map(run_width).sum();
    let mut pen = match align {
        Align::Left => anchor.x,
        Align::Center => anchor.x - total / 2,
        Align::Right => anchor.x - total,
    };
    for run in face_runs(text) {
        draw_left(face(run), run, pen, anchor.y, color, fb);
        pen += run_width(run);
    }
}

/// Split `text` into maximal runs whose characters all resolve to the same
/// face (see [`needs_supplement`]).
fn face_runs(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    core::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let in_supplement = needs_supplement(first);
        let end = rest
            .find(|c: char| needs_supplement(c) != in_supplement)
            .unwrap_or(rest.len());
        let (run, tail) = rest.split_at(end);
        rest = tail;
        Some(run)
    })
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
    fn ink_pass_mapping_is_the_4_level_scheme() {
        // BW base: everything but white paints black (grays included — the
        // gray drive lifts them from black).
        for (ink, on) in [
            (Ink::White, false),
            (Ink::LightGray, true),
            (Ink::DarkGray, true),
            (Ink::Black, true),
        ] {
            assert_eq!(
                ink.for_pass(RenderPass::Bw) == BinaryColor::On,
                on,
                "{ink:?} in Bw"
            );
        }
        // LSB plane flags dark gray only; MSB flags both grays; black/white
        // never flag (they keep their base state).
        for (ink, lsb, msb) in [
            (Ink::White, false, false),
            (Ink::LightGray, false, true),
            (Ink::DarkGray, true, true),
            (Ink::Black, false, false),
        ] {
            assert_eq!(
                ink.for_pass(RenderPass::GrayLsb) == BinaryColor::On,
                lsb,
                "{ink:?} in GrayLsb"
            );
            assert_eq!(
                ink.for_pass(RenderPass::GrayMsb) == BinaryColor::On,
                msb,
                "{ink:?} in GrayMsb"
            );
        }
    }

    #[test]
    fn uses_gray_spots_gray_ink_and_only_gray_ink() {
        let black = Element::Fill {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            color: Ink::Black,
        };
        let gray = Element::Fill {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            color: Ink::LightGray,
        };
        assert!(!uses_gray(core::slice::from_ref(&black)));
        assert!(uses_gray(&[black, gray]));
    }

    #[test]
    fn gray_plane_passes_flag_grays_and_knock_out_overpainted_text() {
        // A dark-gray band with white text over it: the LSB plane must flag
        // the band but not the glyph pixels (white unflags what it covers).
        let elements = [
            Element::Fill {
                x: 0,
                y: 0,
                w: 200,
                h: 60,
                color: Ink::DarkGray,
            },
            Element::Text {
                text: Cow::Borrowed("knockout"),
                font: Font::Body,
                weight: Weight::Regular,
                slant: Slant::Regular,
                align: Align::Left,
                x: 20,
                y: 30,
                color: Ink::White,
            },
        ];
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute_pass(&elements, &mut fb, RenderPass::GrayLsb);
        let lsb_flags = black_pixels(&fb);
        assert!(lsb_flags > 0, "the dark-gray band flags the LSB plane");
        assert!(
            lsb_flags < 200 * 60,
            "the white glyphs unflag pixels inside the band"
        );
        // The same scene in the MSB pass flags the identical set (dark gray
        // flags both planes; nothing light-gray here).
        execute_pass(&elements, &mut fb, RenderPass::GrayMsb);
        assert_eq!(black_pixels(&fb), lsb_flags);
        // And in the BW base the band paints black, so the gray drive has its
        // black starting state.
        execute(&elements, &mut fb);
        assert_eq!(
            black_pixels(&fb),
            lsb_flags,
            "grays render black in the base"
        );
    }

    #[test]
    fn light_gray_flags_msb_but_not_lsb() {
        let elements = [Element::Fill {
            x: 5,
            y: 5,
            w: 10,
            h: 10,
            color: Ink::LightGray,
        }];
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute_pass(&elements, &mut fb, RenderPass::GrayLsb);
        assert_eq!(
            black_pixels(&fb),
            0,
            "light gray stays out of the LSB plane"
        );
        execute_pass(&elements, &mut fb, RenderPass::GrayMsb);
        assert_eq!(black_pixels(&fb), 100, "light gray fills the MSB plane");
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
                color: Ink::Black,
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
                color: Ink::Black,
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
        // Rendering each and asserting ink proves the coverage on the host,
        // standing in for the on-glass check.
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
                    color: Ink::Black,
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
    fn reading_faces_ink_general_punctuation_and_greek() {
        use crate::typography::ReadSize;
        // Em dashes, curly quotes, ellipses and Greek come from the
        // supplement face (see `typography::supplement_renderer`); they used
        // to render blank. Assert every one of them puts ink on the page in
        // both the body and heading reading roles.
        for font in [
            Font::Reading(ReadSize::Large),
            Font::ReadingHeading(ReadSize::Large),
        ] {
            for ch in [
                '\u{2014}', '\u{2013}', '\u{2018}', '\u{201D}', '\u{2026}', 'α', 'Ω', 'δ',
            ] {
                let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
                let mut buf = [0u8; 4];
                execute(
                    &[Element::Text {
                        text: Cow::Owned(ch.encode_utf8(&mut buf).into()),
                        font,
                        weight: Weight::Regular,
                        slant: Slant::Regular,
                        align: Align::Left,
                        x: 40,
                        y: 60,
                        color: Ink::Black,
                    }],
                    &mut fb,
                );
                assert!(
                    black_pixels(&fb) > 0,
                    "supplement glyph U+{:04X} rendered blank in {font:?}",
                    ch as u32
                );
            }
        }
    }

    #[test]
    fn mixed_line_lays_supplement_runs_out_along_the_pen() {
        use crate::typography::ReadSize;
        // "a—b" must ink strictly more than "ab" (the dash is real ink) and
        // extend further right (the pen advances across the supplement run
        // instead of overprinting the next word on top of it).
        let draw = |text: &'static str| {
            let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
            execute(
                &[Element::Text {
                    text: Cow::Borrowed(text),
                    font: Font::Reading(ReadSize::Large),
                    weight: Weight::Regular,
                    slant: Slant::Regular,
                    align: Align::Left,
                    x: 20,
                    y: 60,
                    color: Ink::Black,
                }],
                &mut fb,
            );
            let geometry = DeviceModel::X4.geometry();
            let rightmost = (0..geometry.width)
                .rev()
                .find(|&x| (0..geometry.height).any(|y| fb.pixel(x, y)));
            (black_pixels(&fb), rightmost)
        };
        let (plain_ink, plain_right) = draw("ab");
        let (mixed_ink, mixed_right) = draw("a\u{2014}b");
        assert!(mixed_ink > plain_ink, "the em dash contributes ink");
        assert!(
            mixed_right > plain_right,
            "the pen advances past the supplement run"
        );
    }

    #[test]
    fn mixed_line_centers_like_its_left_aligned_twin() {
        use crate::typography::ReadSize;
        // Centering a mixed line offsets it by half its total width; the same
        // glyphs must land, just shifted — equal ink proves nothing clipped
        // or overprinted.
        let ink = |align, x| {
            let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
            execute(
                &[Element::Text {
                    text: Cow::Borrowed("a \u{2018}β\u{2019} b"),
                    font: Font::Reading(ReadSize::Medium),
                    weight: Weight::Regular,
                    slant: Slant::Regular,
                    align,
                    x,
                    y: 60,
                    color: Ink::Black,
                }],
                &mut fb,
            );
            black_pixels(&fb)
        };
        let left = ink(Align::Left, 40);
        let centered = ink(Align::Center, 120);
        assert!(left > 0);
        assert_eq!(left, centered);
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
                    color: Ink::Black,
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
    fn image_without_data_draws_a_placeholder_border_of_its_size() {
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &[Element::Image {
                x: 10,
                y: 10,
                w: 20,
                h: 12,
                id: 7,
                data: None,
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

    /// A 4x1 image holding all four levels in order: black, dark, light, white.
    fn four_level_strip() -> GrayImage {
        // Packed MSB-first: levels 0,1,2,3 -> 0b00_01_10_11.
        GrayImage::new(4, 1, alloc::vec![0b0001_1011]).expect("well-sized")
    }

    #[test]
    fn gray_image_levels_unpack_in_msb_first_order() {
        let img = four_level_strip();
        assert_eq!(
            (0..4)
                .map(|x| img.level(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![0, 1, 2, 3]
        );
        // Out of bounds clamps to white paper.
        assert_eq!(img.level(4, 0), LEVEL_WHITE);
        assert_eq!(img.level(0, 1), LEVEL_WHITE);
    }

    #[test]
    fn gray_image_rejects_a_wrong_sized_buffer() {
        assert!(GrayImage::new(4, 2, alloc::vec![0u8; 1]).is_none());
        assert!(
            GrayImage::new(5, 1, alloc::vec![0u8; 1]).is_none(),
            "5px needs 2 bytes"
        );
        assert!(GrayImage::new(5, 1, alloc::vec![0u8; 2]).is_some());
    }

    #[test]
    fn gray_image_detects_gray_levels_once() {
        let bw = GrayImage::new(4, 1, alloc::vec![0b0000_1111]).expect("bw"); // black,black,white,white
        assert!(!bw.has_gray());
        assert!(four_level_strip().has_gray());
    }

    #[test]
    fn collapse_to_bw_snaps_grays_to_the_nearer_extreme() {
        let mut img = four_level_strip();
        img.collapse_to_bw();
        assert!(!img.has_gray(), "no gray pass needed after the collapse");
        assert_eq!(
            (0..4)
                .map(|x| img.level(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![0, 0, 3, 3],
            "black stays, dark gray -> black, light gray -> white, white stays"
        );
    }

    #[test]
    fn darken_to_bw_inks_both_grays() {
        let mut img = four_level_strip();
        img.darken_to_bw();
        assert!(!img.has_gray(), "no gray pass needed after darkening");
        assert_eq!(
            (0..4)
                .map(|x| img.level(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![0, 0, 0, 3],
            "black stays, both grays ink to black, white stays"
        );
    }

    #[test]
    fn collapse_to_bw_leaves_a_bw_image_untouched() {
        let mut bw = GrayImage::new(4, 1, alloc::vec![0b0000_1111]).expect("bw");
        let before: alloc::vec::Vec<u8> = (0..4).map(|x| bw.level(x, 0)).collect();
        bw.collapse_to_bw();
        assert!(!bw.has_gray());
        assert_eq!(
            (0..4)
                .map(|x| bw.level(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            before
        );
    }

    #[test]
    fn image_with_data_blits_each_level_through_the_pass_scheme() {
        let img = four_level_strip();
        let element = [Element::Image {
            x: 0,
            y: 0,
            w: 4,
            h: 1,
            id: 1,
            data: Some(&img),
        }];
        // BW base: black + both grays ink; white does not.
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(&element, &mut fb);
        assert_eq!(
            (0..4)
                .map(|x| fb.pixel(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![true, true, true, false]
        );
        // LSB plane: dark gray only.
        execute_pass(&element, &mut fb, RenderPass::GrayLsb);
        assert_eq!(
            (0..4)
                .map(|x| fb.pixel(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![false, true, false, false]
        );
        // MSB plane: both grays.
        execute_pass(&element, &mut fb, RenderPass::GrayMsb);
        assert_eq!(
            (0..4)
                .map(|x| fb.pixel(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![false, true, true, false]
        );
    }

    #[test]
    fn image_blit_scales_down_by_nearest_sampling() {
        // An 8x2 image, left half black, right half white, drawn into 4x1:
        // the samples must keep the halves.
        let mut bits = alloc::vec::Vec::new();
        for _ in 0..2 {
            bits.push(0b0000_0000); // 4 black
            bits.push(0b1111_1111); // 4 white
        }
        let img = GrayImage::new(8, 2, bits).expect("sized");
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &[Element::Image {
                x: 0,
                y: 0,
                w: 4,
                h: 1,
                id: 1,
                data: Some(&img),
            }],
            &mut fb,
        );
        assert_eq!(
            (0..4)
                .map(|x| fb.pixel(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![true, true, false, false]
        );
    }

    #[test]
    fn image_white_pixels_knock_out_what_they_cover() {
        // A white image over a black fill must whiten (and unflag) its region.
        let img = GrayImage::new(4, 1, alloc::vec![0b1111_1111]).expect("white");
        let elements = [
            Element::Fill {
                x: 0,
                y: 0,
                w: 8,
                h: 1,
                color: Ink::Black,
            },
            Element::Image {
                x: 0,
                y: 0,
                w: 4,
                h: 1,
                id: 1,
                data: Some(&img),
            },
        ];
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(&elements, &mut fb);
        assert!(!fb.pixel(0, 0), "white image pixel knocks out the fill");
        assert!(fb.pixel(4, 0), "the fill outside the image stays black");
    }

    #[test]
    fn uses_gray_spots_a_gray_image_and_ignores_a_bw_one() {
        let gray = four_level_strip();
        let bw = GrayImage::new(4, 1, alloc::vec![0b0000_1111]).expect("bw");
        let element = |data| Element::Image {
            x: 0,
            y: 0,
            w: 4,
            h: 1,
            id: 1,
            data,
        };
        assert!(uses_gray(&[element(Some(&gray))]));
        assert!(!uses_gray(&[element(Some(&bw))]));
        assert!(!uses_gray(&[element(None)]), "a placeholder is pure BW");
    }
}
