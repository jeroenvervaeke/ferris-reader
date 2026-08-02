//! Reader flows, driven through the real application core: opening a book from
//! the library, paging forward and back, resuming at the saved place across a
//! "reboot", the end-of-book state, empty books, EPUB (decoded incrementally in
//! the background to a block cache) and the Markdown notice.
//!
//! Pages are compared by their rendered pixels (`gray_frame`): the reader has
//! no state accessor, so "the page changed" / "we came back to the same page"
//! is observed exactly as a human would see it on the panel.

use std::path::PathBuf;

use ferris_core::render::Element;
use ferris_core::state_paths::PROGRESS_PATH;
use ferris_core::typography::{text_width, Align, Slant, Weight};
use ferris_core::Rotation;
use ferris_emulator::{
    CountingStorage, DeviceProfile, DirStorage, Emulator, LatencyModel, MemoryStorage,
    StorageMetrics,
};
use ferris_hal::Button;

mod common;
#[path = "reader_flow/contents.rs"]
mod contents;
#[path = "reader_flow/jump.rs"]
mod jump;
#[path = "reader_flow/progress.rs"]
mod progress;
#[path = "reader_flow/reading_settings.rs"]
mod reading_settings;
#[path = "reader_flow/restore.rs"]
mod restore;
use common::{epub_bytes, epub_bytes_titled, epub_bytes_with_nav, epub_bytes_with_toc};

/// Dump the screen to `target/tmp/ui-snapshots/<name>.png` for human review.
fn snapshot(emu: &Emulator, name: &str) {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("ui-snapshots")
        .join(format!("{name}.png"));
    emu.save_png(&path).expect("write snapshot png");
}

/// A book of real prose (word wrapping is only exercised by lines longer than
/// the screen). Long enough to span several pages, each visually distinct.
fn multi_page_book() -> String {
    let paragraph = "The lantern swayed against the low grey sky as the road wound down toward \
        the harbour, past shuttered houses and the long line of empty market stalls, while the \
        wind carried the smell of salt and coal smoke over the rooftops and the last of the \
        daylight slipped quietly away behind the hills. ";
    (0..40)
        .map(|i| format!("Chapter {i}. {paragraph}\n\n"))
        .collect()
}

/// The rendered reading-body pixels — a page fingerprint for equality checks.
/// Reader chrome is intentionally ignored: its status can change while an EPUB
/// page itself stays put.
fn frame(emu: &Emulator) -> Vec<u8> {
    let (width, _) = emu.screen_size();
    let mut pixels = emu.gray_frame().pixels;
    let strip = pixels.len().min(width as usize * 64);
    pixels[..strip].fill(255);
    pixels
}

fn scene_has_sheet_text(emu: &Emulator, expected: &str) -> bool {
    let (_, height) = emu.screen_size();
    emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, y, .. } if text == expected && *y > height as i32 - 100),
    )
}

fn scene_has_text(emu: &Emulator, expected: &str) -> bool {
    emu.scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text.contains(expected)))
}

/// Boot X4 on `store`, open the Library, and select the single book at the
/// root (index 0), landing in the reader — settled to its first content, as
/// the device's idle slices do right after the sliced open (#48). Tests that
/// need the unsettled just-opened state drive the emulator by hand.
fn open_book(store: MemoryStorage) -> Emulator {
    open_book_on(DeviceProfile::x4(), store)
}

fn open_book_on(profile: DeviceProfile, store: MemoryStorage) -> Emulator {
    let mut emu = Emulator::with_storage(profile, Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Library
    assert_eq!(emu.activity(), "library");
    emu.press(Button::Confirm); // the one book -> reader
    assert_eq!(emu.activity(), "reader");
    common::settle_open(&mut emu);
    emu
}

#[test]
fn opens_a_text_book_and_renders_content() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);
    assert!(emu.ink_coverage() > 0.0, "reader must draw text");
    snapshot(&emu, "x4-reader-page0");
    emu.press(Button::Down);
    snapshot(&emu, "x4-reader-page1");
}

#[test]
fn reader_refresh_button_scrubs_white_without_turning_the_page() {
    use ferris_hal::RefreshMode;

    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);
    let page = frame(&emu);
    let timings = DeviceProfile::x4().timings;

    emu.press(Button::Confirm); // Menu
    assert!(emu
        .scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text == "Clean screen")));
    emu.press(Button::Down); // Reading settings
    emu.press(Button::Down); // Clean screen
    let before = emu.display_busy_ms();
    emu.press(Button::Confirm); // Clean screen

    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    assert_eq!(
        emu.display_busy_ms() - before,
        timings.half_ms * 2,
        "manual screen cleaning scrubs white before driving every pixel to target"
    );
    assert_eq!(frame(&emu), page);
}

