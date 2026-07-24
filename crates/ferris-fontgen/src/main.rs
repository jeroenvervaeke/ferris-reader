//! Generate two assets per reading face from Liberation Serif (SIL OFL):
//! the existing 1-bit General Punctuation/Greek u8g2 supplement and a compact
//! 2-bit anti-aliased face covering the Luxi face plus that supplement.
//!
//! Separate files rather than merged fonts because the Luxi license forbids
//! adding glyphs to the Luxi fonts; `ferris-core::typography` falls back to
//! the supplement per glyph run at measure and draw time.
//!
//! Usage (from the repo root; output is committed):
//!
//! ```text
//! cargo run -p ferris-fontgen -- \
//!     [--liberation-dir /usr/share/fonts/liberation] \
//!     [--out crates/ferris-core/fonts]
//! ```

use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::process::ExitCode;

use ferris_fontgen::{aa, raster, u8g2};
use u8g2_fonts::{fonts, Font};

/// Codepoints every supplement face carries (when Liberation covers them).
///
/// - U+2000..=U+200B, U+202F: typographic spaces (em/en/thin/hair, zero
///   width, narrow no-break) — blank glyphs whose real advances stop the
///   space-fallback from distorting spacing.
/// - U+2010..=U+2027: hyphens/dashes, curly quotes, daggers, bullet,
///   ellipsis — the General Punctuation the entity decoder emits.
/// - U+2030..=U+203A: per mille, primes, single guillemets.
/// - U+2044: fraction slash. U+20AC: euro. U+2122: trademark.
///   U+2212: minus sign.
/// - U+0384..=U+03CE: Greek — the alphabet plus the accented (tonos)
///   letters modern Greek text uses.
const CODEPOINT_RANGES: &[RangeInclusive<u32>] = &[
    0x0384..=0x03CE,
    0x2000..=0x200B,
    0x2010..=0x2027,
    0x202F..=0x202F,
    0x2030..=0x203A,
    0x2044..=0x2044,
    0x20AC..=0x20AC,
    0x2122..=0x2122,
    0x2212..=0x2212,
];

/// One supplement to generate: the Luxi face whose metrics it clones, the
/// Liberation style it rasterizes, and the output file stem.
struct Face {
    luxi_data: &'static [u8],
    liberation_file: &'static str,
    out_stem: &'static str,
}

macro_rules! face {
    ($luxi:ident, $style:literal, $stem:literal) => {
        Face {
            luxi_data: <fonts::$luxi as Font>::DATA,
            liberation_file: concat!("LiberationSerif-", $style, ".ttf"),
            out_stem: $stem,
        }
    };
}

