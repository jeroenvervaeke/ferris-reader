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
    /// Preformatted and inline code, drawn with the built-in monospace face.
    ReadingCode,
    /// Primary book heading (`h1`), in the largest readable tier for the body
    /// size.
    ReadingTitle(ReadSize),
    /// Secondary book heading (`h2`).
    ReadingHeading(ReadSize),
    /// Lower book heading (`h3`–`h6`).
    ReadingSubheading(ReadSize),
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
    #[inline(never)] // share one flash/RAM label table across both settings UIs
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
    pub const fn index(self) -> u8 {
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
            Font::Mono | Font::ReadingCode => 24,
            // Reading ladder — calibration knobs against the real panel, tuned
            // on glass; the Luxi cap heights differ from the Integral body face.
            Font::Reading(size) => reading_line_advance(size),
            Font::ReadingTitle(_) | Font::ReadingHeading(_) | Font::ReadingSubheading(_) => {
                heading_line_advance(reading_heading_size(self))
            }
        }
    }

    /// How far *below* a line's vertical centre the text baseline sits, in
    /// pixels — the metric an inline image aligns its bottom edge to so it rests
    /// on the baseline rather than floating in the line's centre (u8g2 draws the
    /// reading glyphs centred, so the baseline is offset down from centre by the
    /// half-descent). A calibration knob against the real panel, tuned on glass
    /// across the reading ladder, not a value derived from font tables; `0` for
    /// the UI/plain roles, where inline images do not occur.
    #[must_use]
    pub fn baseline_drop(self) -> i32 {
        match self {
            Font::Reading(size) => reading_baseline_drop(size),
            Font::ReadingTitle(_) | Font::ReadingHeading(_) | Font::ReadingSubheading(_) => {
                heading_baseline_drop(reading_heading_size(self))
            }
            _ => 0,
        }
    }

    /// The three-level heading role paired with this body role. Any non-reading
    /// body falls back to the UI [`Font::Heading`].
    #[must_use]
    pub fn reading_heading(self, level: u8) -> Font {
        match self {
            Font::Reading(size) => match level {
                1 => Font::ReadingTitle(size),
                2 => Font::ReadingHeading(size),
                _ => Font::ReadingSubheading(size),
            },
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
/// italic, or both. Only the book-reading roles have italic faces (Luxi); the
/// UI roles ignore it and draw upright, so a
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
///
/// A string carrying codepoints past Latin-1 measures per character through
/// the supplement chain (see [`supplement_renderer`]); u8g2 advances have no
/// kerning, so the per-character sum equals the whole-string measure exactly,
/// and both equal what [`crate::render`] paints.
#[must_use]
pub fn text_width_styled(font: Font, weight: Weight, slant: Slant, s: &str) -> u32 {
    if matches!(font, Font::Mono | Font::ReadingCode) {
        // FONT_10X20: a fixed 10px advance per character.
        return s.chars().count() as u32 * 10;
    }
    let primary = font_renderer(font, weight, slant);
    if s.chars().all(|c| !needs_supplement(c)) {
        return width(&primary, s);
    }
    let supplement = supplement_renderer(font, weight, slant);
    s.chars()
        .map(|ch| char_advance(&primary, supplement.as_ref(), ch))
        .sum()
}

/// Horizontal advance of a **single** character, in pixels. The paginator wraps a
/// line by accumulating these (see [`crate::doc::paginate`]) rather than
/// re-measuring the whole growing prefix per character — so wrapping is `O(n)`
/// per line, and a glyph lookup costs one table walk, not a re-scan of every
/// prefix. Codepoints past Latin-1 come from the reading roles' supplement
/// face; a glyph neither face carries measures `0`, matching the renderer,
/// which skips it.
#[must_use]
pub fn char_width(font: Font, weight: Weight, slant: Slant, ch: char) -> u32 {
    if matches!(font, Font::Mono | Font::ReadingCode) {
        return 10;
    }
    let primary = font_renderer(font, weight, slant);
    let supplement = if needs_supplement(ch) {
        supplement_renderer(font, weight, slant)
    } else {
        None
    };
    char_advance(&primary, supplement.as_ref(), ch)
}

/// Whether `ch` is beyond the Luxi faces' Latin-1 coverage and should be
/// looked up in the supplement face first — em dashes, curly quotes, Greek
/// (see [`supplement_renderer`]). Shared with [`crate::render`] so measuring
/// and painting split a mixed line into the same runs.
#[must_use]
pub(crate) fn needs_supplement(ch: char) -> bool {
    ch as u32 > 0xFF
}

/// The u8g2 renderer for a role/weight/slant — the one place a role maps to a
/// concrete face, shared by measuring (here) and drawing ([`crate::render`]).
/// Only the reading roles honour `slant` (they have italic faces); the UI roles
/// draw upright regardless. `Mono` has no u8g2 face and must be handled by the
/// caller.
pub(crate) const fn font_renderer(font: Font, weight: Weight, slant: Slant) -> FontRenderer {
    let bold = matches!(weight, Weight::Bold);
    match font {
        Font::Title if bold => TITLE_BOLD,
        Font::Title => TITLE,
        // Headings are already a bold face; bold weight leaves them as-is.
        Font::Heading => HEADING,
        Font::Body if bold => BODY_BOLD,
        Font::Body => BODY,
        Font::Medium if bold => MEDIUM_BOLD,
        Font::Medium => MEDIUM,
        Font::Small if bold => SMALL_BOLD,
        Font::Small => SMALL,
        Font::Reading(size) => reading_font(size, weight, slant),
        Font::ReadingTitle(_) | Font::ReadingHeading(_) | Font::ReadingSubheading(_) => {
            reading_heading_font(reading_heading_size(font), slant)
        }
        Font::Mono | Font::ReadingCode => {
            // `unreachable!` carries a formatter and can't be used in const fn.
            panic!("monospace roles have no u8g2 face; caller handles them")
        }
    }
}

/// The **supplement face** paired with a reading role: General Punctuation
/// (em/en dashes, curly quotes, ellipsis, daggers…) and Greek, rasterized
/// from Liberation Serif into standalone u8g2 fonts by `ferris-fontgen`
/// because no bundled u8g2 face carries those glyphs and the Luxi license
/// forbids adding glyphs to the Luxi fonts themselves. Each supplement clones
/// its Luxi partner's vertical header metrics, so both faces share a baseline
/// under the renderer's `VerticalPosition` math and can be mixed on one line.
///
/// `None` for the UI roles — only book text needs the coverage. The returned
/// renderer reports a missing glyph as an error (no ignore flag), so callers
/// can probe for coverage; [`crate::render`] adds the ignore flag for
/// painting.
pub(crate) const fn supplement_renderer(
    font: Font,
    weight: Weight,
    slant: Slant,
) -> Option<FontRenderer> {
    use supplement_fonts::*;
    let italic = matches!(slant, Slant::Italic);
    let (size, bold) = match font {
        Font::Reading(size) => (size, matches!(weight, Weight::Bold)),
        // Headings draw in the bold face a step larger (see
        // `reading_heading_font`); the supplement follows the same ladder.
        Font::ReadingTitle(_) | Font::ReadingHeading(_) | Font::ReadingSubheading(_) => {
            return Some(match (reading_heading_size(font), italic) {
                (ReadSize::Small, false) => FontRenderer::new::<FerrisSupB12>(),
                (ReadSize::Small, true) => FontRenderer::new::<FerrisSupBI12>(),
                (ReadSize::Medium, false) => FontRenderer::new::<FerrisSupB14>(),
                (ReadSize::Medium, true) => FontRenderer::new::<FerrisSupBI14>(),
                (ReadSize::Large, false) => FontRenderer::new::<FerrisSupB18>(),
                (ReadSize::Large, true) => FontRenderer::new::<FerrisSupBI18>(),
                (ReadSize::ExtraLarge, false) => FontRenderer::new::<FerrisSupB24>(),
                (ReadSize::ExtraLarge, true) => FontRenderer::new::<FerrisSupBI24>(),
            });
        }
        _ => return None,
    };
    Some(match (size, bold, italic) {
        (ReadSize::Small, false, false) => FontRenderer::new::<FerrisSupR12>(),
        (ReadSize::Small, true, false) => FontRenderer::new::<FerrisSupB12>(),
        (ReadSize::Small, false, true) => FontRenderer::new::<FerrisSupI12>(),
        (ReadSize::Small, true, true) => FontRenderer::new::<FerrisSupBI12>(),
        (ReadSize::Medium, false, false) => FontRenderer::new::<FerrisSupR14>(),
        (ReadSize::Medium, true, false) => FontRenderer::new::<FerrisSupB14>(),
        (ReadSize::Medium, false, true) => FontRenderer::new::<FerrisSupI14>(),
        (ReadSize::Medium, true, true) => FontRenderer::new::<FerrisSupBI14>(),
        (ReadSize::Large, false, false) => FontRenderer::new::<FerrisSupR18>(),
        (ReadSize::Large, true, false) => FontRenderer::new::<FerrisSupB18>(),
        (ReadSize::Large, false, true) => FontRenderer::new::<FerrisSupI18>(),
        (ReadSize::Large, true, true) => FontRenderer::new::<FerrisSupBI18>(),
        (ReadSize::ExtraLarge, false, false) => FontRenderer::new::<FerrisSupR24>(),
        (ReadSize::ExtraLarge, true, false) => FontRenderer::new::<FerrisSupB24>(),
        (ReadSize::ExtraLarge, false, true) => FontRenderer::new::<FerrisSupI24>(),
        (ReadSize::ExtraLarge, true, true) => FontRenderer::new::<FerrisSupBI24>(),
    })
}

/// One generated 2-bit reading face. The asset has a sorted `(codepoint,
/// offset)` index, so glyph lookup is allocation-free and logarithmic. The
/// header (magic, metrics, glyph count) is validated and decoded once, in the
/// `const` constructor — a malformed committed font asset fails the *build*,
/// and lookups never re-read it.
#[derive(Clone, Copy)]
pub(crate) struct AaFont {
    data: &'static [u8],
    count: u16,
    ascent: i8,
    descent: i8,
}

impl AaFont {
    const HEADER_LEN: usize = 8;
    const INDEX_LEN: usize = 4;

    const fn new(data: &'static [u8]) -> Self {
        match data {
            [b'F', b'A', b'A', b'2', ascent, descent, count_hi, count_lo, ..] => Self {
                data,
                count: u16::from_be_bytes([*count_hi, *count_lo]),
                ascent: *ascent as i8,
                descent: *descent as i8,
            },
            // Only reachable at const-eval time: every `AaFont` is built from a
            // committed asset in [`aa_fonts`], so this is a build failure, not
            // a device panic.
            _ => panic!("malformed AA font header"),
        }
    }

    pub(crate) fn ascent(self) -> i8 {
        self.ascent
    }

    pub(crate) fn descent(self) -> i8 {
        self.descent
    }

    pub(crate) fn glyph(self, ch: char) -> Option<AaGlyph> {
        let encoding = u16::try_from(ch as u32).ok()?;
        let mut low = 0;
        let mut high = usize::from(self.count);
        while low < high {
            let mid = low + (high - low) / 2;
            let entry = self.index(mid)?;
            match entry.0.cmp(&encoding) {
                core::cmp::Ordering::Less => low = mid + 1,
                core::cmp::Ordering::Greater => high = mid,
                core::cmp::Ordering::Equal => {
                    let end = self
                        .index(mid + 1)
                        .map_or(self.data.len(), |(_, offset)| usize::from(offset));
                    let record = self.data.get(usize::from(entry.1)..end)?;
                    return AaGlyph::new(record);
                }
            }
        }
        None
    }

    fn index(self, index: usize) -> Option<(u16, u16)> {
        if index >= usize::from(self.count) {
            return None;
        }
        let start = Self::HEADER_LEN.checked_add(index.checked_mul(Self::INDEX_LEN)?)?;
        let entry = self.data.get(start..start + Self::INDEX_LEN)?;
        Some((read_u16(entry.get(..2)?)?, read_u16(entry.get(2..4)?)?))
    }
}

fn read_u16(bytes: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes([*bytes.first()?, *bytes.get(1)?]))
}

/// A borrowed glyph record from an [`AaFont`].
#[derive(Clone, Copy)]
pub(crate) struct AaGlyph {
    pub(crate) width: u8,
    pub(crate) height: u8,
    pub(crate) x_off: i8,
    pub(crate) y_off: i8,
    bits: &'static [u8],
}

impl AaGlyph {
    fn new(record: &'static [u8]) -> Option<Self> {
        let width = *record.first()?;
        let height = *record.get(1)?;
        let pixels = usize::from(width).checked_mul(usize::from(height))?;
        let bits = record.get(4..4 + pixels.div_ceil(4))?;
        Some(Self {
            width,
            height,
            x_off: *record.get(2)? as i8,
            y_off: *record.get(3)? as i8,
            bits,
        })
    }

    /// `0` transparent, `1` light gray, `2` dark gray, `3` black.
    pub(crate) fn alpha(self, x: u8, y: u8) -> u8 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        let index = usize::from(y) * usize::from(self.width) + usize::from(x);
        let shift = (3 - index % 4) * 2;
        self.bits
            .get(index / 4)
            .map_or(0, |byte| (byte >> shift) & 3)
    }

    pub(crate) fn has_gray(self) -> bool {
        self.bits
            .iter()
            .any(|byte| (0..4).any(|slot| matches!((byte >> (slot * 2)) & 3, 1 | 2)))
    }
}

