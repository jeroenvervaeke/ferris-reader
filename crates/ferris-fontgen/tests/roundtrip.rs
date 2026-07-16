//! Validate the format code against the real fonts and the real renderer:
//!
//! 1. **Decoder vs `u8g2-fonts`** — every glyph of a regular and a bold-large
//!    Luxi face decodes to exactly the pixels and advance the crate's own
//!    renderer produces.
//! 2. **Encoder round trip** — all 16 Luxi reading faces survive
//!    decode → encode → decode bit-for-bit at the glyph level.

use std::collections::HashSet;
use std::convert::Infallible;

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::Rectangle;
use ferris_fontgen::u8g2;
use u8g2_fonts::types::{FontColor, VerticalPosition};
use u8g2_fonts::{fonts, Font, FontRenderer};

/// Collects the pixels a render touches; `DrawTarget` that never clips.
struct PixelCollector {
    ink: HashSet<(i32, i32)>,
}

impl PixelCollector {
    fn new() -> Self {
        Self {
            ink: HashSet::new(),
        }
    }
}

impl Dimensions for PixelCollector {
    fn bounding_box(&self) -> Rectangle {
        Rectangle::new(Point::new(-1000, -1000), Size::new(4000, 4000))
    }
}

impl DrawTarget for PixelCollector {
    type Color = BinaryColor;
    type Error = Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(p, color) in pixels {
            if color == BinaryColor::On {
                self.ink.insert((p.x, p.y));
            } else {
                self.ink.remove(&(p.x, p.y));
            }
        }
        Ok(())
    }
}

fn assert_glyphs_match_renderer<F: Font>(data: &'static [u8]) {
    let decoded = u8g2::decode(data).expect("bundled font decodes");
    let renderer = FontRenderer::new::<F>();
    let baseline = Point::new(100, 100);

    assert!(
        decoded.glyphs.len() > 100,
        "suspiciously few glyphs decoded"
    );
    for glyph in &decoded.glyphs {
        let ch = char::from_u32(glyph.encoding).expect("valid codepoint");

        let dims = renderer
            .get_rendered_dimensions(ch, baseline, VerticalPosition::Baseline)
            .expect("renderer knows the glyph");
        assert_eq!(
            i32::from(glyph.advance),
            dims.advance.x,
            "advance mismatch for U+{:04X}",
            glyph.encoding
        );

        let mut display = PixelCollector::new();
        renderer
            .render(
                ch,
                baseline,
                VerticalPosition::Baseline,
                FontColor::Transparent(BinaryColor::On),
                &mut display,
            )
            .expect("render succeeds");

        let mut expected = HashSet::new();
        let top = baseline.y - (i32::from(glyph.height) + i32::from(glyph.y_off));
        let left = baseline.x + i32::from(glyph.x_off);
        for row in 0..i32::from(glyph.height) {
            for col in 0..i32::from(glyph.width) {
                let idx = row as usize * usize::from(glyph.width) + col as usize;
                if glyph.bitmap[idx] {
                    expected.insert((left + col, top + row));
                }
            }
        }
        assert_eq!(
            display.ink, expected,
            "pixel mismatch for U+{:04X}",
            glyph.encoding
        );
    }
}

#[test]
fn decoder_reproduces_the_renderers_pixels_for_a_regular_face() {
    assert_glyphs_match_renderer::<fonts::u8g2_font_lubR12_tf>(
        <fonts::u8g2_font_lubR12_tf as Font>::DATA,
    );
}

#[test]
fn decoder_reproduces_the_renderers_pixels_for_a_bold_large_face() {
    assert_glyphs_match_renderer::<fonts::u8g2_font_lubB24_tf>(
        <fonts::u8g2_font_lubB24_tf as Font>::DATA,
    );
}

#[test]
fn all_sixteen_luxi_faces_round_trip_through_the_encoder() {
    let faces: &[&'static [u8]] = &[
        <fonts::u8g2_font_lubR12_tf as Font>::DATA,
        <fonts::u8g2_font_lubR14_tf as Font>::DATA,
        <fonts::u8g2_font_lubR18_tf as Font>::DATA,
        <fonts::u8g2_font_lubR24_tf as Font>::DATA,
        <fonts::u8g2_font_lubB12_tf as Font>::DATA,
        <fonts::u8g2_font_lubB14_tf as Font>::DATA,
        <fonts::u8g2_font_lubB18_tf as Font>::DATA,
        <fonts::u8g2_font_lubB24_tf as Font>::DATA,
        <fonts::u8g2_font_lubI12_tf as Font>::DATA,
        <fonts::u8g2_font_lubI14_tf as Font>::DATA,
        <fonts::u8g2_font_lubI18_tf as Font>::DATA,
        <fonts::u8g2_font_lubI24_tf as Font>::DATA,
        <fonts::u8g2_font_lubBI12_tf as Font>::DATA,
        <fonts::u8g2_font_lubBI14_tf as Font>::DATA,
        <fonts::u8g2_font_lubBI18_tf as Font>::DATA,
        <fonts::u8g2_font_lubBI24_tf as Font>::DATA,
    ];
    for (i, data) in faces.iter().enumerate() {
        let original = u8g2::decode(data).expect("bundled font decodes");
        let encoded = u8g2::encode(&original).expect("re-encode succeeds");
        let round_tripped = u8g2::decode(&encoded).expect("re-encoded font decodes");
        assert_eq!(
            original.glyphs, round_tripped.glyphs,
            "glyph mismatch in face #{i}"
        );
        assert_eq!(original.ascent, round_tripped.ascent);
        assert_eq!(original.descent, round_tripped.descent);
    }
}
