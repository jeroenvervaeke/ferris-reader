//! TTF → 1-bit u8g2 supplements and 2-bit anti-aliased glyphs via `fontdue`.
//!
//! The supplement face must sit on the Luxi face's baseline at the Luxi cap
//! height, so the pixel size is solved from the target cap height (the Luxi
//! header's `ascent`) rather than taken from the font name: rasterize `H`,
//! threshold, and search for the largest pixel size whose cap height still
//! fits the target.

use crate::{aa, u8g2::Glyph};

/// Ink threshold on fontdue's 0-255 coverage. At the small sizes we target,
/// 128 keeps strokes connected without bloating them.
const INK: u8 = 128;

pub struct Rasterizer {
    font: fontdue::Font,
    px: f32,
}

impl Rasterizer {
    /// Load `data` and solve the pixel size for `cap_height` (the paired Luxi
    /// face's `ascent` header field, i.e. the height of `A`).
    pub fn new(data: &[u8], cap_height: u8) -> Result<Self, String> {
        let font = fontdue::Font::from_bytes(data, fontdue::FontSettings::default())?;
        let px = solve_px(&font, cap_height)?;
        Ok(Self { font, px })
    }

    /// The solved pixel size — recorded in the tool's log so a regeneration
    /// can be compared against the committed fonts.
    pub fn px(&self) -> f32 {
        self.px
    }

    /// Rasterize `ch` to a u8g2 glyph, or `None` if the font has no glyph for
    /// it. Spacing characters come back with an empty bitmap and a real
    /// advance.
    pub fn glyph(&self, ch: char) -> Option<Glyph> {
        if self.font.lookup_glyph_index(ch) == 0 {
            return None;
        }
        let (metrics, coverage) = self.font.rasterize(ch, self.px);
        let ink = Bitmap::from_coverage(&coverage, metrics.width, metrics.height).trim();

        // u8g2 metrics: x_off is the left side bearing; y_off the (negative
        // below baseline) offset of the bottom row. fontdue's ymin is exactly
        // that bottom offset, xmin the bearing — adjusted by what trim shaved.
        let advance = metrics.advance_width.round() as i32;
        Some(Glyph {
            encoding: ch as u32,
            width: clamp_u8(ink.width, ch, "width"),
            height: clamp_u8(ink.height, ch, "height"),
            x_off: clamp_i8(metrics.xmin + ink.trimmed_left as i32, ch, "x offset"),
            y_off: clamp_i8(metrics.ymin + ink.trimmed_bottom as i32, ch, "y offset"),
            advance: clamp_i8(advance, ch, "advance"),
            bitmap: ink.pixels,
        })
    }

    /// Rasterize `ch` to four alpha levels for the anti-aliased reading face.
    pub fn alpha_glyph(&self, ch: char) -> Option<aa::Glyph> {
        if self.font.lookup_glyph_index(ch) == 0 {
            return None;
        }
        let (metrics, coverage) = self.font.rasterize(ch, self.px);
        let ink = AlphaBitmap::from_coverage(&coverage, metrics.width, metrics.height).trim();
        Some(aa::Glyph {
            encoding: ch as u32,
            width: clamp_u8(ink.width, ch, "width"),
            height: clamp_u8(ink.height, ch, "height"),
            x_off: clamp_i8(metrics.xmin + ink.trimmed_left as i32, ch, "x offset"),
            y_off: clamp_i8(metrics.ymin + ink.trimmed_bottom as i32, ch, "y offset"),
            levels: ink.pixels,
        })
    }
}

/// Search for the largest pixel size whose thresholded `H` is at most
/// `cap_height` rows tall, preferring an exact match. Cap heights move in
/// whole pixels, so the scan walks a fine grid over a generous range.
fn solve_px(font: &fontdue::Font, cap_height: u8) -> Result<f32, String> {
    let target = usize::from(cap_height);
    let mut exact: Option<f32> = None;
    let mut under: Option<f32> = None;
    let mut px = cap_height as f32 * 0.8;
    while px <= cap_height as f32 * 2.5 {
        let (metrics, coverage) = font.rasterize('H', px);
        let h = Bitmap::from_coverage(&coverage, metrics.width, metrics.height)
            .trim()
            .height;
        if h == target {
            exact = Some(px);
        } else if h < target {
            under = Some(px);
        } else {
            break;
        }
        px += 0.05;
    }
    // Cap heights move in whole pixels; if no size lands exactly on the
    // target (a rounding jump), the largest size still under it is the
    // closest visual match.
    exact
        .or(under)
        .ok_or_else(|| format!("no pixel size renders H at {cap_height} rows or fewer"))
}

fn clamp_u8(v: usize, ch: char, what: &str) -> u8 {
    u8::try_from(v).unwrap_or_else(|_| panic!("U+{:04X}: {what} {v} exceeds u8", ch as u32))
}

fn clamp_i8(v: i32, ch: char, what: &str) -> i8 {
    i8::try_from(v).unwrap_or_else(|_| panic!("U+{:04X}: {what} {v} exceeds i8", ch as u32))
}