const FACES: &[Face] = &[
    face!(u8g2_font_lubR12_tf, "Regular", "ferris_supR12"),
    face!(u8g2_font_lubR14_tf, "Regular", "ferris_supR14"),
    face!(u8g2_font_lubR18_tf, "Regular", "ferris_supR18"),
    face!(u8g2_font_lubR24_tf, "Regular", "ferris_supR24"),
    face!(u8g2_font_lubB12_tf, "Bold", "ferris_supB12"),
    face!(u8g2_font_lubB14_tf, "Bold", "ferris_supB14"),
    face!(u8g2_font_lubB18_tf, "Bold", "ferris_supB18"),
    face!(u8g2_font_lubB24_tf, "Bold", "ferris_supB24"),
    face!(u8g2_font_lubI12_tf, "Italic", "ferris_supI12"),
    face!(u8g2_font_lubI14_tf, "Italic", "ferris_supI14"),
    face!(u8g2_font_lubI18_tf, "Italic", "ferris_supI18"),
    face!(u8g2_font_lubI24_tf, "Italic", "ferris_supI24"),
    face!(u8g2_font_lubBI12_tf, "BoldItalic", "ferris_supBI12"),
    face!(u8g2_font_lubBI14_tf, "BoldItalic", "ferris_supBI14"),
    face!(u8g2_font_lubBI18_tf, "BoldItalic", "ferris_supBI18"),
    face!(u8g2_font_lubBI24_tf, "BoldItalic", "ferris_supBI24"),
];

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse(std::env::args().skip(1))?;

    for face in FACES {
        let metrics = u8g2::header_metrics(face.luxi_data)?;
        let ttf = std::fs::read(args.liberation_dir.join(face.liberation_file))?;
        let raster = raster::Rasterizer::new(&ttf, metrics.ascent as u8)
            .map_err(|e| format!("{}: {e}", face.liberation_file))?;

        let mut glyphs = Vec::new();
        let mut missing = Vec::new();
        for range in CODEPOINT_RANGES {
            for cp in range.clone() {
                let Some(ch) = char::from_u32(cp) else {
                    continue;
                };
                match raster.glyph(ch) {
                    Some(g) => glyphs.push(g),
                    None => missing.push(cp),
                }
            }
        }
        if glyphs.is_empty() {
            return Err(format!("{}: no glyphs rasterized", face.out_stem).into());
        }

        let (m0, m1) = u8g2::best_run_bits(&glyphs);
        let font = u8g2::FontData {
            bbx_mode: 0,
            m0,
            m1,
            ascent: metrics.ascent,
            descent: metrics.descent,
            ascent_para: metrics.ascent_para,
            descent_para: metrics.descent_para,
            glyphs,
        };
        let encoded = u8g2::encode(&font)?;

        let out_path = args.out_dir.join(format!("{}.u8g2font", face.out_stem));
        std::fs::write(&out_path, &encoded)?;
        println!(
            "{}: {} glyphs, {} bytes, px {:.2}, cap {}px{}",
            out_path.display(),
            font.glyphs.len(),
            encoded.len(),
            raster.px(),
            metrics.ascent,
            if missing.is_empty() {
                String::new()
            } else {
                format!(
                    ", skipped absent: {}",
                    missing
                        .iter()
                        .map(|cp| format!("U+{cp:04X}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            }
        );

        let primary = u8g2::decode(face.luxi_data)?;
        let mut aa_glyphs = Vec::new();
        let mut aa_missing = Vec::new();
        for encoding in primary
            .glyphs
            .iter()
            .chain(font.glyphs.iter())
            .map(|glyph| glyph.encoding)
        {
            let Some(ch) = char::from_u32(encoding) else {
                continue;
            };
            match raster.alpha_glyph(ch) {
                Some(glyph) => aa_glyphs.push(glyph),
                None => aa_missing.push(encoding),
            }
        }
        aa_glyphs.sort_by_key(|glyph| glyph.encoding);
        aa_glyphs.dedup_by_key(|glyph| glyph.encoding);
        let encoded = aa::encode(metrics.ascent, metrics.descent, &aa_glyphs)?;
        let aa_stem = face.out_stem.replacen("_sup", "_aa", 1);
        let out_path = args.out_dir.join(format!("{aa_stem}.aa2font"));
        std::fs::write(&out_path, &encoded)?;
        println!(
            "{}: {} glyphs, {} bytes{}",
            out_path.display(),
            aa_glyphs.len(),
            encoded.len(),
            if aa_missing.is_empty() {
                String::new()
            } else {
                format!(
                    ", skipped absent: {}",
                    aa_missing
                        .iter()
                        .map(|cp| format!("U+{cp:04X}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            }
        );
    }
    Ok(())
}

struct Args {
    liberation_dir: PathBuf,
    out_dir: PathBuf,
}

impl Args {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut liberation_dir = PathBuf::from("/usr/share/fonts/liberation");
        let mut out_dir = PathBuf::from("crates/ferris-core/fonts");
        while let Some(arg) = args.next() {
            let mut value = |name: &str| {
                args.next()
                    .ok_or_else(|| format!("{name} requires a value"))
            };
            match arg.as_str() {
                "--liberation-dir" => liberation_dir = PathBuf::from(value("--liberation-dir")?),
                "--out" => out_dir = PathBuf::from(value("--out")?),
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(Self {
            liberation_dir,
            out_dir,
        })
    }
}