#[test]
fn clean_screen_label_fits_both_profiles_and_orientations() {
    for profile in [DeviceProfile::x3(), DeviceProfile::x4()] {
        let store = MemoryStorage::new();
        store.seed("/book.txt", multi_page_book().as_bytes());
        let mut emu = open_book_on(profile, store);
        for rotation in [Rotation::Portrait, Rotation::LandscapeCcw] {
            emu.set_rotation(rotation);
            emu.press(Button::Confirm);
            let (width, _) = emu.screen_size();
            let (font, weight, x) = emu
                .scene()
                .iter()
                .find_map(|element| match element {
                    Element::Text {
                        text,
                        font,
                        weight,
                        x,
                        ..
                    } if text == "Clean screen" => Some((*font, *weight, *x)),
                    _ => None,
                })
                .expect("clean-screen action");
            assert!(x >= 0 && x + text_width(font, weight, "Clean screen") as i32 <= width as i32);
            emu.press(Button::Back);
        }
    }
}

#[test]
fn text_antialias_uses_gray_edges_and_the_existing_scrub_cadence() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;
    use ferris_emulator::{DARK_GRAY, LIGHT_GRAY};
    use ferris_hal::RefreshMode;

    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    store.seed(
        SETTINGS_PATH,
        &Settings {
            text_antialias: true,
            ..Settings::default()
        }
        .encode(),
    );

    let mut emu = open_book(store);
    assert_eq!(
        emu.gray_refreshes(),
        1,
        "the first text page gets one gray pass"
    );
    assert!(
        emu.gray_frame()
            .pixels
            .iter()
            .any(|pixel| matches!(*pixel, LIGHT_GRAY | DARK_GRAY)),
        "glyph edges reach the composed glass as gray pixels"
    );
    snapshot(&emu, "x4-reader-text-antialias");

    emu.press(Button::Down);
    assert_eq!(emu.gray_refreshes(), 2, "one gray refresh per text page");
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Half),
        "the page after gray uses the existing residue scrub"
    );

    emu.press(Button::Confirm); // Menu
    emu.press(Button::Down); // Reading settings
    emu.press(Button::Down); // Clean screen
    let gray_before_refresh = emu.gray_refreshes();
    emu.press(Button::Confirm); // Clean screen
    assert_eq!(
        emu.gray_refreshes(),
        gray_before_refresh,
        "manual screen cleaning stops after the clean black/white repaint"
    );
    assert!(
        emu.gray_frame()
            .pixels
            .iter()
            .all(|pixel| matches!(*pixel, 0 | 255)),
        "manual screen cleaning leaves no grayscale pass on the glass"
    );
}

#[test]
fn text_antialias_off_keeps_text_pages_on_the_bw_path() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);

    assert_eq!(emu.gray_refreshes(), 0);
    emu.press(Button::Down);
    assert_eq!(emu.gray_refreshes(), 0);
    assert!(
        emu.gray_frame()
            .pixels
            .iter()
            .all(|pixel| matches!(*pixel, 0 | 255)),
        "default text pages stay pure black/white"
    );
}

#[test]
fn x3_text_antialias_setting_stays_on_the_bw_path() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    store.seed(
        SETTINGS_PATH,
        &Settings {
            text_antialias: true,
            ..Settings::default()
        }
        .encode(),
    );
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    common::settle_open(&mut emu);

    assert_eq!(emu.gray_refreshes(), 0);
    emu.press(Button::Down);
    assert_eq!(emu.gray_refreshes(), 0);
    assert!(
        emu.gray_frame()
            .pixels
            .iter()
            .all(|pixel| matches!(*pixel, 0 | 255)),
        "X3 text pages stay pure black/white even when text antialiasing is enabled"
    );
}

#[test]
fn paging_forward_then_back_returns_to_the_same_pages() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);

    let page0 = frame(&emu);
    emu.press(Button::Down); // -> page 1
    let page1 = frame(&emu);
    assert_ne!(page0, page1, "Next must turn the page");
    emu.press(Button::Down); // -> page 2
    let page2 = frame(&emu);
    assert_ne!(page1, page2, "Next must keep advancing");

    // Back retraces the exact pages seen on the way forward.
    emu.press(Button::Up); // -> page 1
    assert_eq!(frame(&emu), page1, "Prev returns to the previous page");
    emu.press(Button::Up); // -> page 0
    assert_eq!(frame(&emu), page0, "Prev returns to the first page");
}

#[test]
fn prev_on_the_first_page_is_inert() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);

    let before = frame(&emu);
    let frames = emu.frames().len();
    emu.press(Button::Up); // nothing before the first page
    assert_eq!(
        frame(&emu),
        before,
        "first-page Prev must not change the screen"
    );
    assert_eq!(
        emu.frames().len(),
        frames,
        "first-page Prev must not repaint"
    );
}