/// A thresholded bitmap plus how much the trim moved its edges, so the glyph
/// offsets can follow.
struct Bitmap {
    pixels: Vec<bool>,
    width: usize,
    height: usize,
    trimmed_left: usize,
    trimmed_bottom: usize,
}

impl Bitmap {
    fn from_coverage(coverage: &[u8], width: usize, height: usize) -> Self {
        Self {
            pixels: coverage.iter().map(|&c| c >= INK).collect(),
            width,
            height,
            trimmed_left: 0,
            trimmed_bottom: 0,
        }
    }

    /// Drop empty border rows/columns (thresholding can blank fontdue's
    /// anti-aliased fringe), tracking the movement of the left and bottom
    /// edges for the glyph's bearing fields.
    fn trim(self) -> Self {
        let row_has_ink = |r: usize| (0..self.width).any(|c| self.pixels[r * self.width + c]);
        let col_has_ink = |c: usize| (0..self.height).any(|r| self.pixels[r * self.width + c]);

        let Some(top) = (0..self.height).find(|&r| row_has_ink(r)) else {
            // All blank: a spacing glyph.
            return Self {
                pixels: Vec::new(),
                width: 0,
                height: 0,
                trimmed_left: 0,
                trimmed_bottom: 0,
            };
        };
        // `top` proved ink exists, so the reverse searches always find a hit;
        // the unwraps cannot fail.
        let bottom = (0..self.height).rev().find(|&r| row_has_ink(r)).unwrap();
        let left = (0..self.width).find(|&c| col_has_ink(c)).unwrap();
        let right = (0..self.width).rev().find(|&c| col_has_ink(c)).unwrap();

        let width = right - left + 1;
        let height = bottom - top + 1;
        let mut pixels = Vec::with_capacity(width * height);
        for r in top..=bottom {
            for c in left..=right {
                pixels.push(self.pixels[r * self.width + c]);
            }
        }
        Self {
            pixels,
            width,
            height,
            trimmed_left: left,
            trimmed_bottom: self.height - 1 - bottom,
        }
    }
}

/// Four-level alpha bitmap. Coverage is rounded to the nearest of
/// transparent/light/dark/black, so sub-1/6 fringe noise stays transparent.
struct AlphaBitmap {
    pixels: Vec<u8>,
    width: usize,
    height: usize,
    trimmed_left: usize,
    trimmed_bottom: usize,
}

impl AlphaBitmap {
    fn from_coverage(coverage: &[u8], width: usize, height: usize) -> Self {
        Self {
            pixels: coverage
                .iter()
                .map(|&value| ((u16::from(value) + 42) / 85).min(3) as u8)
                .collect(),
            width,
            height,
            trimmed_left: 0,
            trimmed_bottom: 0,
        }
    }

    fn trim(self) -> Self {
        let row_has_ink = |r: usize| (0..self.width).any(|c| self.pixels[r * self.width + c] != 0);
        let col_has_ink = |c: usize| (0..self.height).any(|r| self.pixels[r * self.width + c] != 0);

        let Some(top) = (0..self.height).find(|&r| row_has_ink(r)) else {
            return Self {
                pixels: Vec::new(),
                width: 0,
                height: 0,
                trimmed_left: 0,
                trimmed_bottom: 0,
            };
        };
        let bottom = (0..self.height).rev().find(|&r| row_has_ink(r)).unwrap();
        let left = (0..self.width).find(|&c| col_has_ink(c)).unwrap();
        let right = (0..self.width).rev().find(|&c| col_has_ink(c)).unwrap();

        let width = right - left + 1;
        let height = bottom - top + 1;
        let mut pixels = Vec::with_capacity(width * height);
        for r in top..=bottom {
            for c in left..=right {
                pixels.push(self.pixels[r * self.width + c]);
            }
        }
        Self {
            pixels,
            width,
            height,
            trimmed_left: left,
            trimmed_bottom: self.height - 1 - bottom,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_drops_blank_borders_and_tracks_edges() {
        // 4x4 with a single ink pixel at row 1, col 2.
        let mut coverage = vec![0u8; 16];
        coverage[6] = 255;
        let trimmed = Bitmap::from_coverage(&coverage, 4, 4).trim();
        assert_eq!((trimmed.width, trimmed.height), (1, 1));
        assert_eq!(trimmed.pixels, vec![true]);
        assert_eq!(trimmed.trimmed_left, 2);
        assert_eq!(trimmed.trimmed_bottom, 2);
    }

    #[test]
    fn trim_turns_a_blank_bitmap_into_a_spacing_glyph() {
        let trimmed = Bitmap::from_coverage(&[0u8; 12], 3, 4).trim();
        assert_eq!((trimmed.width, trimmed.height), (0, 0));
        assert!(trimmed.pixels.is_empty());
    }

    #[test]
    fn alpha_bitmap_quantizes_and_trims_the_fringe() {
        let trimmed =
            AlphaBitmap::from_coverage(&[1, 42, 43, 127, 128, 212, 213, 255], 4, 2).trim();
        assert_eq!((trimmed.width, trimmed.height), (4, 2));
        assert_eq!(trimmed.pixels, vec![0, 0, 1, 1, 2, 2, 3, 3]);
    }
}