/// The generated anti-aliased face paired with a reading role. Its glyph
/// advances deliberately remain the existing Luxi/supplement advances, so
/// enabling AA never repaginates a book.
pub(crate) const fn aa_font(font: Font, weight: Weight, slant: Slant) -> Option<AaFont> {
    use aa_fonts::*;
    let italic = matches!(slant, Slant::Italic);
    let (size, bold) = match font {
        Font::Reading(size) => (size, matches!(weight, Weight::Bold)),
        Font::ReadingTitle(_) | Font::ReadingHeading(_) | Font::ReadingSubheading(_) => {
            return Some(match (reading_heading_size(font), italic) {
                (ReadSize::Small, false) => B12,
                (ReadSize::Small, true) => BI12,
                (ReadSize::Medium, false) => B14,
                (ReadSize::Medium, true) => BI14,
                (ReadSize::Large, false) => B18,
                (ReadSize::Large, true) => BI18,
                (ReadSize::ExtraLarge, false) => B24,
                (ReadSize::ExtraLarge, true) => BI24,
            });
        }
        _ => return None,
    };
    Some(match (size, bold, italic) {
        (ReadSize::Small, false, false) => R12,
        (ReadSize::Small, true, false) => B12,
        (ReadSize::Small, false, true) => I12,
        (ReadSize::Small, true, true) => BI12,
        (ReadSize::Medium, false, false) => R14,
        (ReadSize::Medium, true, false) => B14,
        (ReadSize::Medium, false, true) => I14,
        (ReadSize::Medium, true, true) => BI14,
        (ReadSize::Large, false, false) => R18,
        (ReadSize::Large, true, false) => B18,
        (ReadSize::Large, false, true) => I18,
        (ReadSize::Large, true, true) => BI18,
        (ReadSize::ExtraLarge, false, false) => R24,
        (ReadSize::ExtraLarge, true, false) => B24,
        (ReadSize::ExtraLarge, false, true) => I24,
        (ReadSize::ExtraLarge, true, true) => BI24,
    })
}