#[test]
fn a_short_book_is_one_page_and_next_is_inert_at_the_end() {
    let store = MemoryStorage::new();
    store.seed("/note.txt", b"just a few words on a single page");
    let mut emu = open_book(store);

    let page = frame(&emu);
    snapshot(&emu, "x4-reader-end");
    let frames = emu.frames().len();
    emu.press(Button::Down); // already at the end
    assert_eq!(
        frame(&emu),
        page,
        "end-of-book Next must not change the screen"
    );
    assert_eq!(
        emu.frames().len(),
        frames,
        "end-of-book Next must not repaint"
    );
}

#[test]
fn a_turned_page_autosaves_without_an_exit() {
    // The bug class: reflash / dead battery / yanked card mid-book used to
    // roll the reader back to its last Back-exit. Once storage goes idle the
    // background loop persists the place on its own.
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let autosaved_page = {
        let mut emu = open_book(store.clone());
        emu.press(Button::Down);
        emu.press(Button::Down);
        let page = frame(&emu);
        emu.run_background_to_idle(); // the async idle-instant save
        page
        // dropped with NO Back press — the mid-book reboot
    };
    let second = open_book(store);
    assert_eq!(
        frame(&second),
        autosaved_page,
        "the place survives a reboot without an exit"
    );
}

#[test]
fn every_autosave_trigger_reuses_the_session_progress_model() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let counted = CountingStorage::new(store, LatencyModel::X3_SD);
    let probe = counted.probe();
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(counted));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    common::settle_open(&mut emu);

    let assert_one_save_without_reload = |metrics: StorageMetrics| {
        assert_eq!(
            metrics.read_file_calls, 0,
            "an autosave must not reload progress"
        );
        assert_eq!(metrics.write_file_calls, 1, "one trigger writes once");
    };

    probe.reset();
    emu.press(Button::Down);
    emu.run_background_to_idle();
    assert_one_save_without_reload(probe.snapshot());

    probe.reset();
    emu.press(Button::Down);
    emu.tick();
    emu.step_background();
    assert_one_save_without_reload(probe.snapshot());

    probe.reset();
    emu.press(Button::Down);
    emu.press(Button::Power);
    assert_one_save_without_reload(probe.snapshot());

    emu.press(Button::Power);
    probe.reset();
    emu.press(Button::Down);
    emu.press(Button::Back);
    assert_one_save_without_reload(probe.snapshot());
}

#[test]
fn the_dwell_heartbeat_persists_the_place_while_storage_is_busy() {
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let dwelled_page = {
        let mut emu = open_book(store.clone());
        emu.press(Button::Down);
        assert!(
            emu.has_background_work(),
            "the decode (or its follow-up work) is still running"
        );
        let page = frame(&emu);
        emu.tick(); // the shell's 10s dwell heartbeat
        emu.step_background(); // the triggered save jumps the queue
        page
    };
    let second = open_book(store);
    second.has_background_work(); // (reopen re-decodes; the place is what matters)
    assert_eq!(
        frame(&second),
        dwelled_page,
        "one heartbeat plus one slice makes the place durable mid-decode"
    );
}

#[test]
fn sleeping_saves_the_place() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let slept_page = {
        let mut emu = open_book(store.clone());
        emu.press(Button::Down);
        emu.press(Button::Down);
        emu.press(Button::Down);
        let page = frame(&emu);
        emu.press(Button::Power); // sleep = "I put the book down"
        page
        // battery dies overnight: no wake, no Back
    };
    let second = open_book(store);
    assert_eq!(
        frame(&second),
        slept_page,
        "sleep must persist the place before the panel powers down"
    );
}

#[test]
fn an_empty_book_opens_and_exits_cleanly() {
    let store = MemoryStorage::new();
    store.seed("/empty.txt", b"");
    let mut emu = open_book(store);
    // Renders (at least the title strip / end marker) and stays navigable.
    assert!(emu.ink_coverage() > 0.0);
    emu.press(Button::Down); // inert
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
}

#[test]
fn opens_an_epub_and_pages_its_decoded_text() {
    let store = MemoryStorage::new();
    // A chapter long enough to span several pages, then a short one, so paging
    // crosses a spine boundary.
    let long = "This is a sentence from the very first chapter. ".repeat(60);
    store.seed(
        "/book.epub",
        &epub_bytes(&[
            ("Ch1", &format!("<h1>Chapter One</h1><p>{long}</p>")),
            ("Ch2", "<p>The brief second chapter.</p>"),
        ]),
    );
    let mut emu = open_book(store.clone());
    // The first section renders after the open's first slices — before the
    // whole book is decoded.
    assert!(
        emu.ink_coverage() > 0.0,
        "an epub must render its first section"
    );
    assert!(
        emu.has_background_work(),
        "the second section is still decoding in the background"
    );
    snapshot(&emu, "x4-reader-epub-page0");

    let page0 = frame(&emu);
    emu.press(Button::Down);
    assert_ne!(
        frame(&emu),
        page0,
        "Next must page through the decoded epub"
    );
    snapshot(&emu, "x4-reader-epub-page1");

    // Let the background decode finish; the whole book is then paged.
    emu.run_background_to_idle();
    assert!(!emu.has_background_work(), "background decode completes");

    // A renderable epub persists its reading position, like a .txt.
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
    assert!(
        store.file(PROGRESS_PATH).is_some(),
        "an epub must persist its reading position"
    );
}

