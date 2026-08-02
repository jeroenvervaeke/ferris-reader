//! Golden-image snapshot tests over the committed public-domain EPUB corpus
//! (`testdata/books/` — see its README for provenance and licensing).
//!
//! Each book runs the full flow — library → open → background decode →
//! page-map → page — on the X3 profile (the panel this build targets), and
//! each snapshot page is pinned twice in `tests/snapshots/`:
//!
//! - **pixels** — the rendered frame as an insta binary snapshot (PNG), the
//!   exact glass the user sees;
//! - **layout** — the lowered scene (positioned draw primitives: text runs,
//!   fonts, weights, coordinates) as an insta text snapshot, in the same
//!   format the device serial `scene` dump uses, so a drift shows *what*
//!   moved in the diff instead of asking a human to eyeball two PNGs.
//!
//! Rendering is deterministic (fixed bitmap fonts, pure software pipeline),
//! so any drift is a real behaviour change: fonts, wrap, pagination, or the
//! decoder itself. A pixel drift with an unchanged scene isolates the change
//! to glyph rasterization; both drifting points at layout or content.
//!
//! On a mismatch insta writes the pending snapshot next to the accepted one —
//! review with:
//!
//! ```sh
//! cargo insta review   # or: cargo insta accept
//! ```

use std::path::{Path, PathBuf};

use ferris_core::render::Element;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{BatteryReading, Button, Clock};

mod common;

/// How many pages of each book are snapshot, starting at the first.
const PAGES: usize = 4;

/// One extra page well past the Project Gutenberg front matter, so each book
/// also fingerprints real body-text rendering (wrap, supplement glyphs),
/// not just the boilerplate opening pages.
const DEEP_PAGE: usize = 34;

#[test]
fn einstein_relativity_pg30155_first_pages_match_goldens() {
    snapshot_book("pg30155-images.epub");
}

#[test]
fn darwin_origin_pg2009_first_pages_match_goldens() {
    snapshot_book("pg2009.epub");
}