mod aa_fonts {
    use super::AaFont;

    macro_rules! aa_font {
        ($name:ident, $file:literal) => {
            pub const $name: AaFont = AaFont::new(include_bytes!(concat!("../fonts/", $file)));
        };
    }

    aa_font!(R12, "ferris_aaR12.aa2font");
    aa_font!(R14, "ferris_aaR14.aa2font");
    aa_font!(R18, "ferris_aaR18.aa2font");
    aa_font!(R24, "ferris_aaR24.aa2font");
    aa_font!(B12, "ferris_aaB12.aa2font");
    aa_font!(B14, "ferris_aaB14.aa2font");
    aa_font!(B18, "ferris_aaB18.aa2font");
    aa_font!(B24, "ferris_aaB24.aa2font");
    aa_font!(I12, "ferris_aaI12.aa2font");
    aa_font!(I14, "ferris_aaI14.aa2font");
    aa_font!(I18, "ferris_aaI18.aa2font");
    aa_font!(I24, "ferris_aaI24.aa2font");
    aa_font!(BI12, "ferris_aaBI12.aa2font");
    aa_font!(BI14, "ferris_aaBI14.aa2font");
    aa_font!(BI18, "ferris_aaBI18.aa2font");
    aa_font!(BI24, "ferris_aaBI24.aa2font");
}