#[test]
fn epub_lists_render_markers_numbering_and_nested_indentation() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[(
            "lists",
            "<p>Before.</p><ul><li><p>Outer one</p></li><li><p>Outer two</p>\
             <ol start='3'><li><p>Nested three</p></li></ol></li></ul><p>After.</p>",
        )]),
    );
    let emu = open_book(store);
    let scene = emu.scene();
    let text = |wanted: &str| {
        scene.iter().find_map(|element| match element {
            Element::Text {
                text, x, y, align, ..
            } if text == wanted => Some((*x, *y, *align)),
            _ => None,
        })
    };

    let outer = text("Outer one").expect("outer list item");
    let nested = text("Nested three").expect("nested ordered item");
    assert!(nested.0 > outer.0, "nested item is indented");
    let bullets: Vec<_> = scene
        .iter()
        .filter_map(|element| match element {
            Element::Text {
                text,
                x,
                y,
                align: Align::Right,
                ..
            } if text == "•" => Some((*x, *y)),
            _ => None,
        })
        .collect();
    assert_eq!(bullets.len(), 2);
    let ordinal = text("3.").expect("ordered-list marker");
    assert_eq!(ordinal.2, Align::Right);
    assert!(bullets[0].0 < outer.0 && ordinal.0 < nested.0);

    let marker_points = [bullets[0], bullets[1], (ordinal.0, ordinal.1)];
    drop(scene);
    let glass = emu.gray_frame();
    for (x, y) in marker_points {
        let inked = ((y - 24).max(0) as u32..(y + 24).max(0) as u32)
            .flat_map(|py| ((x - 40).max(0) as u32..x.max(0) as u32).map(move |px| (px, py)))
            .any(|(px, py)| {
                glass
                    .pixels
                    .get((py * glass.width + px) as usize)
                    .is_some_and(|pixel| *pixel < 255)
            });
        assert!(inked, "list marker reaches the visible framebuffer");
    }
    snapshot(&emu, "x4-reader-epub-lists");
}

#[test]
fn epub_blockquotes_render_nested_indentation_and_bars_on_glass() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[(
            "quotes",
            "<p>Before.</p><blockquote><p>Outer quotation.</p>\
             <blockquote><p>Nested quotation.</p></blockquote></blockquote>\
             <p>After.</p>",
        )]),
    );
    let emu = open_book(store);
    let scene = emu.scene();
    let text_x = |wanted: &str| {
        scene.iter().find_map(|element| match element {
            Element::Text { text, x, .. } if text == wanted => Some(*x),
            _ => None,
        })
    };
    let before = text_x("Before.").expect("ordinary paragraph");
    let outer = text_x("Outer quotation.").expect("outer quote");
    let nested = text_x("Nested quotation.").expect("nested quote");
    assert!(outer > before, "a quote is indented");
    assert!(nested > outer, "a nested quote is indented further");

    let bars: Vec<_> = scene
        .iter()
        .filter_map(|element| match element {
            Element::QuoteBars {
                x,
                y,
                h,
                count,
                step,
            } => Some((*x, *y, *h, *count, *step)),
            _ => None,
        })
        .collect();
    assert_eq!(bars.iter().map(|bar| bar.3).collect::<Vec<_>>(), [1, 2]);
    drop(scene);

    let glass = emu.gray_frame();
    for (x, y, h, count, step) in bars {
        for bar in 0..count {
            let px = x + i32::from(bar) * i32::from(step);
            let inked = (y.max(0) as u32..(y + h as i32).max(0) as u32).any(|py| {
                glass
                    .pixels
                    .get((py * glass.width + px.max(0) as u32) as usize)
                    .is_some_and(|pixel| *pixel < 255)
            });
            assert!(inked, "every quote bar reaches the visible framebuffer");
        }
    }
    snapshot(&emu, "x4-reader-epub-blockquotes");
}

#[test]
fn epub_spine_sections_start_on_fresh_screens() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[
            ("first", "<p>FIRST CHAPTER ONLY.</p>"),
            ("second", "<p>SECOND CHAPTER ONLY.</p>"),
        ]),
    );
    let mut emu = open_book(store);
    emu.run_background_to_idle();

    let has = |emu: &Emulator, needle: &str| {
        emu.scene()
            .iter()
            .any(|element| matches!(element, Element::Text { text, .. } if text.contains(needle)))
    };
    assert!(has(&emu, "FIRST CHAPTER ONLY"));
    assert!(
        !has(&emu, "SECOND CHAPTER ONLY"),
        "a short first chapter must not share its screen with the next"
    );

    emu.press(Button::Down);
    assert!(has(&emu, "SECOND CHAPTER ONLY"));
    assert!(!has(&emu, "FIRST CHAPTER ONLY"));
    emu.press(Button::Up);
    assert!(has(&emu, "FIRST CHAPTER ONLY"));
}