#[test]
fn table_torture_edge_cases_match_goldens() {
    let mut emu = open_corpus_book("test_tables_torture.epub");
    let mut captured = [false; 8];
    let mut position_words = 0;
    let mut all_text = String::new();
    let mut previous_was_grid = false;

    for page in 0..80 {
        let scene = emu.scene();
        let text = scene_text(&scene);
        position_words += scene
            .iter()
            .filter_map(|element| match element {
                Element::Text { text, .. } => Some(text.as_ref()),
                _ => None,
            })
            .flat_map(str::split_whitespace)
            .filter(|word| *word == "Position")
            .count();
        all_text.push_str(&text);
        all_text.push('\n');

        let grid = scene
            .iter()
            .any(|element| matches!(element, Element::TableBorders { .. }));
        capture_once(&emu, &mut captured[0], grid, "tables-narrow-grid");
        capture_once(
            &emu,
            &mut captured[1],
            grid && previous_was_grid,
            "tables-grid-page-break",
        );
        if text.contains("Table 6.1 Statistics") && !captured[2] {
            assert!(
                scene.iter().any(|element| matches!(
                    element,
                    Element::Text { text, align: ferris_core::typography::Align::Center, .. }
                        if text.contains("Table 6.1 Statistics")
                )),
                "caption is centered"
            );
            captured[2] = true;
        }
        capture_once(
            &emu,
            &mut captured[3],
            text.contains("Column 12"),
            "tables-wide-stacked",
        );
        capture_once(
            &emu,
            &mut captured[4],
            text.contains("Position management"),
            "tables-giant-cell",
        );
        capture_once(
            &emu,
            &mut captured[5],
            text.contains("inner A") || text.contains("inner B"),
            "tables-nested",
        );
        if text.contains("Apples") && !captured[6] {
            let apples_y = scene
                .iter()
                .find_map(|element| match element {
                    Element::Text { text, y, .. } if text.contains("Apples") => Some(*y),
                    _ => None,
                })
                .expect("normal-grid text");
            let leftmost = scene
                .iter()
                .filter_map(|element| match element {
                    Element::TableBorders {
                        xs, count, y, h, ..
                    } if *y <= apples_y && apples_y < *y + i32::from(*h) => {
                        xs.iter().take(*count as usize).copied().min()
                    }
                    _ => None,
                })
                .min()
                .map(i32::from)
                .expect("normal grid has vertical borders");
            assert!(
                leftmost > 24, // reader content margin
                "content-fit table is centered, not stretched"
            );
            captured[6] = true;
        }
        if text.contains("2005-2021 Summary") && !captured[7] {
            let summary_y = scene
                .iter()
                .find_map(|element| match element {
                    Element::Text { text, y, .. } if text.contains("2005-2021 Summary") => Some(*y),
                    _ => None,
                })
                .expect("colspan header text");
            let boundaries: usize = scene
                .iter()
                .filter(|element| match element {
                    Element::TableBorders { y, h, .. } => {
                        *y <= summary_y && summary_y < *y + i32::from(*h)
                    }
                    _ => false,
                })
                .map(|element| match element {
                    Element::TableBorders { count, .. } => usize::from(*count),
                    _ => 0,
                })
                .sum();
            assert_eq!(boundaries, 2, "colspan suppresses interior borders");
            snapshot_page(&emu, "tables-colspan");
            captured[7] = true;
        }
        previous_was_grid = grid;

        if text.contains("· End ·") {
            break;
        }
        emu.press(Button::Down);
        assert!(page < 79, "table fixture did not reach its final page");
    }

    assert!(captured.into_iter().all(|done| done), "{captured:?}");
    assert_eq!(position_words, 30, "giant cell text was lost or repeated");
    for needle in ["inner A", "inner B", "inner C", "inner D", "tail text."] {
        assert!(
            all_text.contains(needle),
            "missing nested-table text {needle:?}"
        );
    }
    assert_eq!(
        all_text.matches("1332").count(),
        2,
        "wide stacked table dropped a cell"
    );
}

/// The corpus exists for Greek *symbols inside English prose* (β-rays, Δt,
/// π, ρ — the supplement reading faces), not for front matter: page forward
/// to the first page that actually draws a Greek glyph and golden it.
#[test]
fn einstein_relativity_pg30155_greek_symbol_page_matches_golden() {
    let mut emu = open_corpus_book("pg30155-images.epub");
    let has_greek = |emu: &Emulator| {
        emu.scene().iter().any(|e| match e {
            Element::Text { text, .. } => {
                text.chars().any(|c| ('\u{0370}'..='\u{03FF}').contains(&c))
            }
            _ => false,
        })
    };
    let mut turned = 0;
    while !has_greek(&emu) {
        let before = emu.gray_frame().pixels;
        emu.press(Button::Down);
        turned += 1;
        assert!(
            emu.gray_frame().pixels != before,
            "reached the end of the book after {turned} pages without a Greek glyph"
        );
    }
    snapshot_page(&emu, "pg30155-images-greek");
}

#[test]
fn einstein_relativity_formula_pages_match_goldens() {
    let mut emu = open_corpus_book("pg30155-images.epub");
    for _ in 0..90 {
        emu.press(Button::Down);
    }
    snapshot_page(&emu, "pg30155-images-formula");

    for _ in 90..127 {
        emu.press(Button::Down);
    }
    snapshot_page(&emu, "pg30155-images-energy-formula");
}