/// The generated supplement font binaries (see `crates/ferris-fontgen`),
/// committed under `crates/ferris-core/fonts/` and registered with the
/// `u8g2-fonts` renderer through its `Font` trait.
mod supplement_fonts {
    macro_rules! supplement_font {
        ($name:ident, $file:literal) => {
            pub struct $name;
            impl u8g2_fonts::Font for $name {
                const DATA: &'static [u8] = include_bytes!(concat!("../fonts/", $file));
            }
        };
    }

    supplement_font!(FerrisSupR12, "ferris_supR12.u8g2font");
    supplement_font!(FerrisSupR14, "ferris_supR14.u8g2font");
    supplement_font!(FerrisSupR18, "ferris_supR18.u8g2font");
    supplement_font!(FerrisSupR24, "ferris_supR24.u8g2font");
    supplement_font!(FerrisSupB12, "ferris_supB12.u8g2font");
    supplement_font!(FerrisSupB14, "ferris_supB14.u8g2font");
    supplement_font!(FerrisSupB18, "ferris_supB18.u8g2font");
    supplement_font!(FerrisSupB24, "ferris_supB24.u8g2font");
    supplement_font!(FerrisSupI12, "ferris_supI12.u8g2font");
    supplement_font!(FerrisSupI14, "ferris_supI14.u8g2font");
    supplement_font!(FerrisSupI18, "ferris_supI18.u8g2font");
    supplement_font!(FerrisSupI24, "ferris_supI24.u8g2font");
    supplement_font!(FerrisSupBI12, "ferris_supBI12.u8g2font");
    supplement_font!(FerrisSupBI14, "ferris_supBI14.u8g2font");
    supplement_font!(FerrisSupBI18, "ferris_supBI18.u8g2font");
    supplement_font!(FerrisSupBI24, "ferris_supBI24.u8g2font");
}