#[test]
fn epub_page_inks_general_punctuation_and_greek_glyphs() {
    // Em dashes, curly quotes, ellipses and Greek come from the reading
    // faces' supplement font; they used to render blank on the glass. Compare
    // a page whose body is *only* such glyphs against the same book with a
    // whitespace body: any difference on the panel can only be supplement
    // ink. Entities and raw UTF-8 both exercise the path the decoder emits.
    let page = |body: &str| {
        let store = MemoryStorage::new();
        store.seed("/book.epub", &epub_bytes(&[("Ch1", body)]));
        let mut emu = open_book(store);
        emu.run_background_to_idle();
        emu
    };
    let blank = page("<p> </p>");
    let glyphs = page(
        "<p>&mdash; &lsquo;\u{03B1}\u{03B2}\u{03B3}\u{03B4}\u{2026}\u{03A9}&rsquo; &mdash;</p>",
    );
    assert!(
        glyphs.ink_coverage() > blank.ink_coverage(),
        "punctuation/Greek body must put ink on the page (glyphs {} vs blank {})",
        glyphs.ink_coverage(),
        blank.ink_coverage()
    );
    snapshot(&glyphs, "x4-reader-epub-punctuation-greek");
}

/// EPUB reading content spanning many pages across a few spine sections — enough
/// that a page-map, and a mapped resume, are worth exercising.
fn multi_page_epub() -> Vec<u8> {
    let para = "The lantern swayed against the low grey sky as the road wound down toward the \
        harbour, past shuttered houses and the long line of empty market stalls, while the wind \
        carried the smell of salt and coal smoke over the rooftops. ";
    let bodies: Vec<String> = (0..3)
        .map(|n| {
            (0..8)
                .map(|i| format!("<p>Chapter {n}, paragraph {i}. {para}</p>"))
                .collect::<String>()
        })
        .collect();
    epub_bytes(&[("s0", &bodies[0]), ("s1", &bodies[1]), ("s2", &bodies[2])])
}

#[test]
fn cache_disabled_skips_the_page_map_build() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    // Persist "Disable cache = on": the book is re-decoded every open and the
    // page-map is never loaded in that mode, so building it would be pure wasted
    // background work — the reader must skip it.
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store.clone());
    assert!(
        emu.ink_coverage() > 0.0,
        "the re-decoded book still renders"
    );
    emu.run_background_to_idle();
    assert!(
        !emu.has_background_work(),
        "the decode completes and no page-map build is scheduled"
    );
    assert!(
        !store.paths().iter().any(|p| p.ends_with("/pages.idx")),
        "no page-map is written when the cache is disabled"
    );
}

#[test]
fn a_ready_next_page_clears_the_decode_banner_before_the_book_finishes() {
    // A large book decodes in the background; at the decoded edge the marker
    // shows how far along it is, so a slow first decode reads as working rather
    // than a frozen "· Decoding… ·". Four spine sections make the percent
    // non-trivial (section 0 done of 4 = 25%).
    let store = MemoryStorage::new();
    let big = format!("<p>{}</p>", "Body sentence for the frontier. ".repeat(800));
    store.seed(
        "/book.epub",
        &epub_bytes(&[
            ("s0", "<p>First page.</p>"),
            ("s1", &big),
            ("s2", "<p>Third.</p>"),
            ("s3", "<p>Fourth.</p>"),
        ]),
    );

    let mut emu = open_book(store);
    assert!(emu.has_background_work(), "sections remain to decode");

    let marker = emu
        .scene()
        .iter()
        .find_map(|e| match e {
            Element::Text { text, .. } if text.contains("Decoding") => Some(text.to_string()),
            _ => None,
        })
        .expect("a Decoding marker at the decoded edge");
    assert!(
        marker.contains('%') && marker.chars().any(|c| c.is_ascii_digit()),
        "marker shows a progress percent, not a bare ellipsis: {marker:?}"
    );

    // Once the next section is complete, the pager must discover that the
    // cover is no longer the decoded edge. The rest of the book is still
    // building, but it must not look as if the first page is still opening.
    while emu
        .scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.contains("Decoding")))
    {
        assert!(emu.step_background(), "the next page must become readable");
    }
    assert!(
        emu.has_background_work(),
        "later sections still decode in the background"
    );
    let cover = frame(&emu);
    emu.press(Button::Down);
    assert_ne!(frame(&emu), cover, "Next reaches the ready page");

    emu.run_background_to_idle();
    assert!(!emu.has_background_work());
}

