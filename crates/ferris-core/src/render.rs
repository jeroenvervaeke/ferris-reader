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

use ferris_hal::Storage;

use crate::book::image::BandImage;
use crate::doc::ImageId;
use crate::framebuffer::FrameBuffer;
use crate::typography::{
    aa_font, char_width, font_renderer, needs_supplement, supplement_renderer, text_width_styled,
    AaFont, Align, Font, Slant, Weight,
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
    pub const fn is_gray(self) -> bool {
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
    const fn for_pass(self, pass: RenderPass) -> BinaryColor {
        let on = match pass {
            RenderPass::Bw => !matches!(self, Ink::White),
            RenderPass::GrayLsb => matches!(self, Ink::DarkGray),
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

impl RenderPass {
    /// [`Ink::for_pass`] precomputed over the whole 4-level palette, indexed
    /// by 2-bit pixel level (0 black … 3 white): hoists the level→ink→pass
    /// lowering out of the per-pixel image/glyph blit loops, where `pass` is
    /// invariant for the entire element list.
    const fn level_on(self) -> [bool; 4] {
        [
            matches!(ink_for_level(0).for_pass(self), BinaryColor::On),
            matches!(ink_for_level(1).for_pass(self), BinaryColor::On),
            matches!(ink_for_level(2).for_pass(self), BinaryColor::On),
            matches!(ink_for_level(3).for_pass(self), BinaryColor::On),
        ]
    }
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
        let has_gray = bits.iter().copied().any(packed_byte_has_gray);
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
        self.apply_tone(ToneMap::Collapse);
    }

    /// Collapse both grays to *black* in place — every non-white pixel inks —
    /// so the image renders exactly like the BW base pass of the gray
    /// pipeline, in a single refresh. The right collapse for equation-sized
    /// images: their grays are antialiasing on already-thin strokes, and the
    /// midpoint threshold of [`collapse_to_bw`] erases the light-gray half of
    /// every stroke (measured on device: small formulas became unreadable).
    /// Darkening thickens instead — bold but legible.
    pub fn darken_to_bw(&mut self) {
        self.apply_tone(ToneMap::Darken);
    }

    /// Rewrite the pixels through `tone` in place (see [`ToneMap`]) and clear
    /// the gray flag — the resident-image side of the image-tones setting.
    pub fn apply_tone(&mut self, tone: ToneMap) {
        if tone == ToneMap::Keep || !self.has_gray {
            return;
        }
        tone.apply(&mut self.bits);
        self.has_gray = false;
    }

    /// One packed row of pixels, or `None` past the bottom edge.
    pub(crate) fn row(&self, y: u16) -> Option<&[u8]> {
        let stride = Self::stride(self.width);
        let start = y as usize * stride;
        self.bits.get(start..start + stride)
    }

    /// The 2-bit level (0 black … 3 white) at `(x, y)`; white outside bounds.
    #[must_use]
    pub fn level(&self, x: u16, y: u16) -> u8 {
        if x >= self.width || y >= self.height {
            return LEVEL_WHITE;
        }
        self.row(y)
            .map_or(LEVEL_WHITE, |row| packed_row_level(row, x))
    }

    /// The [`Ink`] a level renders as: the 4-level palette in luminance order.
    #[must_use]
    pub fn ink_at(&self, x: u16, y: u16) -> Ink {
        ink_for_level(self.level(x, y))
    }
}

/// How an image's two gray levels are rewritten for the image-tones setting —
/// shared by the resident path ([`GrayImage::apply_tone`], once at load) and
/// the banded path ([`BandImage`], per band read), so both render identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToneMap {
    /// Keep all four levels (the grayscale passes lift them on the glass).
    Keep,
    /// Threshold: dark gray → black, light gray → white.
    Collapse,
    /// Ink both grays black (thin-stroke equation images).
    Darken,
}

impl ToneMap {
    /// Remap every pixel of the packed 2bpp `bytes` in place (black and white
    /// always keep their level). `Keep` touches nothing. Each variant runs its
    /// own loop over a `const fn` byte remap with constant gray targets, so
    /// the per-pixel work compiles to straight-line bit ops — no per-byte
    /// dispatch, no indirect call.
    pub fn apply(self, bytes: &mut [u8]) {
        match self {
            ToneMap::Keep => {}
            ToneMap::Collapse => {
                for byte in bytes {
                    *byte = remap_grays(*byte, 0, 3);
                }
            }
            ToneMap::Darken => {
                for byte in bytes {
                    *byte = remap_grays(*byte, 0, 0);
                }
            }
        }
    }
}

/// One packed 2bpp byte with its dark-gray (1) fields rewritten to `dark_to`
/// and light-gray (2) fields to `light_to`; black and white keep their level.
const fn remap_grays(byte: u8, dark_to: u8, light_to: u8) -> u8 {
    let mut remapped = 0u8;
    let mut field = 0;
    while field < 4 {
        let level = match (byte >> (field * 2)) & 0b11 {
            1 => dark_to,
            2 => light_to,
            keep => keep,
        };
        remapped |= level << (field * 2);
        field += 1;
    }
    remapped
}

/// Whether any of a packed byte's 4 pixels is a gray level (1 or 2) — exactly
/// the fields whose two bits differ (`01`/`10`), tested branch-free since this
/// scans the whole pixel buffer at [`GrayImage::new`].
pub(crate) const fn packed_byte_has_gray(byte: u8) -> bool {
    ((byte >> 1) ^ byte) & 0b0101_0101 != 0
}

/// The 2-bit level of pixel `x` within one packed 2bpp row (MSB-first, 4
/// pixels per byte); white past the row's end.
#[must_use]
pub(crate) fn packed_row_level(row: &[u8], x: u16) -> u8 {
    let shift = (3 - (x as usize % 4)) * 2;
    row.get(x as usize / 4)
        .map_or(LEVEL_WHITE, |byte| (byte >> shift) & 0b11)
}

/// The [`Ink`] a 2-bit level renders as.
#[must_use]
pub(crate) const fn ink_for_level(level: u8) -> Ink {
    match level {
        0 => Ink::Black,
        1 => Ink::DarkGray,
        2 => Ink::LightGray,
        _ => Ink::White,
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

/// Small outline icon used by Library rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryIconKind {
    Folder,
    Document,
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
    /// One-pixel 50% black dither. It reads as a gray hairline without
    /// triggering the panel's expensive grayscale refresh.
    DitherLine { x: i32, y: i32, w: u32 },
    /// One or more vertically-stippled blockquote bars. Grouped so nested
    /// quotes still consume one fixed scene element.
    QuoteBars {
        x: i32,
        y: i32,
        h: u32,
        count: u8,
        step: u16,
    },
    /// All borders for one visual table line. Grouping them keeps dense tables
    /// inside the fixed scene-element budget without changing their pixels.
    TableBorders {
        xs: [u16; 9],
        count: u8,
        y: i32,
        h: u16,
        top: bool,
        bottom: bool,
    },
    /// A grouped 20px Library icon, kept as one scene element on dense pages.
    EntryIcon {
        x: i32,
        y: i32,
        kind: EntryIconKind,
        color: Ink,
    },
    /// A grouped outline and proportional fill for a Recent Books row.
    ProgressBar {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        percent: u8,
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
    /// its cache id. `data` names where the pixels come from (see
    /// [`ImageData`]); when they are missing (not decoded yet, or the load
    /// failed) `execute` draws a bordered placeholder of the laid-out size
    /// instead, so the page geometry stays truthful.
    Image {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        id: ImageId,
        data: ImageData<'a>,
    },
}

/// Where an [`Element::Image`]'s pixels come from at draw time.
///
/// Small images ride resident in the reader's page cache and blit from RAM;
/// an image too large for that budget is *banded* — `execute` reads it from
/// its `.fim` cache file one bounded strip of rows at a time, so no draw ever
/// needs an allocation proportional to the image (a full-page cover is ~85 KB
/// contiguous, which a post-decode fragmented heap simply does not have; #57).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageData<'a> {
    /// No pixels available — draws the bordered placeholder box.
    Missing,
    /// Bounded XHTML fallback text shown inside the image box.
    Alt(&'a str),
    /// Compile-time B/W pixels stored in flash, such as UI artwork.
    Static(StaticBwImage),
    /// Decoded pixels resident in RAM (the reader's page-image cache).
    Resident(&'a GrayImage),
    /// Pixels banded straight from the `.fim` file at draw time.
    Banded(&'a BandImage),
}

impl ImageData<'_> {
    /// Whether the draw falls back to the placeholder box.
    #[must_use]
    pub fn is_missing(&self) -> bool {
        matches!(self, ImageData::Missing)
    }

    /// Whether drawing these pixels needs the grayscale passes.
    #[must_use]
    pub fn has_gray(&self) -> bool {
        match self {
            ImageData::Missing | ImageData::Alt(_) | ImageData::Static(_) => false,
            ImageData::Resident(image) => image.has_gray(),
            ImageData::Banded(band) => band.has_gray(),
        }
    }
}

/// Packed 2bpp black/white pixels borrowed directly from firmware flash.
///
/// Each byte carries four pixels, MSB-first, using level 0 for black and 3 for
/// white—the same layout as [`GrayImage`] without its heap-owned buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StaticBwImage {
    width: u16,
    height: u16,
    bits: &'static [u8],
    outlined_on_dark: bool,
}

impl StaticBwImage {
    #[must_use]
    pub const fn new(width: u16, height: u16, bits: &'static [u8]) -> Self {
        assert!(bits.len() == (width as usize).div_ceil(4) * height as usize);
        let mut rest = bits;
        while let [byte, tail @ ..] = rest {
            assert!((*byte & 0xaa) >> 1 == *byte & 0x55);
            rest = tail;
        }
        Self {
            width,
            height,
            bits,
            outlined_on_dark: false,
        }
    }

    /// Keep the image's normal black pixels and add a white two-pixel halo,
    /// including beyond tightly cropped edges, while leaving distant white
    /// paper transparent over a dark background.
    #[must_use]
    pub const fn outlined_on_dark(mut self) -> Self {
        self.outlined_on_dark = true;
        self
    }

    #[must_use]
    pub const fn width(self) -> u16 {
        self.width
    }

    #[must_use]
    pub const fn height(self) -> u16 {
        self.height
    }
}

impl core::fmt::Debug for StaticBwImage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "StaticBwImage({}x{})", self.width, self.height)
    }
}

/// Paint a screen layout onto the framebuffer: clear to white paper, then draw
/// each element in order. The single bridge from layout to pixels — everything
/// upstream stays testable data. This is the BW base pass; a screen carrying
/// gray ink is additionally lowered into its two nudge planes with
/// [`execute_pass`]. `storage` and `scratch` are only touched for banded
/// images ([`ImageData::Banded`]) — every other element paints from the scene
/// alone. `scratch` is the caller's reusable band buffer (the app's
/// session-lifetime [`warm_band_scratch`]); passing it in is what keeps a
/// banded present allocation-free.
pub fn execute(
    elements: &[Element<'_>],
    fb: &mut FrameBuffer,
    storage: &mut dyn Storage,
    scratch: &mut alloc::vec::Vec<u8>,
) -> bool {
    execute_with_text_aa(elements, fb, storage, scratch, false)
}

pub(crate) fn execute_with_text_aa(
    elements: &[Element<'_>],
    fb: &mut FrameBuffer,
    storage: &mut dyn Storage,
    scratch: &mut alloc::vec::Vec<u8>,
    text_antialias: bool,
) -> bool {
    crate::profile_scope!(RenderExecute);
    execute_pass_with_text_aa(
        elements,
        fb,
        RenderPass::Bw,
        storage,
        scratch,
        text_antialias,
    )
}

/// The session-lifetime scratch buffer for banded image draws, carved while
/// the heap is whole (boot) so no render pass ever has to allocate it against
/// a fragmented heap — the same warm-at-open discipline as
/// [`warm_pool`](crate::book::warm_pool). Best-effort: on a refused carve the
/// returned vec is empty and the first banded draw fills it lazily (or draws
/// the placeholder if even that fails).
#[must_use]
pub fn warm_band_scratch() -> alloc::vec::Vec<u8> {
    let mut scratch = alloc::vec::Vec::new();
    if scratch
        .try_reserve_exact(BandImage::BAND_SCRATCH_BYTES)
        .is_ok()
    {
        scratch.resize(BandImage::BAND_SCRATCH_BYTES, 0);
    }
    scratch
}

/// Whether any element paints in a gray tone — i.e. presenting this scene
/// needs the grayscale plane passes after the BW base frame.
#[must_use]
pub fn uses_gray(elements: &[Element<'_>]) -> bool {
    uses_gray_with_text_aa(elements, false)
}

pub(crate) fn uses_gray_with_text_aa(elements: &[Element<'_>], text_antialias: bool) -> bool {
    elements.iter().any(|element| match element {
        Element::Fill { color, .. } => color.is_gray(),
        Element::Text {
            text,
            font,
            weight,
            slant,
            color,
            ..
        } => {
            color.is_gray()
                || (text_antialias
                    && *color == Ink::Black
                    && aa_font(*font, *weight, *slant).is_some_and(|aa| {
                        text.chars()
                            .filter_map(|ch| aa.glyph(ch))
                            .any(|glyph| glyph.has_gray())
                    }))
        }
        Element::Image { data, .. } => data.has_gray(),
        Element::EntryIcon { color, .. } | Element::ProgressBar { color, .. } => color.is_gray(),
        Element::DitherLine { .. }
        | Element::QuoteBars { .. }
        | Element::FillRounded { .. }
        | Element::TableBorders { .. }
        | Element::TabOutline { .. } => false,
    })
}

/// Paint one render pass of a screen layout (see [`RenderPass`]). Every pass
/// clears first — for the plane passes "white" doubles as "unflagged", so the
/// same clear serves both meanings — then lowers each element's [`Ink`]
/// through [`Ink::for_pass`] and draws in order, letting later white/knockout
/// elements unflag pixels exactly as they un-ink them in the base pass.
pub fn execute_pass(
    elements: &[Element<'_>],
    fb: &mut FrameBuffer,
    pass: RenderPass,
    storage: &mut dyn Storage,
    scratch: &mut alloc::vec::Vec<u8>,
) -> bool {
    execute_pass_with_text_aa(elements, fb, pass, storage, scratch, false)
}

pub(crate) fn execute_pass_with_text_aa(
    elements: &[Element<'_>],
    fb: &mut FrameBuffer,
    pass: RenderPass,
    storage: &mut dyn Storage,
    scratch: &mut alloc::vec::Vec<u8>,
    text_antialias: bool,
) -> bool {
    fb.clear_white();
    let mut images_drawn = true;
    for element in elements {
        match element {
            Element::Fill { x, y, w, h, color } => {
                let _ = Rectangle::new(Point::new(*x, *y), Size::new(*w, *h))
                    .into_styled(PrimitiveStyle::with_fill(color.for_pass(pass)))
                    .draw(fb);
            }
            Element::DitherLine { x, y, w } => {
                if pass == RenderPass::Bw {
                    let _ =
                        fb.draw_iter((0..*w).step_by(2).map(|offset| {
                            Pixel(Point::new(*x + offset as i32, *y), BinaryColor::On)
                        }));
                }
            }
            Element::QuoteBars {
                x,
                y,
                h,
                count,
                step,
            } => {
                if pass == RenderPass::Bw {
                    for bar in 0..*count {
                        let bx = *x + i32::from(bar) * i32::from(*step);
                        let _ = fb.draw_iter((0..*h).filter_map(|offset| {
                            ((*y + offset as i32) & 1 == 0).then_some(Pixel(
                                Point::new(bx, *y + offset as i32),
                                BinaryColor::On,
                            ))
                        }));
                    }
                }
            }
            Element::TableBorders {
                xs,
                count,
                y,
                h,
                top,
                bottom,
            } => {
                let count = (*count as usize).min(xs.len());
                let color = Ink::Black.for_pass(pass);
                for &x in xs.iter().take(count) {
                    let _ =
                        Rectangle::new(Point::new(i32::from(x), *y), Size::new(1, u32::from(*h)))
                            .into_styled(PrimitiveStyle::with_fill(color))
                            .draw(fb);
                }
                if let (Some(&start), Some(&end)) =
                    (xs.first(), count.checked_sub(1).and_then(|i| xs.get(i)))
                {
                    let width = u32::from(end.saturating_sub(start));
                    if *top {
                        let _ =
                            Rectangle::new(Point::new(i32::from(start), *y), Size::new(width, 1))
                                .into_styled(PrimitiveStyle::with_fill(color))
                                .draw(fb);
                    }
                    if *bottom {
                        let _ = Rectangle::new(
                            Point::new(i32::from(start), *y + i32::from(*h).saturating_sub(1)),
                            Size::new(width, 1),
                        )
                        .into_styled(PrimitiveStyle::with_fill(color))
                        .draw(fb);
                    }
                }
            }
            Element::EntryIcon { x, y, kind, color } => {
                draw_entry_icon(fb, *x, *y, *kind, color.for_pass(pass));
            }
            Element::ProgressBar {
                x,
                y,
                w,
                h,
                percent,
                color,
            } => draw_progress_bar(
                fb,
                Rectangle::new(Point::new(*x, *y), Size::new(*w, *h)),
                *percent,
                color.for_pass(pass),
            ),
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
                *color,
                pass,
                text_antialias,
            ),
            Element::Image {
                x,
                y,
                w,
                h,
                data: ImageData::Static(image),
                ..
            } => draw_image_bits(
                fb,
                image.bits,
                image.width,
                image.height,
                *x,
                *y,
                *w,
                *h,
                pass,
                image.outlined_on_dark,
            ),
            Element::Image {
                x,
                y,
                w,
                h,
                data: ImageData::Resident(image),
                ..
            } => draw_image(fb, image, *x, *y, *w, *h, pass),
            Element::Image {
                x,
                y,
                w,
                h,
                data: ImageData::Banded(band),
                ..
            } => {
                images_drawn &= draw_banded_image(fb, band, *x, *y, *w, *h, pass, storage, scratch);
            }
            Element::Image {
                x,
                y,
                w,
                h,
                data: ImageData::Alt(alt),
                ..
            } => {
                draw_image_placeholder(fb, *x, *y, *w, *h, pass);
                draw_image_alt(fb, alt, *x, *y, *w, *h, pass, text_antialias);
            }
            Element::Image {
                x,
                y,
                w,
                h,
                data: ImageData::Missing,
                ..
            } => {
                images_drawn = false;
                draw_image_placeholder(fb, *x, *y, *w, *h, pass);
            }
        }
    }
    images_drawn
}

/// The bordered box an image draws as when its pixels are unavailable (not
/// decoded yet, or unreadable at draw time), so pages that reserve image
/// space read correctly on glass.
fn draw_image_placeholder(fb: &mut FrameBuffer, x: i32, y: i32, w: u32, h: u32, pass: RenderPass) {
    let style = PrimitiveStyleBuilder::new()
        .fill_color(Ink::White.for_pass(pass))
        .stroke_color(Ink::Black.for_pass(pass))
        .stroke_width(1)
        .build();
    let _ = Rectangle::new(Point::new(x, y), Size::new(w, h))
        .into_styled(style)
        .draw(fb);
}

#[allow(clippy::too_many_arguments)]
fn draw_image_alt(
    fb: &mut FrameBuffer,
    alt: &str,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    pass: RenderPass,
    text_antialias: bool,
) {
    if w <= 6 || h < Font::Small.line_advance() {
        return;
    }
    let available = w - 6;
    let mut width = 0;
    let mut end = 0;
    for (at, ch) in alt.char_indices() {
        let next = width + char_width(Font::Small, Weight::Regular, Slant::Regular, ch);
        if next > available {
            break;
        }
        width = next;
        end = at + ch.len_utf8();
    }
    let Some(text) = alt.get(..end).filter(|text| !text.is_empty()) else {
        return;
    };
    draw_text(
        fb,
        text,
        Font::Small,
        Weight::Regular,
        Slant::Regular,
        Align::Left,
        x + 3,
        y + h as i32 / 2,
        Ink::Black,
        pass,
        text_antialias,
    );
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
    draw_image_bits(
        fb,
        &image.bits,
        image.width,
        image.height,
        x,
        y,
        w,
        h,
        pass,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_image_bits(
    fb: &mut FrameBuffer,
    bits: &[u8],
    src_w: u16,
    src_h: u16,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    pass: RenderPass,
    outlined_on_dark: bool,
) {
    if w == 0 || h == 0 || src_w == 0 || src_h == 0 {
        return;
    }
    if outlined_on_dark {
        draw_outlined_image_bits(fb, bits, src_w, src_h, x, y, w, h, pass);
        return;
    }
    let stride = GrayImage::stride(src_w);
    for dy in 0..h {
        let py = y + dy as i32;
        if py < 0 {
            continue;
        }
        let sy = source_row(dy, src_h, h);
        let start = usize::from(sy) * stride;
        let Some(row) = bits.get(start..start + stride) else {
            continue;
        };
        blit_image_row(fb, row, src_w, x, py, w, pass);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_outlined_image_bits(
    fb: &mut FrameBuffer,
    bits: &[u8],
    src_w: u16,
    src_h: u16,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    pass: RenderPass,
) {
    const RADIUS: i32 = 2;
    let stride = GrayImage::stride(src_w);
    let level_at = |dx: i32, dy: i32| {
        if dx < 0 || dy < 0 || dx >= w as i32 || dy >= h as i32 {
            return LEVEL_WHITE;
        }
        let sx = ((dx as u64 * u64::from(src_w)) / u64::from(w)).min(u64::from(src_w - 1));
        let sy = source_row(dy as u32, src_h, h);
        packed_image_level(bits, stride, src_w, src_h, sx as i32, i32::from(sy))
    };
    for dy in -RADIUS..h as i32 + RADIUS {
        let py = y + dy;
        if py < 0 {
            continue;
        }
        for dx in -RADIUS..w as i32 + RADIUS {
            let px = x + dx;
            if px < 0 {
                continue;
            }
            let level = level_at(dx, dy);
            let ink = if level != LEVEL_WHITE {
                ink_for_level(level)
            } else {
                let mut outlined = false;
                'neighbors: for oy in -RADIUS..=RADIUS {
                    for ox in -RADIUS..=RADIUS {
                        if ox * ox + oy * oy <= RADIUS * RADIUS
                            && level_at(dx + ox, dy + oy) != LEVEL_WHITE
                        {
                            outlined = true;
                            break 'neighbors;
                        }
                    }
                }
                if !outlined {
                    continue;
                }
                Ink::White
            };
            fb.set_pixel(px as u32, py as u32, ink.for_pass(pass) == BinaryColor::On);
        }
    }
}

fn packed_image_level(bits: &[u8], stride: usize, width: u16, height: u16, x: i32, y: i32) -> u8 {
    if x < 0 || y < 0 || x >= i32::from(width) || y >= i32::from(height) {
        return LEVEL_WHITE;
    }
    let start = y as usize * stride;
    bits.get(start..start + stride)
        .map_or(LEVEL_WHITE, |row| packed_row_level(row, x as u16))
}

/// Blit a [`BandImage`] into the box `(x, y, w, h)` for one render pass —
/// pixel-identical to [`draw_image`] on the same `.fim`, but reading the rows
/// from storage one bounded band at a time instead of a resident bitmap, so
/// the draw's peak scratch is [`BandImage::BAND_SCRATCH_BYTES`] regardless of
/// image size (#57). Destination rows walk top to bottom, so their source
/// rows are non-decreasing and each band is read exactly once per pass.
///
/// `scratch` is the caller's reusable band buffer ([`warm_band_scratch`]):
/// the steady state allocates nothing — banded presents run mid-decode, the
/// heap trough where transient allocations kept failing (#53). An
/// under-sized `scratch` (a refused boot warm) is topped up lazily here,
/// once, and keeps its capacity for every later draw.
///
/// Failure degrades, never breaks the frame: a refused scratch fill draws
/// the placeholder box; a band read failing mid-draw (a decode racing the
/// file) leaves the remaining rows on the cleared paper and the next present
/// retries.
#[allow(clippy::too_many_arguments)]
fn draw_banded_image(
    fb: &mut FrameBuffer,
    band: &BandImage,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    pass: RenderPass,
    storage: &mut dyn Storage,
    scratch: &mut alloc::vec::Vec<u8>,
) -> bool {
    if w == 0 || h == 0 || band.width() == 0 || band.height() == 0 {
        return true;
    }
    let stride = GrayImage::stride(band.width());
    let band_rows = (BandImage::BAND_SCRATCH_BYTES / stride).clamp(1, band.height() as usize);
    let want = stride * band_rows;
    if scratch.len() < want {
        // `want` never exceeds BAND_SCRATCH_BYTES (stride is bounded by
        // MAX_SRC_WIDTH), so this tops the buffer up at most once per session.
        if scratch.try_reserve_exact(want - scratch.len()).is_err() {
            draw_image_placeholder(fb, x, y, w, h, pass);
            return false;
        }
        scratch.resize(want, 0);
    }
    let buf = scratch;
    // The source rows currently in `buf`: [loaded_start, loaded_start+loaded).
    let mut loaded_start: u16 = 0;
    let mut loaded: usize = 0;
    for dy in 0..h {
        let py = y + dy as i32;
        if py < 0 {
            continue;
        }
        let sy = source_row(dy, band.height(), h);
        if loaded == 0 || u32::from(sy) >= u32::from(loaded_start) + loaded as u32 {
            let rows = band_rows.min((band.height() - sy) as usize);
            let Some(chunk) = buf.get_mut(..stride * rows) else {
                return false;
            };
            if !band.read_rows(sy, chunk, storage) {
                return false;
            }
            loaded_start = sy;
            loaded = rows;
        }
        let start = (sy - loaded_start) as usize * stride;
        let Some(row) = buf.get(start..start + stride) else {
            return false;
        };
        blit_image_row(fb, row, band.width(), x, py, w, pass);
    }
    true
}

/// Nearest source row for destination row `dy` of a `src_h`-tall image drawn
/// `h` tall (`dy * src_h / h`, clamped into range).
fn source_row(dy: u32, src_h: u16, h: u32) -> u16 {
    ((u64::from(dy) * u64::from(src_h)) / u64::from(h)).min(u64::from(src_h - 1)) as u16
}

/// Blit one destination row of an image from one packed 2bpp source row:
/// nearest-neighbour sample each destination pixel's level and write its
/// pass-lowered colour. Shared by the resident and banded draws, so the two
/// paths cannot diverge in sampling or tone lowering.
fn blit_image_row(
    fb: &mut FrameBuffer,
    row: &[u8],
    src_w: u16,
    x: i32,
    py: i32,
    w: u32,
    pass: RenderPass,
) {
    let level_on = pass.level_on();
    for dx in 0..w {
        let px = x + dx as i32;
        if px < 0 {
            continue;
        }
        let sx =
            ((u64::from(dx) * u64::from(src_w)) / u64::from(w)).min(u64::from(src_w - 1)) as u16;
        let on = level_on
            .get(usize::from(packed_row_level(row, sx)))
            .copied()
            .unwrap_or(false);
        fb.set_pixel(px as u32, py as u32, on);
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
    color: Ink,
    pass: RenderPass,
    text_antialias: bool,
) {
    if text_antialias && color == Ink::Black {
        if let Some(aa) = aa_font(font, weight, slant) {
            draw_aa_text(fb, aa, text, font, weight, slant, align, x, y, pass);
            return;
        }
    }
    let color = color.for_pass(pass);
    if matches!(font, Font::Mono | Font::ReadingCode) {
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

#[allow(clippy::too_many_arguments)]
fn draw_aa_text(
    fb: &mut FrameBuffer,
    aa: AaFont,
    text: &str,
    font: Font,
    weight: Weight,
    slant: Slant,
    align: Align,
    x: i32,
    y: i32,
    pass: RenderPass,
) {
    let advance = text_width_styled(font, weight, slant, text) as i32;
    let mut pen = match align {
        Align::Left => x,
        Align::Center => x - advance / 2,
        Align::Right => x - advance + 1,
    };
    let ascent = i32::from(aa.ascent());
    let descent = i32::from(aa.descent());
    let baseline = y + (ascent - descent + 1) / 2 + descent;
    // This pass's bit for each glyph alpha (1 light gray, 2 dark gray,
    // 3 black), hoisted out of the per-pixel loop; alpha 0 is transparent.
    let alpha_on = [
        matches!(Ink::LightGray.for_pass(pass), BinaryColor::On),
        matches!(Ink::DarkGray.for_pass(pass), BinaryColor::On),
        matches!(Ink::Black.for_pass(pass), BinaryColor::On),
    ];

    for ch in text.chars() {
        let Some(glyph) = aa.glyph(ch) else {
            continue;
        };
        let left = pen + i32::from(glyph.x_off);
        let top = baseline - (i32::from(glyph.height) + i32::from(glyph.y_off));
        for gy in 0..glyph.height {
            for gx in 0..glyph.width {
                let alpha = glyph.alpha(gx, gy);
                let Some(on) = alpha_on.get(usize::from(alpha).wrapping_sub(1)).copied() else {
                    continue; // alpha 0: transparent
                };
                let px = left + i32::from(gx);
                let py = top + i32::from(gy);
                if px >= 0 && py >= 0 {
                    fb.set_pixel(px as u32, py as u32, on);
                }
            }
        }
        pen += char_width(font, weight, slant, ch) as i32;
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

fn draw_entry_icon(fb: &mut FrameBuffer, x: i32, y: i32, kind: EntryIconKind, color: BinaryColor) {
    let outline = PrimitiveStyle::with_stroke(color, 1);
    match kind {
        EntryIconKind::Folder => {
            let _ = Rectangle::new(Point::new(x + 2, y + 3), Size::new(8, 5))
                .into_styled(outline)
                .draw(fb);
            let _ = Rectangle::new(Point::new(x + 1, y + 6), Size::new(18, 12))
                .into_styled(outline)
                .draw(fb);
        }
        EntryIconKind::Document => {
            let _ = Rectangle::new(Point::new(x + 3, y + 2), Size::new(14, 16))
                .into_styled(outline)
                .draw(fb);
            for (dy, w) in [(7, 7), (10, 9), (13, 8)] {
                let _ = Rectangle::new(Point::new(x + 6, y + dy), Size::new(w, 1))
                    .into_styled(PrimitiveStyle::with_fill(color))
                    .draw(fb);
            }
        }
    }
}

fn draw_progress_bar(fb: &mut FrameBuffer, rect: Rectangle, percent: u8, color: BinaryColor) {
    let _ = rect
        .into_styled(PrimitiveStyle::with_stroke(color, 1))
        .draw(fb);
    let inner_w = rect.size.width.saturating_sub(2);
    let inner_h = rect.size.height.saturating_sub(2);
    let fill_w = inner_w * u32::from(percent.min(100)) / 100;
    if fill_w > 0 && inner_h > 0 {
        let _ = Rectangle::new(
            Point::new(rect.top_left.x + 1, rect.top_left.y + 1),
            Size::new(fill_w, inner_h),
        )
        .into_styled(PrimitiveStyle::with_fill(color))
        .draw(fb);
    }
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

    use crate::test_support::MemStorage;

    use crate::framebuffer::Rotation;

    const fn image_id(raw: u32) -> ImageId {
        ImageId::from_raw(raw)
    }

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
    fn packed_gray_helpers_match_the_per_field_reference() {
        // The branchless byte probe and the constant-target remap must agree
        // with the naive per-field definition for every packed byte.
        for byte in 0..=u8::MAX {
            let fields = (0..4).map(|f| (byte >> (f * 2)) & 0b11);
            assert_eq!(
                packed_byte_has_gray(byte),
                fields.clone().any(|level| matches!(level, 1 | 2)),
                "has_gray({byte:#04x})"
            );
            for (dark_to, light_to) in [(0, 3), (0, 0)] {
                let expected = fields
                    .clone()
                    .enumerate()
                    .map(|(f, level)| {
                        let level = match level {
                            1 => dark_to,
                            2 => light_to,
                            keep => keep,
                        };
                        level << (f * 2)
                    })
                    .fold(0, |acc, bits| acc | bits);
                assert_eq!(
                    remap_grays(byte, dark_to, light_to),
                    expected,
                    "remap({byte:#04x}, {dark_to}, {light_to})"
                );
            }
        }
    }

    #[test]
    fn level_on_tables_match_ink_for_pass() {
        for pass in [RenderPass::Bw, RenderPass::GrayLsb, RenderPass::GrayMsb] {
            let table = pass.level_on();
            for level in 0..4u8 {
                assert_eq!(
                    table.get(usize::from(level)).copied(),
                    Some(ink_for_level(level).for_pass(pass) == BinaryColor::On),
                    "{pass:?} level {level}"
                );
            }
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
    fn progress_bar_paints_its_outline_and_fill() {
        let element = [Element::ProgressBar {
            x: 10,
            y: 10,
            w: 12,
            h: 6,
            percent: 50,
            color: Ink::Black,
        }];
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &element,
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );

        assert!(fb.pixel(10, 12), "left outline");
        assert!(fb.pixel(21, 12), "right outline");
        assert!(fb.pixel(15, 12), "last filled interior pixel");
        assert!(!fb.pixel(16, 12), "unfilled interior stays white");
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
        execute_pass(
            &elements,
            &mut fb,
            RenderPass::GrayLsb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        let lsb_flags = black_pixels(&fb);
        assert!(lsb_flags > 0, "the dark-gray band flags the LSB plane");
        assert!(
            lsb_flags < 200 * 60,
            "the white glyphs unflag pixels inside the band"
        );
        // The same scene in the MSB pass flags the identical set (dark gray
        // flags both planes; nothing light-gray here).
        execute_pass(
            &elements,
            &mut fb,
            RenderPass::GrayMsb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        assert_eq!(black_pixels(&fb), lsb_flags);
        // And in the BW base the band paints black, so the gray drive has its
        // black starting state.
        execute(
            &elements,
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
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
        execute_pass(
            &elements,
            &mut fb,
            RenderPass::GrayLsb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        assert_eq!(
            black_pixels(&fb),
            0,
            "light gray stays out of the LSB plane"
        );
        execute_pass(
            &elements,
            &mut fb,
            RenderPass::GrayMsb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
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
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        assert!(!fb.pixel(0, 0), "execute clears to white before drawing");
        assert!(fb.pixel(10, 20), "fill corner inked");
        assert!(fb.pixel(13, 22), "fill far corner inked");
        assert!(!fb.pixel(14, 20), "one past the fill stays white");
        assert_eq!(black_pixels(&fb), 4 * 3, "exactly the rect is inked");
    }

    #[test]
    fn outlined_static_image_keeps_normal_ink_and_dark_background() {
        // Five white rows with one black source pixel in the middle.
        const DOT: StaticBwImage = StaticBwImage::new(
            5,
            5,
            &[0xff, 0xff, 0xff, 0xff, 0xf3, 0xff, 0xff, 0xff, 0xff, 0xff],
        );
        let elements = [
            Element::Fill {
                x: 0,
                y: 0,
                w: 20,
                h: 20,
                color: Ink::Black,
            },
            Element::Image {
                x: 5,
                y: 5,
                w: 5,
                h: 5,
                id: ImageId::NONE,
                data: ImageData::Static(DOT.outlined_on_dark()),
            },
        ];
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &elements,
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );

        assert!(fb.pixel(7, 7), "the normal black source pixel stays black");
        assert!(!fb.pixel(7, 5), "the source pixel gets a white halo");
        assert!(!fb.pixel(6, 6), "the halo rounds the diagonal");
        assert!(fb.pixel(5, 5), "distant source paper stays transparent");
    }

    #[test]
    fn outlined_static_image_continues_past_cropped_edges() {
        const CROPPED_DOT: StaticBwImage = StaticBwImage::new(1, 1, &[0x3f]);
        let elements = [
            Element::Fill {
                x: 0,
                y: 0,
                w: 20,
                h: 20,
                color: Ink::Black,
            },
            Element::Image {
                x: 5,
                y: 5,
                w: 1,
                h: 1,
                id: ImageId::NONE,
                data: ImageData::Static(CROPPED_DOT.outlined_on_dark()),
            },
        ];
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &elements,
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );

        assert!(fb.pixel(5, 5), "the cropped source pixel stays black");
        assert!(!fb.pixel(3, 5), "the left edge receives its full halo");
        assert!(!fb.pixel(7, 5), "the right edge receives its full halo");
        assert!(!fb.pixel(5, 3), "the top edge receives its full halo");
        assert!(!fb.pixel(5, 7), "the bottom edge receives its full halo");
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
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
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
                &mut MemStorage::default(),
                &mut alloc::vec::Vec::new(),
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
                    &mut MemStorage::default(),
                    &mut alloc::vec::Vec::new(),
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
                &mut MemStorage::default(),
                &mut alloc::vec::Vec::new(),
            );
            let geometry = DeviceModel::X4.geometry();
            let rightmost = (0..geometry.width())
                .rev()
                .find(|&x| (0..geometry.height()).any(|y| fb.pixel(x, y)));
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
                &mut MemStorage::default(),
                &mut alloc::vec::Vec::new(),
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
                &mut MemStorage::default(),
                &mut alloc::vec::Vec::new(),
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
        let complete = execute(
            &[Element::Image {
                x: 10,
                y: 10,
                w: 20,
                h: 12,
                id: image_id(7),
                data: ImageData::Missing,
            }],
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        assert!(!complete, "placeholder means image pixels are incomplete");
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
            id: image_id(1),
            data: ImageData::Resident(&img),
        }];
        // BW base: black + both grays ink; white does not.
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &element,
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        assert_eq!(
            (0..4)
                .map(|x| fb.pixel(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![true, true, true, false]
        );
        // LSB plane: dark gray only.
        execute_pass(
            &element,
            &mut fb,
            RenderPass::GrayLsb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        assert_eq!(
            (0..4)
                .map(|x| fb.pixel(x, 0))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![false, true, false, false]
        );
        // MSB plane: both grays.
        execute_pass(
            &element,
            &mut fb,
            RenderPass::GrayMsb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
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
                id: image_id(1),
                data: ImageData::Resident(&img),
            }],
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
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
                id: image_id(1),
                data: ImageData::Resident(&img),
            },
        ];
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &elements,
            &mut fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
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
            id: image_id(1),
            data,
        };
        assert!(uses_gray(&[element(ImageData::Resident(&gray))]));
        assert!(!uses_gray(&[element(ImageData::Resident(&bw))]));
        assert!(
            !uses_gray(&[element(ImageData::Missing)]),
            "a placeholder is pure BW"
        );
    }

    /// Seed a `.fim` for image `id` under `dir` whose pixel at `(x, y)` is
    /// `level_fn(x, y)`, and return its resident twin for comparison draws.
    fn seed_fim(
        storage: &mut MemStorage,
        dir: &str,
        id: ImageId,
        width: u16,
        height: u16,
        level_fn: impl Fn(u16, u16) -> u8,
    ) -> GrayImage {
        let stride = GrayImage::stride(width);
        let mut bits = alloc::vec::Vec::new();
        for y in 0..height {
            let mut row = alloc::vec![0u8; stride];
            for x in 0..width {
                let shift = (3 - (x as usize % 4)) * 2;
                row[x as usize / 4] |= (level_fn(x, y) & 0b11) << shift;
            }
            bits.extend_from_slice(&row);
        }
        let mut fim = alloc::vec![b'F', 1];
        fim.extend_from_slice(&width.to_le_bytes());
        fim.extend_from_slice(&height.to_le_bytes());
        fim.extend_from_slice(&bits);
        storage.seed(&crate::book::image::fim_path(dir, id), &fim);
        GrayImage::new(width, height, bits).expect("well-sized")
    }

    fn framebuffer_pixels(fb: &FrameBuffer) -> alloc::vec::Vec<bool> {
        let (w, h) = fb.size();
        (0..h)
            .flat_map(|y| (0..w).map(move |xy| (xy, y)))
            .map(|(x, y)| fb.pixel(x, y))
            .collect()
    }

    #[test]
    fn banded_image_draws_pixel_identical_to_resident_in_every_pass() {
        // 480 wide (stride 120) by 100 tall: several BAND_SCRATCH_BYTES bands,
        // so the band-window advance itself is exercised — with a level
        // pattern that differs across both axes.
        let mut storage = MemStorage::default();
        let id = image_id(7);
        let resident = seed_fim(&mut storage, "/c", id, 480, 100, |x, y| ((x + y) % 4) as u8);
        let band = BandImage::open("/c", id, &mut storage, |_, _| ToneMap::Keep).expect("open");
        assert!(band.has_gray(), "the ramp pattern carries grays");

        // 1:1, downscale, and upscale destinations, through all three passes.
        for (w, h) in [(480u32, 100u32), (201, 43), (480, 240)] {
            for pass in [RenderPass::Bw, RenderPass::GrayLsb, RenderPass::GrayMsb] {
                let element = |data| {
                    [Element::Image {
                        x: 3,
                        y: 5,
                        w,
                        h,
                        id,
                        data,
                    }]
                };
                let mut resident_fb =
                    FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
                execute_pass(
                    &element(ImageData::Resident(&resident)),
                    &mut resident_fb,
                    pass,
                    &mut MemStorage::default(),
                    &mut alloc::vec::Vec::new(),
                );
                let mut banded_fb =
                    FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
                execute_pass(
                    &element(ImageData::Banded(&band)),
                    &mut banded_fb,
                    pass,
                    &mut storage,
                    &mut alloc::vec::Vec::new(),
                );
                assert_eq!(
                    framebuffer_pixels(&resident_fb),
                    framebuffer_pixels(&banded_fb),
                    "banded and resident draws diverged at {w}x{h} in {pass:?}"
                );
            }
        }
    }

    #[test]
    fn banded_image_applies_its_tone_map_like_the_resident_path() {
        let mut storage = MemStorage::default();
        let id = image_id(3);
        let mut resident = seed_fim(&mut storage, "/c", id, 480, 40, |x, y| ((x + y) % 4) as u8);
        resident.collapse_to_bw();
        let band = BandImage::open("/c", id, &mut storage, |_, _| ToneMap::Collapse).expect("open");
        assert!(!band.has_gray(), "a collapsing tone needs no gray pass");

        let element = |data| {
            [Element::Image {
                x: 0,
                y: 0,
                w: 480,
                h: 40,
                id,
                data,
            }]
        };
        let mut resident_fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &element(ImageData::Resident(&resident)),
            &mut resident_fb,
            &mut MemStorage::default(),
            &mut alloc::vec::Vec::new(),
        );
        let mut banded_fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(
            &element(ImageData::Banded(&band)),
            &mut banded_fb,
            &mut storage,
            &mut alloc::vec::Vec::new(),
        );
        assert_eq!(
            framebuffer_pixels(&resident_fb),
            framebuffer_pixels(&banded_fb),
            "the banded tone remap diverged from the resident collapse"
        );
    }

    #[test]
    fn uses_gray_reads_a_banded_images_precomputed_flag() {
        let mut storage = MemStorage::default();
        let id = image_id(9);
        seed_fim(&mut storage, "/c", id, 8, 4, |_, _| 1);
        let gray = BandImage::open("/c", id, &mut storage, |_, _| ToneMap::Keep).expect("open");
        let darkened =
            BandImage::open("/c", id, &mut storage, |_, _| ToneMap::Darken).expect("open");
        let element = |data| Element::Image {
            x: 0,
            y: 0,
            w: 8,
            h: 4,
            id,
            data,
        };
        assert!(uses_gray(&[element(ImageData::Banded(&gray))]));
        assert!(!uses_gray(&[element(ImageData::Banded(&darkened))]));
    }

    #[test]
    fn banded_draws_reuse_the_callers_scratch_without_regrowing() {
        let mut storage = MemStorage::default();
        let id = image_id(11);
        seed_fim(&mut storage, "/c", id, 480, 100, |x, y| ((x + y) % 4) as u8);
        let band = BandImage::open("/c", id, &mut storage, |_, _| ToneMap::Keep).expect("open");
        let element = [Element::Image {
            x: 0,
            y: 0,
            w: 480,
            h: 100,
            id,
            data: ImageData::Banded(&band),
        }];

        // The warmed session buffer: every pass reuses the same allocation.
        let mut scratch = warm_band_scratch();
        assert_eq!(scratch.len(), BandImage::BAND_SCRATCH_BYTES, "boot warm");
        let ptr = scratch.as_ptr();
        let cap = scratch.capacity();
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        for pass in [RenderPass::Bw, RenderPass::GrayLsb, RenderPass::GrayMsb] {
            execute_pass(&element, &mut fb, pass, &mut storage, &mut scratch);
        }
        assert_eq!(scratch.as_ptr(), ptr, "passes must not reallocate scratch");
        assert_eq!(scratch.capacity(), cap, "scratch never regrows");

        // A refused boot warm (empty vec) fills lazily, once, and still
        // draws the same pixels as the warmed path.
        execute(&element, &mut fb, &mut storage, &mut scratch);
        let warmed = framebuffer_pixels(&fb);
        let mut lazy = alloc::vec::Vec::new();
        let mut lazy_fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        execute(&element, &mut lazy_fb, &mut storage, &mut lazy);
        assert!(!lazy.is_empty(), "lazy top-up filled the buffer");
        assert_eq!(framebuffer_pixels(&lazy_fb), warmed);
    }

    #[test]
    fn banded_draw_survives_the_file_vanishing_mid_session() {
        // The `.fim` disappearing between open and draw (a decode rewriting
        // it) must degrade to un-drawn rows, never a panic or torn sampling.
        let mut storage = MemStorage::default();
        let id = image_id(4);
        seed_fim(&mut storage, "/c", id, 16, 8, |_, _| 0);
        let band = BandImage::open("/c", id, &mut storage, |_, _| ToneMap::Keep).expect("open");
        storage.files.clear();
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        let complete = execute(
            &[Element::Image {
                x: 0,
                y: 0,
                w: 16,
                h: 8,
                id,
                data: ImageData::Banded(&band),
            }],
            &mut fb,
            &mut storage,
            &mut alloc::vec::Vec::new(),
        );
        assert!(!complete, "missing band pixels must be observable");
        assert_eq!(black_pixels(&fb), 0, "no rows drawn, no stray ink");
    }
}