#[test]
fn epub_heading_and_code_typography_matches_golden() {
    use ferris_core::typography::{Font, ReadSize};

    let bytes = common::epub_bytes(&[(
        "formatting",
        "<h1>Primary heading</h1>\
         <h2>Secondary heading</h2>\
         <h3>Tertiary heading</h3>\
         <p>Use <code>let answer = 42;</code> inside ordinary prose.</p>\
         <pre>fn main() {\n    let first = 10;\n    let wrapped_value = first + 234567890123456789;\n}</pre>",
    )]);
    let emu = open_book("formatting.epub", &bytes);
    let scene = emu.scene();

    for (text, font) in [
        ("Primary heading", Font::ReadingTitle(ReadSize::Large)),
        ("Secondary heading", Font::ReadingHeading(ReadSize::Large)),
        ("Tertiary heading", Font::ReadingSubheading(ReadSize::Large)),
        ("let answer = 42;", Font::ReadingCode),
    ] {
        assert!(
            scene
                .iter()
                .any(|element| matches!(element, Element::Text { text: got, font: got_font, .. } if got == text && *got_font == font)),
            "{text:?} did not render in {font:?}"
        );
    }
    assert!(
        scene.iter().any(
            |element| matches!(element, Element::Text { text, font: Font::ReadingCode, .. } if text.starts_with("    let first"))
        ),
        "pre indentation did not reach the monospace renderer"
    );
    snapshot_page(&emu, "epub-heading-code");
}

#[test]
fn inline_delta_and_options_table_match_golden() {
    let bytes = options_epub();
    let emu = open_book("The Volatility Field Manual.epub", &bytes);
    assert!(
        emu.scene()
            .iter()
            .any(|element| matches!(element, Element::Image { .. })),
        "inline delta is rendered as an image"
    );
    assert!(
        emu.scene()
            .iter()
            .any(|element| matches!(element, Element::TableBorders { .. })),
        "entry sheet is rendered as a table"
    );
    snapshot_page(&emu, "options-inline-delta-table");
}

#[test]
fn website_screenshots_match_x3_output_with_status_bar() {
    let mut einstein = open_corpus_book("pg30155-images.epub");
    add_demo_status(&mut einstein);
    assert_website_asset(&einstein, "einstein-cover.png");

    for _ in 0..90 {
        einstein.press(Button::Down);
    }
    assert_website_asset(&einstein, "einstein-coordinate-figure.png");

    for _ in 90..127 {
        einstein.press(Button::Down);
    }
    assert_website_asset(&einstein, "einstein-energy-formula.png");
    drop(einstein);

    let bytes = options_epub();
    let mut options = open_book("The Volatility Field Manual.epub", &bytes);
    add_demo_status(&mut options);
    assert_website_asset(&options, "volatility-field-manual.png");
}

fn options_epub() -> Vec<u8> {
    let delta = delta_png();
    common::epub_bytes_with_images(
        &[(
            "options",
            "<h2>7.3 Selecting a 16 Delta Put</h2>\
             <p>For the model portfolio, compare one 45 DTE put near <img src=\"delta.png\"/> = -0.16.</p>\
             <table><caption>Table 7.2 — Short-put entry worksheet</caption>\
             <tr><th>Field</th><th>Example</th><th>Purpose</th></tr>\
             <tr><td>Position</td><td>Short put</td><td>Credit received</td></tr>\
             <tr><td>Put delta</td><td>-0.16</td><td>OTM strike</td></tr>\
             <tr><td>Expiry</td><td>45 DTE</td><td>Time horizon</td></tr>\
             <tr><td>Review</td><td>21 DTE</td><td>Recheck risk</td></tr></table>\
             <p><b>Risk note.</b> Losses can be substantial if the underlying falls; assignment remains possible. This example is illustrative, not a recommendation.</p>\
             <p><b>Position sizing.</b> Keep exposure small enough to carry assignment without forced selling.</p>",
        )],
        &[("delta.png", &delta)],
    )
}

fn add_demo_status(emu: &mut Emulator) {
    emu.set_battery(BatteryReading {
        percent: 76,
        millivolts: 3900,
        milliamps: -120,
    })
    .expect("X3 has a fuel gauge");
    emu.set_clock(Clock::new(10, 30).expect("valid demo time"))
        .expect("X3 has an RTC");
}