#[test]
fn pages_into_a_section_that_is_still_decoding() {
    // The realistic shape: a tiny cover section, then a large body section. The
    // cover shows at once; paging past it must reach the body's decoded prefix
    // without waiting for the whole body section to finish.
    let store = MemoryStorage::new();
    let big = format!("<p>{}</p>", "Body sentence for the frontier. ".repeat(2000));
    store.seed(
        "/book.epub",
        &epub_bytes(&[("cover", "<p>Cover.</p>"), ("body", &big)]),
    );

    let mut emu = open_book(store);
    let cover = frame(&emu);
    // Decode a little of the body — enough to cross one FLUSH_BYTES batch
    // (a ~64 KB body needs several more slices after that), not the whole
    // thing.
    for _ in 0..5 {
        emu.step_background();
    }
    assert!(
        emu.has_background_work(),
        "the body section is not fully decoded"
    );

    // Next pages into the still-decoding body section.
    emu.press(Button::Down);
    assert_ne!(
        frame(&emu),
        cover,
        "must page into the still-decoding section, not wait for it to finish"
    );
}

#[test]
fn background_decode_pauses_while_sleeping_and_resumes_on_wake() {
    // Asleep, the MCU should park on its event channel: the decode (resumable
    // by design — the cache marker records progress) must report no pending
    // work until the wake press.
    let store = MemoryStorage::new();
    let big = format!("<p>{}</p>", "Body sentence for the frontier. ".repeat(800));
    store.seed(
        "/book.epub",
        &epub_bytes(&[("cover", "<p>Cover.</p>"), ("body", &big)]),
    );

    let mut emu = open_book(store);
    assert!(emu.has_background_work(), "the body is still decoding");
    emu.press(Button::Power);
    assert!(emu.is_sleeping());
    assert!(
        !emu.has_background_work(),
        "decode must pause while sleeping so the shell can park"
    );
    assert!(
        !emu.step_background(),
        "a background step while asleep is a no-op"
    );
    emu.press(Button::Power);
    assert!(
        emu.has_background_work(),
        "the paused decode must resume on wake"
    );
    emu.run_background_to_idle();
    assert!(!emu.has_background_work(), "decode completes after waking");
}

#[test]
fn does_not_open_on_a_blank_cover_page() {
    // An image-only cover decodes to an empty section; the reader must skip it
    // and settle on real text, not a blank "· Decoding… ·" page.
    let store = MemoryStorage::new();
    let body = format!(
        "<p>{}</p>",
        "Real reading content fills the page. ".repeat(40)
    );
    store.seed("/book.epub", &epub_bytes(&[("cover", ""), ("body", &body)]));
    let emu = open_book(store);
    assert!(
        common::page_has_content(&emu),
        "the settled open must show reading content, not just the banner"
    );
    assert!(
        emu.ink_coverage() > 0.03,
        "must settle on a page of content, not a near-blank marker: {}",
        emu.ink_coverage()
    );
}

#[test]
fn background_decode_is_visually_silent() {
    // Decoding more of the book in the background must not repaint the page — the
    // reader shows a stable page, not content streaming in line by line.
    let store = MemoryStorage::new();
    let big = format!("<p>{}</p>", "Body sentence for the frontier. ".repeat(800));
    store.seed(
        "/book.epub",
        &epub_bytes(&[("cover", "<p>Cover.</p>"), ("body", &big)]),
    );

    let mut emu = open_book(store);
    let opened = frame(&emu);
    for _ in 0..3 {
        emu.step_background();
    }
    assert!(emu.has_background_work(), "still decoding the body");
    assert_eq!(
        frame(&emu),
        opened,
        "background decode must not visibly repaint the page"
    );
}

#[test]
fn a_broken_epub_shows_a_notice_and_saves_no_position() {
    let store = MemoryStorage::new();
    // Looks like a zip (PK signature) but is not a valid archive.
    store.seed("/book.epub", b"PK\x03\x04 not really a valid zip archive");
    let mut emu = open_book(store.clone());
    assert!(emu.ink_coverage() > 0.0, "the notice must render");
    assert!(scene_has_sheet_text(&emu, "Back"));
    for dead in ["Retry", "Menu", "Prev", "Next"] {
        assert!(!scene_has_sheet_text(&emu, dead));
    }
    snapshot(&emu, "x4-reader-epub-broken");

    let frames = emu.frames().len();
    emu.press(Button::Down); // paging a notice is inert
    emu.press(Button::Confirm); // an unrecoverable notice has no menu
    assert_eq!(emu.frames().len(), frames);

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
    assert!(
        store.file(PROGRESS_PATH).is_none(),
        "a book that can't be decoded must not write a saved position"
    );
}