/// The primary faces as `const` renderers: the u8g2 header parse
/// (`FontRenderer::new` and the ignore flag are `const fn`) happens once at
/// compile time instead of on every measurement/paint call.
///
/// All primaries carry `with_ignore_unknown_chars(true)`: a glyph missing from
/// the face must not kill the whole line. `render_aligned` sizes the string
/// before drawing, so without this one unknown char errors that pass and the
/// entire line silently never inks (observed on device: any text carrying an
/// em dash drew nothing at all). Skip the glyph instead; the rest of the line
/// renders.
macro_rules! primary_font {
    ($(#[$doc:meta])* $name:ident, $face:ty) => {
        $(#[$doc])*
        const $name: FontRenderer =
            FontRenderer::new::<$face>().with_ignore_unknown_chars(true);
    };
}

primary_font!(
    /// Titles / headers: ~25 px cap height.
    TITLE,
    fonts::u8g2_font_inr24_mf
);
primary_font!(
    /// Bold title, for the bold weight of the title role.
    TITLE_BOLD,
    fonts::u8g2_font_inb24_mf
);
primary_font!(
    /// Section headings (`Block::Heading`): a bold face between body and title.
    /// One size for every heading level today — level→size is the upgrade path
    /// once structured documents drive it (see [`crate::doc::Block::Heading`]).
    HEADING,
    fonts::u8g2_font_inb19_mf
);
primary_font!(
    /// List row labels and reading surfaces: ~16 px cap height.
    BODY,
    fonts::u8g2_font_inr16_mf
);
primary_font!(
    /// Bold body, for bold inline runs on a reading surface.
    BODY_BOLD,
    fonts::u8g2_font_inb16_mf
);
primary_font!(
    /// Prompts and helper sentences: ~14 px proportional — readable at arm's
    /// length without competing with row labels.
    MEDIUM,
    fonts::u8g2_font_helvR14_tf
);
primary_font!(
    /// Bold medium, for emphasis in prompts.
    MEDIUM_BOLD,
    fonts::u8g2_font_helvB14_tf
);
primary_font!(
    /// Small print (footers, row values, sheet tabs): ~11 px.
    SMALL,
    fonts::u8g2_font_helvR10_tf
);
primary_font!(
    /// Bold small print.
    SMALL_BOLD,
    fonts::u8g2_font_helvB10_tf
);

/// The book body face: Luxi serif at the reading size, in the requested
/// weight/slant. Unlike the UI Integral face this family carries regular, bold,
/// italic *and* bold-italic across a size ladder (12/14/18/24 px), so a book
/// renders every emphasis combination in its true style. The `_tf` variants
/// cover ASCII + Latin-1 (accented Western-European text); General Punctuation
/// (em dash, curly quotes, ellipsis) and Greek come from the paired
/// [`supplement_renderer`] face instead, since no bundled u8g2 face carries
/// them.
const fn reading_font(size: ReadSize, weight: Weight, slant: Slant) -> FontRenderer {
    use fonts::*;
    let bold = matches!(weight, Weight::Bold);
    let italic = matches!(slant, Slant::Italic);
    let renderer = match (size, bold, italic) {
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
    };
    // The same ignore-unknown flag every primary face carries (see
    // [`primary_font!`]) — these renderers reach callers via [`font_renderer`].
    renderer.with_ignore_unknown_chars(true)
}

/// A concrete book heading face. Bold always; italic only when an emphasis span
/// inside a heading calls for it. Carries the primary faces' ignore-unknown
/// flag, like [`reading_font`].
const fn reading_heading_font(size: ReadSize, slant: Slant) -> FontRenderer {
    use fonts::*;
    let renderer = match (size, matches!(slant, Slant::Italic)) {
        (ReadSize::Small, false) => FontRenderer::new::<u8g2_font_lubB12_tf>(),
        (ReadSize::Small, true) => FontRenderer::new::<u8g2_font_lubBI12_tf>(),
        (ReadSize::Medium, false) => FontRenderer::new::<u8g2_font_lubB14_tf>(),
        (ReadSize::Medium, true) => FontRenderer::new::<u8g2_font_lubBI14_tf>(),
        (ReadSize::Large, false) => FontRenderer::new::<u8g2_font_lubB18_tf>(),
        (ReadSize::Large, true) => FontRenderer::new::<u8g2_font_lubBI18_tf>(),
        (ReadSize::ExtraLarge, false) => FontRenderer::new::<u8g2_font_lubB24_tf>(),
        (ReadSize::ExtraLarge, true) => FontRenderer::new::<u8g2_font_lubBI24_tf>(),
    };
    renderer.with_ignore_unknown_chars(true)
}

const fn reading_heading_size(font: Font) -> ReadSize {
    match font {
        Font::ReadingTitle(ReadSize::Small) => ReadSize::Large,
        Font::ReadingTitle(_) => ReadSize::ExtraLarge,
        Font::ReadingHeading(ReadSize::Small) => ReadSize::Medium,
        Font::ReadingHeading(_) => ReadSize::Large,
        Font::ReadingSubheading(ReadSize::Small) => ReadSize::Small,
        Font::ReadingSubheading(_) => ReadSize::Medium,
        _ => panic!("only reading heading roles have a heading size"),
    }
}

fn reading_line_advance(size: ReadSize) -> u32 {
    match size {
        ReadSize::Small => 24,
        ReadSize::Medium => 28,
        ReadSize::Large => 34,
        ReadSize::ExtraLarge => 44,
    }
}

fn heading_line_advance(size: ReadSize) -> u32 {
    match size {
        ReadSize::ExtraLarge => 46,
        _ => reading_line_advance(size),
    }
}

fn reading_baseline_drop(size: ReadSize) -> i32 {
    match size {
        ReadSize::Small => 3,
        ReadSize::Medium => 4,
        ReadSize::Large => 5,
        ReadSize::ExtraLarge => 6,
    }
}

fn heading_baseline_drop(size: ReadSize) -> i32 {
    match size {
        ReadSize::ExtraLarge => 7,
        _ => reading_baseline_drop(size),
    }
}

/// Horizontal advance of `text` in pixels for a concrete face — the measurement
/// [`text_width`] performs for the u8g2 roles. The primary renderers carry the
/// ignore-unknown flag, so a glyph the face lacks contributes `0`, exactly like
/// the skipped glyph at paint time.
fn width(font: &FontRenderer, text: &str) -> u32 {
    font.get_rendered_dimensions(text, Point::zero(), VerticalPosition::Center)
        .map_or(0, |d| d.advance.x.max(0) as u32)
}

/// The advance of one character through the supplement chain: the supplement
/// face for codepoints it exists to cover, the primary face otherwise. A glyph
/// neither face carries is `0` — the renderer skips it, so measuring it as
/// anything else would misalign the line.
fn char_advance(primary: &FontRenderer, supplement: Option<&FontRenderer>, ch: char) -> u32 {
    if needs_supplement(ch) {
        // The supplement renderer has no ignore flag, so an absent glyph is a
        // lookup error here rather than a zero-advance success.
        if let Some(advance) = supplement.and_then(|sup| glyph_advance(sup, ch)) {
            return advance;
        }
    }
    glyph_advance(primary, ch).unwrap_or(0)
}

/// The advance of a single character in `font`, or `None` if the lookup fails
/// (for a renderer without the ignore flag, that means the face has no glyph).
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
    fn heading_levels_form_three_readable_tiers_at_every_body_size() {
        for size in ReadSize::ALL {
            let body = Font::Reading(size);
            let h1 = body.reading_heading(1);
            let h2 = body.reading_heading(2);
            let h3 = body.reading_heading(3);
            assert!(h1.line_advance() > h2.line_advance(), "{size:?}: h1 <= h2");
            assert!(h2.line_advance() > h3.line_advance(), "{size:?}: h2 <= h3");
            assert_eq!(body.reading_heading(6), h3);
            assert!(text_width(h3, Weight::Regular, "Heading") > 0);
        }
    }

    #[test]
    fn a_missing_glyph_does_not_zero_the_whole_line_width() {
        // A glyph no face carries (CJK is outside both Luxi and the
        // supplement) must not zero the surrounding line's measure — the
        // paginator could never wrap it and the paragraph would run
        // off-screen. The absent glyph itself measures 0, matching the
        // renderer, which skips it.
        let f = Font::Reading(ReadSize::Large);
        let plain = text_width(f, Weight::Regular, "the quick brown fox jumps");
        let exotic = text_width(f, Weight::Regular, "the quick \u{4E2D} brown fox jumps");
        assert!(plain > 0);
        assert!(
            exotic > 0,
            "a line with an unknown glyph must not measure zero"
        );
        assert_eq!(
            char_width(f, Weight::Regular, Slant::Regular, '\u{4E2D}'),
            0,
            "a glyph neither face carries measures like the glass: nothing"
        );
    }

    #[test]
    fn general_punctuation_measures_real_widths_in_every_reading_face() {
        // Em dash, curly quotes and ellipsis come from the supplement face;
        // they must measure real, plausible advances (an em dash is about an
        // em wide) in all sizes, weights and slants — not zero, and not a
        // space stand-in.
        for size in ReadSize::ALL {
            let f = Font::Reading(size);
            for weight in [Weight::Regular, Weight::Bold] {
                for slant in [Slant::Regular, Slant::Italic] {
                    let em_dash = char_width(f, weight, slant, '\u{2014}');
                    let en_dash = char_width(f, weight, slant, '\u{2013}');
                    let quote = char_width(f, weight, slant, '\u{2019}');
                    let ellipsis = char_width(f, weight, slant, '\u{2026}');
                    assert!(
                        em_dash > 0,
                        "em dash missing in {size:?}/{weight:?}/{slant:?}"
                    );
                    assert!(
                        em_dash > en_dash,
                        "an em dash must be wider than an en dash ({size:?})"
                    );
                    assert!(quote > 0, "curly quote missing in {size:?}");
                    assert!(ellipsis > em_dash / 2, "ellipsis implausibly narrow");
                }
            }
        }
    }

    #[test]
    fn greek_letters_measure_real_widths_in_reading_and_heading_faces() {
        for size in ReadSize::ALL {
            for f in [Font::Reading(size), Font::ReadingHeading(size)] {
                for ch in ['\u{03B1}', '\u{03B2}', '\u{0393}', '\u{03A9}', '\u{03C6}'] {
                    let w = char_width(f, Weight::Regular, Slant::Regular, ch);
                    assert!(w > 0, "U+{:04X} missing in {f:?}", ch as u32);
                }
            }
        }
    }

    #[test]
    fn mixed_line_width_equals_the_sum_of_its_runs() {
        // render splits a mixed line into primary/supplement runs and places
        // each at the accumulated width of the previous ones — so the total
        // must equal the sum of the parts exactly, or glyphs would overlap.
        let f = Font::Reading(ReadSize::Medium);
        let (w, s) = (Weight::Regular, Slant::Regular);
        let total = text_width_styled(f, w, s, "said \u{2014} \u{2018}wait\u{2019}");
        let parts = ["said ", "\u{2014}", " ", "\u{2018}", "wait", "\u{2019}"]
            .iter()
            .map(|part| text_width_styled(f, w, s, part))
            .sum::<u32>();
        assert_eq!(total, parts);
    }

    #[test]
    fn thin_spaces_measure_narrower_than_a_word_space() {
        let f = Font::Reading(ReadSize::Large);
        let space = char_width(f, Weight::Regular, Slant::Regular, ' ');
        let thin = char_width(f, Weight::Regular, Slant::Regular, '\u{2009}');
        let zero_width = char_width(f, Weight::Regular, Slant::Regular, '\u{200B}');
        assert!(thin > 0, "thin space must keep a real advance");
        assert!(thin < space, "thin={thin} space={space}");
        assert_eq!(zero_width, 0, "zero-width space must not advance");
    }

    #[test]
    fn every_aa_face_covers_latin_punctuation_and_greek() {
        for size in ReadSize::ALL {
            for weight in [Weight::Regular, Weight::Bold] {
                for slant in [Slant::Regular, Slant::Italic] {
                    let font = aa_font(Font::Reading(size), weight, slant).unwrap();
                    assert!(font.ascent() > 0);
                    assert!(font.descent() < 0);
                    for ch in ['A', '\u{00E9}', '\u{2014}', '\u{03A9}'] {
                        let glyph = font.glyph(ch).unwrap_or_else(|| {
                            panic!("missing {ch:?} in {size:?}/{weight:?}/{slant:?}")
                        });
                        assert!(glyph.width > 0);
                        if ch != '\u{2014}' {
                            assert!(
                                (0..glyph.height).any(|y| {
                                    (0..glyph.width).any(|x| matches!(glyph.alpha(x, y), 1 | 2))
                                }),
                                "{ch:?} has no AA edge pixels"
                            );
                        }
                    }
                }
            }
        }
    }
}