fn assert_website_asset(emu: &Emulator, name: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../website/public/assets")
        .join(name);
    let actual = emu.gray_frame().to_png();
    if std::env::var_os("UPDATE_WEBSITE_SCREENSHOTS").is_some() {
        std::fs::write(&path, &actual).expect("update website screenshot");
    }
    assert_eq!(
        std::fs::read(&path).expect("read website screenshot"),
        actual,
        "{name} is stale; rerun with UPDATE_WEBSITE_SCREENSHOTS=1"
    );
}

fn delta_png() -> Vec<u8> {
    const SIZE: u32 = 28;
    let mut pixels = vec![255; (SIZE * SIZE) as usize];
    for y in 3..24 {
        let half = (y - 3) / 2;
        let left = 14 - half;
        let right = 14 + half;
        for x in 0..SIZE {
            if x.abs_diff(left) <= 1
                || x.abs_diff(right) <= 1
                || (y >= 22 && left <= x && x <= right)
            {
                pixels[(y * SIZE + x) as usize] = 0;
            }
        }
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, SIZE, SIZE);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("PNG header");
        writer.write_image_data(&pixels).expect("PNG pixels");
    }
    png
}

/// Snapshot each of the first [`PAGES`] pages of `file`, plus the
/// [`DEEP_PAGE`] body-text page.
fn snapshot_book(file: &str) {
    let stem = file.strip_suffix(".epub").unwrap_or(file);
    let mut emu = open_corpus_book(file);

    let mut current = 0;
    for page in (0..PAGES).chain([DEEP_PAGE]) {
        for _ in current..page {
            emu.press(Button::Down);
        }
        current = page;
        assert!(
            emu.ink_coverage() > 0.0,
            "{stem} page {page} rendered blank"
        );
        snapshot_page(&emu, &format!("{stem}-page{page}"));
    }
}

/// Pin one page under `name`, twice: the rendered pixels as a PNG binary
/// snapshot, and the lowered scene as a text snapshot (`<name>-scene`) in the
/// device serial dump format. The scene carries no framebuffer hash (the
/// serial channel uses it to prove a dump was presented; here the PNG *is*
/// the presented pixels), so the text snapshot stays purely structural.
fn snapshot_page(emu: &Emulator, name: &str) {
    insta::assert_binary_snapshot!(&format!("{name}.png"), emu.gray_frame().to_png());
    let mut scene = String::new();
    ferris_core::debug::write_scene(&mut scene, &emu.scene(), 0).expect("write scene dump");
    // Drop the header's constant fb=0x00000000 so the dump reads as layout,
    // not as a (meaningless here) presentation fingerprint.
    let scene = scene.replace(" fb=0x00000000", "");
    insta::assert_snapshot!(format!("{name}-scene"), scene);
}

fn capture_once(emu: &Emulator, captured: &mut bool, condition: bool, name: &str) {
    if condition && !*captured {
        snapshot_page(emu, name);
        *captured = true;
    }
}

fn scene_text(scene: &[Element<'_>]) -> String {
    scene
        .iter()
        .filter_map(|element| match element {
            Element::Text { text, .. } => Some(text.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Open `file` from the corpus as the SD card's only book and fully decode
/// it — every spine section plus the page-map — so a section that fails to
/// decode fails the test and pages carry no transient "Decoding…" marker.
fn open_corpus_book(file: &str) -> Emulator {
    let bytes = std::fs::read(corpus_dir().join(file))
        .unwrap_or_else(|e| panic!("read corpus book {file}: {e}"));
    open_book(file, &bytes)
}

fn open_book(file: &str, bytes: &[u8]) -> Emulator {
    let store = MemoryStorage::new();
    store.seed(&format!("/{file}"), bytes);
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Home -> Library
    assert_eq!(emu.activity(), "library");
    emu.press(Button::Confirm); // the corpus book -> reader
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    emu
}

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/books")
}