#[test]
fn markdown_renders_structure_pages_and_resumes() {
    let store = MemoryStorage::new();
    let chapter = "# A Heading\n\nSome **bold** and *italic* body with [a link](https://example.com).\n\n- A bullet\n2. An ordered item\n> A quotation\n\n```\nlet answer = 42;\n```\n\n";
    let markdown = chapter.repeat(40);
    store.seed("/notes.md", markdown.as_bytes());
    let resumed_page = {
        let mut emu = open_book(store.clone());
        assert!(!scene_has_text(&emu, "Markdown support coming soon"));
        assert!(scene_has_text(&emu, "A Heading"));
        assert!(scene_has_text(&emu, "A bullet"));
        assert!(scene_has_sheet_text(&emu, "Menu"));
        assert!(scene_has_sheet_text(&emu, "Next"));
        snapshot(&emu, "x4-reader-markdown");

        for _ in 0..3 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Power);
        page
    };

    let reopened = open_book(store.clone());
    assert_eq!(
        frame(&reopened),
        resumed_page,
        "Markdown uses the normal persisted source-offset bookmark"
    );
    assert!(
        store.file(PROGRESS_PATH).is_some(),
        "readable Markdown writes progress"
    );

    let malformed = MemoryStorage::new();
    malformed.seed(
        "/rough.md",
        "**unclosed emphasis and [broken](link\n\nUnicode Ελληνικά — still readable.".as_bytes(),
    );
    let emu = open_book(malformed);
    assert!(scene_has_text(&emu, "unclosed emphasis"));
    assert!(scene_has_text(&emu, "Unicode"));
    for action in ["Menu", "Prev", "Next"] {
        assert!(scene_has_sheet_text(&emu, action));
    }
}

#[test]
fn recoverable_reader_error_retries_in_place() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("reader-retry-card");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("ferris")).expect("seed card");
    std::fs::write(root.join("book.txt"), b"Readable after retry.").expect("seed book");
    std::fs::write(root.join("ferris/recent.txt"), b"/book.txt\n").expect("seed recents");
    let mut emu =
        Emulator::with_storage(DeviceProfile::x4(), Box::new(DirStorage::new(root.clone())));
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");

    // Recent Books retained the path in memory; removing the card now makes
    // the Reader's first page read fail after navigation.
    std::fs::remove_dir_all(&root).expect("remove card");
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert!(emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, .. } if text == "Storage error reading book")
    ));
    assert!(scene_has_sheet_text(&emu, "Back"));
    assert!(scene_has_sheet_text(&emu, "Retry"));
    for dead in ["Menu", "Prev", "Next"] {
        assert!(!scene_has_sheet_text(&emu, dead));
    }
    snapshot(&emu, "x4-reader-storage-error");

    // Failure preserves the same error and action.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert!(scene_has_sheet_text(&emu, "Retry"));

    // Reinsert the card and Retry without leaving the Reader.
    std::fs::create_dir_all(&root).expect("reinsert card");
    std::fs::write(root.join("book.txt"), b"Readable after retry.").expect("restore book");
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert!(emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, .. } if text == "Readable after retry.")
    ));
    assert!(!scene_has_sheet_text(&emu, "Retry"));
    drop(emu);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn epub_bold_and_italic_render_as_distinct_faces() {
    // A `<b>` run must reach the panel as bold, an `<em>` run as italic (the Luxi
    // reading face has a true italic now), while the words around them stay
    // regular upright — observed on the real scene the reader draws.
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[(
            "Ch1",
            "<p>normal <b>emphatic</b> and <em>slanted</em> done</p>",
        )]),
    );
    let mut emu = open_book(store);
    emu.run_background_to_idle();

    let scene = emu.scene();
    let face_of = |want: &str| -> Option<(Weight, Slant)> {
        scene.iter().find_map(|e| match e {
            Element::Text {
                text,
                weight,
                slant,
                ..
            } if text == want => Some((*weight, *slant)),
            _ => None,
        })
    };
    // The `<b>` run is bold + upright; the `<em>` run is italic + regular weight —
    // bold and italic no longer collapse to one face.
    assert_eq!(
        face_of("emphatic"),
        Some((Weight::Bold, Slant::Regular)),
        "the <b> run is bold and upright"
    );
    assert_eq!(
        face_of("slanted"),
        Some((Weight::Regular, Slant::Italic)),
        "the <em> run is italic, not bold"
    );
    // A regular word from the same line is drawn upright at regular weight.
    assert!(
        scene.iter().any(|e| matches!(
            e,
            Element::Text { text, weight: Weight::Regular, slant: Slant::Regular, .. }
                if text.contains("normal")
        )),
        "surrounding text stays regular upright"
    );
    snapshot(&emu, "x4-reader-epub-inline-emphasis");
}

