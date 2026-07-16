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
use ferris_hal::Button;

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

/// Open `file` from the corpus as the SD card's only book and fully decode
/// it — every spine section plus the page-map — so a section that fails to
/// decode fails the test and pages carry no transient "Decoding…" marker.
fn open_corpus_book(file: &str) -> Emulator {
    let bytes = std::fs::read(corpus_dir().join(file))
        .unwrap_or_else(|e| panic!("read corpus book {file}: {e}"));

    let store = MemoryStorage::new();
    store.seed(&format!("/{file}"), &bytes);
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