#[test]
fn epub_css_class_emphasis_reaches_the_panel() {
    // Emphasis expressed through CSS — a `<style>` defining classes the body uses,
    // not semantic `<b>`/`<i>` tags — must reach the panel as bold/italic. This is
    // the whole stylesheet-parsing path, observed end to end on the drawn scene.
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[(
            "Ch1",
            "<style>.ital { font-style: italic } .heavy { font-weight: bold }</style>\
             <p>plain <span class=\"ital\">classy</span> and \
             <span class=\"heavy\">strong</span> end</p>",
        )]),
    );
    let mut emu = open_book(store);
    emu.run_background_to_idle();

    let scene = emu.scene();
    let face_of = |want: &str| -> Option<(Weight, Slant)> {
        scene.iter().find_map(|e| match e {
            Element::Text {
                text,
                weight,
                slant,
                ..
            } if text == want => Some((*weight, *slant)),
            _ => None,
        })
    };
    assert_eq!(
        face_of("classy"),
        Some((Weight::Regular, Slant::Italic)),
        "the CSS `font-style: italic` class renders italic"
    );
    assert_eq!(
        face_of("strong"),
        Some((Weight::Bold, Slant::Regular)),
        "the CSS `font-weight: bold` class renders bold"
    );
    snapshot(&emu, "x4-reader-epub-css-class-emphasis");
}

#[test]
fn reader_lays_out_in_the_configured_font_size() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::typography::{Font, ReadSize};
    use ferris_core::Settings;

    // A persisted small-size setting must drive the reading face the book pages
    // in — the whole font-size setting wired end to end through app + reader.
    let store = MemoryStorage::new();
    let settings = Settings {
        font_size: ReadSize::Small,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());
    store.seed("/book.epub", &epub_bytes(&[("Ch1", "<p>hello world</p>")]));

    let mut emu = open_book(store);
    emu.run_background_to_idle();

    assert!(
        emu.scene().iter().any(|e| matches!(
            e,
            Element::Text {
                font: Font::Reading(ReadSize::Small),
                ..
            }
        )),
        "body text is drawn in the configured small reading face"
    );
}

#[test]
fn book_open_keeps_progress_fast_then_scrubs_the_reading_page() {
    use ferris_hal::RefreshMode;

    for (profile, settled) in [
        (DeviceProfile::x4(), RefreshMode::Full),
        (DeviceProfile::x3(), RefreshMode::Half),
    ] {
        let store = MemoryStorage::new();
        store.seed(
            "/book.epub",
            &epub_bytes(&[("chapter.xhtml", "<h1>Chapter One</h1><p>Ready.</p>")]),
        );

        let mut emu = Emulator::with_storage(profile, Box::new(store));
        emu.finish_boot();
        emu.press(Button::Confirm); // Library
        emu.press(Button::Confirm); // cold EPUB -> reader
        assert_eq!(
            emu.last_refresh(),
            Some(RefreshMode::Fast),
            "the temporary cold-open progress screen stays fast"
        );

        emu.run_background_to_idle();
        assert_eq!(
            emu.last_refresh(),
            Some(settled),
            "the settled first page clears the previous screen"
        );

        emu.press(Button::Back);
        emu.press(Button::Confirm); // warm EPUB -> reader
        assert_eq!(
            emu.last_refresh(),
            Some(settled),
            "a ready warm page clears the previous screen immediately"
        );
    }
}

/// Every text run currently on screen, for asserting on labels.
fn scene_texts(emu: &Emulator) -> Vec<String> {
    emu.scene()
        .iter()
        .filter_map(|e| match e {
            Element::Text { text, .. } => Some(text.to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn epub_reader_titles_the_strip_from_the_opf_metadata() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes_titled(
            "The Emulated Garden",
            "Ada Fixture",
            &[("s", "<p>A page of body text to render.</p>")],
        ),
    );
    let emu = open_book(store);
    let texts = scene_texts(&emu);
    assert!(
        texts.iter().any(|t| t == "The Emulated Garden"),
        "the strip shows the OPF title: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t == "book"),
        "the file name is replaced by the OPF title: {texts:?}"
    );
}

#[test]
fn epub_reader_falls_back_to_the_file_name_without_metadata() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[("s", "<p>A page of body text to render.</p>")]),
    );
    let emu = open_book(store);
    let texts = scene_texts(&emu);
    assert!(
        texts.iter().any(|t| t == "book"),
        "no metadata: strip falls back to the file name: {texts:?}"
    );
}

#[test]
fn recent_books_lists_the_opf_title_and_author() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes_titled(
            "The Emulated Garden",
            "Ada Fixture",
            &[("s", "<p>A page of body text to render.</p>")],
        ),
    );
    // Opening the book records it in recents and writes the metadata sidecar.
    let mut emu = open_book(store);
    emu.press(Button::Back); // reader -> library
    emu.press(Button::Back); // library -> home
    emu.press(Button::Down); // Home order: Library, Recent Books, …
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");

    let texts = scene_texts(&emu);
    assert!(
        texts.iter().any(|t| t == "The Emulated Garden"),
        "the row is labelled with the OPF title: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t == "Ada Fixture"),
        "the second line keeps the author separate from progress: {texts:?}"
    );
}
