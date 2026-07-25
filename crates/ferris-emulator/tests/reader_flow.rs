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
use ferris_core::typography::{Align, Slant, Weight};
use ferris_emulator::{
    CountingStorage, DeviceProfile, Emulator, LatencyModel, MemoryStorage, StorageMetrics,
};
use ferris_hal::Button;

mod common;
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

/// The rendered screen pixels — a page fingerprint for equality checks.
fn frame(emu: &Emulator) -> Vec<u8> {
    emu.gray_frame().pixels
}

/// Boot X4 on `store`, open the Library, and select the single book at the
/// root (index 0), landing in the reader — settled to its first content, as
/// the device's idle slices do right after the sliced open (#48). Tests that
/// need the unsettled just-opened state drive the emulator by hand.
fn open_book(store: MemoryStorage) -> Emulator {
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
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

    emu.press(Button::Confirm); // Menu; TXT has only Refresh
    assert!(emu
        .scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text == "Refresh")));
    let before = emu.display_busy_ms();
    emu.press(Button::Confirm); // Refresh

    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    assert_eq!(
        emu.display_busy_ms() - before,
        timings.half_ms * 2,
        "manual Refresh scrubs white before driving every pixel to target"
    );
    assert_eq!(frame(&emu), page);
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
    let gray_before_refresh = emu.gray_refreshes();
    emu.press(Button::Confirm); // Refresh
    assert_eq!(
        emu.gray_refreshes(),
        gray_before_refresh,
        "manual Refresh stops after the clean black/white repaint"
    );
    assert!(
        emu.gray_frame()
            .pixels
            .iter()
            .all(|pixel| matches!(*pixel, 0 | 255)),
        "manual Refresh leaves no grayscale pass on the glass"
    );
}

#[test]
fn epub_contents_bottom_sheet_jumps_between_spine_sections() {
    let store = MemoryStorage::new();
    let filler = "A long line of fixture prose makes each spine section occupy its own pages. ";
    let opening = format!("<h1>OPENING LANDMARK</h1><p>{}</p>", filler.repeat(30));
    let middle = format!("<h1>MIDDLE LANDMARK</h1><p>{}</p>", filler.repeat(30));
    let finale = format!("<h1>FINALE LANDMARK</h1><p>{}</p>", filler.repeat(30));
    store.seed(
        "/book.epub",
        &epub_bytes_with_toc(&[
            ("Opening", &opening),
            ("Middle", &middle),
            ("Finale", &finale),
        ]),
    );
    let mut emu = open_book(store);
    emu.run_background_to_idle();
    let page = frame(&emu);

    let gray_before_menu = emu.gray_refreshes();
    emu.press(Button::Confirm); // Menu
    let menu = emu.scene();
    assert!(menu
        .iter()
        .any(|e| matches!(e, Element::TabOutline { w, .. } if *w == 480)));
    assert!(menu
        .iter()
        .any(|e| matches!(e, Element::DitherLine { w: 444, .. })));
    assert_eq!(
        emu.gray_refreshes(),
        gray_before_menu,
        "the dithered sheet shade stays on the fast black/white path"
    );
    assert!(menu
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text == "Contents")));
    assert!(menu
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text == "Refresh")));
    assert_ne!(
        frame(&emu),
        page,
        "the bottom sheet reaches the framebuffer"
    );
    snapshot(&emu, "x4-reader-menu");

    emu.press(Button::Confirm); // Contents
    let contents = emu.scene();
    for label in ["Opening", "Middle", "Finale"] {
        assert!(contents
            .iter()
            .any(|e| matches!(e, Element::Text { text, .. } if text == label)));
    }
    snapshot(&emu, "x4-reader-contents");

    emu.press(Button::Back); // Contents -> page
    assert_eq!(frame(&emu), page);
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);

    emu.press(Button::Right);
    emu.press(Button::Right);
    emu.press(Button::Confirm);
    assert_ne!(
        frame(&emu),
        page,
        "the selected TOC section replaces the page"
    );
    assert!(emu
        .scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.contains("FINALE LANDMARK"))));

    emu.press(Button::Confirm); // Menu still keeps manual Refresh
    emu.press(Button::Right);
    let before = emu.display_busy_ms();
    emu.press(Button::Confirm);
    assert!(
        emu.display_busy_ms() > before,
        "Refresh remains actionable from the menu"
    );
}

#[test]
fn contents_opens_while_the_book_is_still_decoding_and_then_resumes_it() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    let inspect = store.clone();
    store.seed(
        SETTINGS_PATH,
        &Settings {
            disable_cache: true,
            ..Settings::default()
        }
        .encode(),
    );
    let filler = "Enough prose to keep the remaining chapters in the background. ".repeat(80);
    store.seed(
        "/book.epub",
        &epub_bytes_with_toc(&[
            ("Opening", &format!("<h1>OPENING</h1><p>{filler}</p>")),
            ("Middle", &format!("<h1>MIDDLE</h1><p>{filler}</p>")),
            ("Finale", &format!("<h1>FINALE</h1><p>{filler}</p>")),
        ]),
    );
    let mut emu = open_book(store);
    assert!(
        emu.has_background_work(),
        "the fixture must still be decoding after its first readable page"
    );

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text == "Loading contents")));
    emu.run_background_to_idle();
    assert!(emu
        .scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text == "Opening")));

    emu.press(Button::Back);
    assert!(
        emu.has_background_work(),
        "closing Contents must resume the interrupted decoder"
    );
    emu.run_background_to_idle();
    let marker = inspect
        .paths()
        .into_iter()
        .find(|path| path.ends_with(".don"))
        .expect("forced decoder marker");
    assert!(
        inspect.file(&marker).is_some_and(|bytes| {
            bytes
                .split(|byte| *byte == b' ')
                .next()
                .and_then(|field| str::from_utf8(field).ok())
                .and_then(|field| field.parse::<u8>().ok())
                .is_some_and(|format| format & 0x80 != 0)
        }),
        "resuming Contents must preserve the forced-cache marker"
    );

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.press(Button::Right);
    emu.press(Button::Right);
    emu.press(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.contains("FINALE"))));
}

#[test]
fn contents_preempts_page_map_until_the_sheet_closes() {
    let store = MemoryStorage::new();
    let inspect = store.clone();
    let filler = "Enough prose to make the page map take several slices. ".repeat(100);
    store.seed(
        "/book.epub",
        &epub_bytes_with_toc(&[
            ("Opening", &filler),
            ("Middle", &filler),
            ("Finale", &filler),
        ]),
    );
    let mut emu = open_book(store);

    while !inspect.paths().iter().any(|path| {
        path.ends_with(".don")
            && inspect.file(path).is_some_and(|marker| {
                let fields: Vec<_> = marker.split(|byte| *byte == b' ').collect();
                fields.get(1) == fields.get(2)
            })
    }) {
        assert!(emu.step_background(), "decode must reach its marker");
    }
    assert!(
        emu.has_background_work(),
        "the completed decode must leave a page-map build"
    );

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert!(emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, .. } if text == "Loading contents")
    ));
    emu.run_background_to_idle();
    assert!(!emu.has_background_work(), "Contents owns the heap");

    emu.press(Button::Back);
    assert!(
        emu.has_background_work(),
        "closing Contents must restart the page map"
    );
    emu.run_background_to_idle();
    assert!(
        inspect
            .paths()
            .iter()
            .any(|path| path.ends_with("/pages.idx")),
        "the resumed page map must persist"
    );
}

#[test]
fn large_nested_contents_pages_and_follows_same_section_fragments() {
    let mut body = String::new();
    let filler =
        "The paragraph below each heading makes fragment targets visibly distinct. ".repeat(8);
    for index in 0..15 {
        body.push_str(&format!("<h1 id=\"chapter-{index}\">ANCHOR {index}</h1>"));
        if index < 14 {
            body.push_str(&format!("<p>{filler}</p>"));
        }
    }
    let mut links = String::from(
        "<li><a href=\"s0.xhtml#chapter-0\">Part One</a><ol>\
         <li><a href=\"s0.xhtml#chapter-1\">Chapter One</a><ol>\
         <li><a href=\"s0.xhtml#chapter-2\">Section One</a></li>\
         </ol></li>\
         <li><a href=\"s0.xhtml#chapter-3\">Chapter Two With A Deliberately Long Descriptive Name</a></li>\
         </ol></li>",
    );
    for index in 4..15 {
        links.push_str(&format!(
            "<li><a href=\"s0.xhtml#chapter-{index}\">Chapter {index}</a></li>"
        ));
    }

    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes_with_nav(&[("book", &body)], &links),
    );
    let mut emu = open_book(store);
    emu.run_background_to_idle();

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    let first = emu.scene();
    assert!(first.iter().any(
        |element| matches!(element, Element::Text { text, .. } if text == "Contents - Page 1/2")
    ));
    assert!(first
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Book")));
    assert!(first
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Here >")));
    snapshot(&emu, "x4-reader-contents-nested");

    emu.press(Button::Confirm); // Part One
    let part = emu.scene();
    assert!(part
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Book > Part One")));
    assert!(part.iter().any(
        |element| matches!(element, Element::Text { text, .. } if text == "Open this section")
    ));
    assert!(part
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Chapter One")));
    assert!(!part
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Chapter 4")));

    emu.press(Button::Right);
    emu.press(Button::Confirm); // Chapter One
    let chapter = emu.scene();
    assert!(chapter
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. }
            if text == "... > Part One > Chapter One")));
    assert!(chapter
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Section One")));
    assert!(chapter
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Up one level")));
    snapshot(&emu, "x4-reader-contents-drilldown");

    emu.press(Button::Confirm); // explicit Up one level
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Book > Part One")));
    emu.press(Button::Confirm); // focused Chapter One -> drill in again
    emu.press(Button::Back); // hardware Back always dismisses the sheet
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "ANCHOR 0")));

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Book")));

    for _ in 0..5 {
        emu.press(Button::Right);
    }
    let before = emu.gray_frame();
    emu.press(Button::Right);
    let after = emu.gray_frame();
    let changed_y: Vec<u32> = before
        .pixels
        .iter()
        .zip(&after.pixels)
        .enumerate()
        .filter_map(|(index, (old_pixel, new_pixel))| {
            (old_pixel != new_pixel).then_some(index as u32 / before.width)
        })
        .collect();
    assert!(
        changed_y
            .last()
            .zip(changed_y.first())
            .is_some_and(|(last, first)| last - first <= 80),
        "an in-page move only repaints the old and new highlight rows"
    );
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Part One")));
    emu.long_press(Button::Left);

    emu.long_press(Button::Right);
    let paged = emu.scene();
    assert!(paged.iter().any(
        |element| matches!(element, Element::Text { text, .. } if text == "Contents - Page 2/2")
    ));
    assert!(paged
        .iter()
        .any(|element| matches!(element, Element::Fill { x, w: 2, .. } if *x == 472)));
    snapshot(&emu, "x4-reader-contents-paged");

    emu.press(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "ANCHOR 12")));

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert!(emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, .. } if text == "Contents - Page 2/2")
    ));

    emu.long_press(Button::Right);
    emu.press(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "ANCHOR 14")));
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
fn resumes_at_the_saved_position_after_reopening() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store.clone());

    // Read forward two pages, remember the page, then leave the book.
    emu.press(Button::Down);
    emu.press(Button::Down);
    let resumed_page = frame(&emu);
    emu.press(Button::Back); // reader -> library (saves the place)
    assert_eq!(emu.activity(), "library");

    // A place was persisted for this book.
    assert!(
        store.file(PROGRESS_PATH).is_some(),
        "exiting the reader must persist the reading position"
    );

    // Reopen the same book: it resumes on the page we left, not the start.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert_eq!(
        frame(&emu),
        resumed_page,
        "reopening resumes the saved page"
    );
}

#[test]
fn back_navigation_works_after_reopening() {
    // Regression: reopen on a later page, then page back through the earlier
    // pages you never turned this session. The back-stack is rebuilt from the
    // book's start on open, so Prev retraces pages 3 -> 2 -> 1 -> 0.
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());

    // First session: read forward to page 3, remembering every page.
    let pages: Vec<Vec<u8>> = {
        let mut emu = open_book(store.clone());
        let mut seen = vec![frame(&emu)]; // page 0
        for _ in 0..3 {
            emu.press(Button::Down);
            seen.push(frame(&emu)); // pages 1, 2, 3
        }
        emu.press(Button::Back); // exit, saving page 3
        seen
    };

    // Reopen: resumes on page 3, then Prev walks back to page 0.
    let mut emu = open_book(store);
    assert_eq!(frame(&emu), pages[3], "reopens on the saved page");
    for expected in (0..3).rev() {
        emu.press(Button::Up);
        assert_eq!(
            frame(&emu),
            pages[expected],
            "Prev must reach page {expected} after a resume"
        );
    }
    // At the first page, Prev is inert (nothing before it).
    let first = frame(&emu);
    emu.press(Button::Up);
    assert_eq!(frame(&emu), first, "Prev on the first page stays put");
}

#[test]
fn resumes_across_a_reboot() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let resumed_page = {
        let mut emu = open_book(store.clone());
        emu.press(Button::Down);
        emu.press(Button::Down);
        emu.press(Button::Down);
        let page = frame(&emu);
        emu.press(Button::Back); // save on exit
        page
    };

    // Fresh boot on the same card resumes where we stopped.
    let mut second = open_book(store);
    assert_eq!(
        frame(&second),
        resumed_page,
        "a reboot must not lose the reading position"
    );
    // And from there paging still works.
    second.press(Button::Down);
    assert_ne!(
        frame(&second),
        resumed_page,
        "paging continues after resume"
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
fn autosave_never_overwrites_a_pending_restore() {
    // A cold reopen parks the reader on the first available page while the
    // saved place's section decodes. No autosave trigger — heartbeat, idle
    // slices, sleep — may overwrite the real bookmark with the parked page.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..4 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back); // pin the deep place
        page
    };
    // A CACHE_FORMAT-bump-style wipe: the reopen must re-decode and restore.
    for path in store.paths() {
        if path.starts_with("/ferris/cache") {
            store.delete(&path);
        }
    }
    {
        let mut emu = open_book(store.clone());
        emu.tick(); // dwell heartbeat while the restore is still pending
        for _ in 0..3 {
            emu.step_background();
        }
        emu.press(Button::Power); // and a sleep for good measure
                                  // closed mid-restore
    }
    let mut third = open_book(store);
    third.run_background_to_idle();
    assert_eq!(
        frame(&third),
        deep_page,
        "the bookmark survives every autosave trigger during a pending restore"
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
fn epub_resume_uses_a_persisted_page_map() {
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());

    // First session: decode the whole book, then let the background page-map build
    // finish, and read a few pages in before leaving.
    let (saved_page, earlier_pages) = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        assert!(
            !emu.has_background_work(),
            "the decode and the page-map build both complete"
        );
        assert!(
            store.paths().iter().any(|p| p.ends_with("/pages.idx")),
            "the background build persists a page-map next to the block cache"
        );

        let mut seen = vec![frame(&emu)]; // page 0
        for _ in 0..4 {
            emu.press(Button::Down);
            seen.push(frame(&emu)); // pages 1..=4
        }
        let saved = frame(&emu);
        emu.press(Button::Back); // save the place, deep in the book
        assert_eq!(emu.activity(), "library");
        (saved, seen)
    };

    // Second session: the book is fully decoded and a valid map exists, so the
    // reader resumes straight from the map. The only background work owed is
    // the single neighbour-image prefetch slice every page change schedules —
    // a missing map would instead kick off a many-slice rebuild here.
    let mut emu = open_book(store);
    assert_eq!(emu.activity(), "reader");
    emu.step_background();
    assert!(
        !emu.has_background_work(),
        "a cached page-map is reused, not rebuilt"
    );
    assert_eq!(
        frame(&emu),
        saved_page,
        "a mapped resume lands on the saved page"
    );

    // The Prev history seeded from the map retraces every earlier page to the start.
    for expected in (0..earlier_pages.len() - 1).rev() {
        emu.press(Button::Up);
        assert_eq!(
            frame(&emu),
            earlier_pages[expected],
            "Prev must retrace page {expected} from the mapped history"
        );
    }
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
fn resumes_background_decode_across_a_reboot() {
    let store = MemoryStorage::new();
    // Several sections, so decoding is meaningfully incremental.
    let body = "Body sentence for this chapter. ".repeat(40);
    let chapters: Vec<(String, String)> = (0..5)
        .map(|i| {
            (
                format!("Ch{i}"),
                format!("<h1>Chapter {i}</h1><p>{body}</p>"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    // Open (decodes section 0), advance the background decode a little, then
    // close the book — which stops decoding.
    let mut emu = open_book(store.clone());
    assert!(emu.has_background_work(), "sections remain after the first");
    emu.step_background();
    emu.step_background();
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");

    // Reopen the same book: it resumes decoding the remaining sections (the core
    // guarantees it does not re-decode the ones already cached) and finishes.
    emu.press(Button::Confirm);
    emu.step_background(); // finish the detached close, then honor the queued open
    assert_eq!(emu.activity(), "reader");
    assert!(
        emu.has_background_work(),
        "resumes with sections still to decode"
    );
    emu.run_background_to_idle();
    assert!(!emu.has_background_work(), "resume completes the decode");
}

#[test]
fn resumes_deep_in_a_multi_section_epub() {
    let store = MemoryStorage::new();
    // Six distinct, page-filling sections, so paging crosses section boundaries.
    let chapters: Vec<(String, String)> = (0..6)
        .map(|i| {
            let body = format!(
                "<h1>Chapter {i}</h1><p>Chapter {i}. {}</p>",
                "A filler sentence for this chapter. ".repeat(40)
            );
            (format!("Ch{i}"), body)
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    let mut emu = open_book(store.clone());
    emu.run_background_to_idle(); // fully decode all sections

    // Page several screens in, crossing at least one section boundary.
    for _ in 0..6 {
        emu.press(Button::Down);
    }
    let deep = frame(&emu);

    emu.press(Button::Back); // saves the reading place
    assert_eq!(emu.activity(), "library");
    emu.press(Button::Confirm); // reopen (fully cached now)
    assert_eq!(emu.activity(), "reader");
    assert_eq!(
        frame(&emu),
        deep,
        "must resume on the same deep page, across section boundaries"
    );
}

#[test]
fn resumes_while_still_decoding_in_the_background() {
    let store = MemoryStorage::new();
    let chapters: Vec<(String, String)> = (0..8)
        .map(|i| {
            let body = format!(
                "<h1>Chapter {i}</h1><p>Chapter {i}. {}</p>",
                "A filler sentence for this chapter. ".repeat(40)
            );
            (format!("Ch{i}"), body)
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    // Read forward while the book is still decoding (interleave paging with a
    // few decode slices), then close mid-decode.
    let mut emu = open_book(store.clone());
    for _ in 0..10 {
        emu.press(Button::Down);
        emu.step_background();
        emu.step_background();
    }
    let here = frame(&emu);
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");

    // Reopen and let it finish: must land on the same page it was closed on.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        here,
        "resume mid-decode must land on the same page"
    );
}

#[test]
fn resumes_at_the_decoded_edge_when_paging_outran_decode() {
    let store = MemoryStorage::new();
    let chapters: Vec<(String, String)> = (0..8)
        .map(|i| {
            let body = format!(
                "<h1>Chapter {i}</h1><p>Chapter {i}. {}</p>",
                "A filler sentence for this chapter. ".repeat(40)
            );
            (format!("Ch{i}"), body)
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    // Page hard with NO background decode: paging runs off the end of the only
    // decoded section and parks at the decoded edge.
    let mut emu = open_book(store.clone());
    for _ in 0..20 {
        emu.press(Button::Down);
    }
    let edge = frame(&emu);

    emu.press(Button::Back);
    emu.press(Button::Confirm); // reopen; still only section 0 cached
    emu.step_background(); // finish the detached close, then honor the queued open
    assert_eq!(
        frame(&emu),
        edge,
        "must resume at the same decoded-edge page"
    );
}

#[test]
fn resumes_an_epub_at_the_saved_position() {
    let store = MemoryStorage::new();
    let long = "Paragraph text that comfortably fills the reader. ".repeat(80);
    store.seed(
        "/book.epub",
        &epub_bytes(&[("Ch1", &format!("<p>{long}</p>"))]),
    );

    let mut emu = open_book(store.clone());
    emu.press(Button::Down);
    emu.press(Button::Down);
    let resumed = frame(&emu);
    emu.press(Button::Back); // saves the place, back to library
    assert_eq!(emu.activity(), "library");

    emu.press(Button::Confirm); // reopen the same epub
    assert_eq!(emu.activity(), "reader");
    assert_eq!(frame(&emu), resumed, "an epub resumes on the saved page");
}

#[test]
fn a_broken_epub_shows_a_notice_and_saves_no_position() {
    let store = MemoryStorage::new();
    // Looks like a zip (PK signature) but is not a valid archive.
    store.seed("/book.epub", b"PK\x03\x04 not really a valid zip archive");
    let mut emu = open_book(store.clone());
    assert!(emu.ink_coverage() > 0.0, "the notice must render");
    snapshot(&emu, "x4-reader-epub-broken");

    let frames = emu.frames().len();
    emu.press(Button::Down); // paging a notice is inert
    assert_eq!(emu.frames().len(), frames);

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
    assert!(
        store.file(PROGRESS_PATH).is_none(),
        "a book that can't be decoded must not write a saved position"
    );
}

#[test]
fn markdown_shows_the_coming_soon_notice_and_is_not_rendered() {
    let store = MemoryStorage::new();
    // Even valid text content is not rendered: .md waits for real markdown
    // styling, so it gets the notice like .epub rather than raw source.
    store.seed("/notes.md", b"# A Heading\n\nSome **bold** body text.\n");
    let mut emu = open_book(store.clone());
    assert!(emu.ink_coverage() > 0.0, "the notice must render");
    snapshot(&emu, "x4-reader-md-unsupported");

    let frames = emu.frames().len();
    emu.press(Button::Down); // inert — nothing to page
    assert_eq!(emu.frames().len(), frames);

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
    assert!(
        store.file(PROGRESS_PATH).is_none(),
        "markdown must not write a saved position"
    );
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
fn book_open_keeps_progress_fast_then_full_refreshes_the_reading_page() {
    use ferris_hal::RefreshMode;

    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[("chapter.xhtml", "<h1>Chapter One</h1><p>Ready.</p>")]),
    );

    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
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
        Some(RefreshMode::Full),
        "the settled first page clears the previous screen"
    );

    emu.press(Button::Back);
    emu.press(Button::Confirm); // warm EPUB -> reader
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Full),
        "a ready warm page clears the previous screen immediately"
    );
}

/// Read `store`'s single book (cache on) to a page well past the first section,
/// remember that page, and save the place. Returns the deep page's pixels.
fn read_deep_and_save(store: &MemoryStorage) -> Vec<u8> {
    let mut emu = open_book(store.clone());
    emu.run_background_to_idle();
    for _ in 0..8 {
        emu.press(Button::Down);
    }
    let deep = frame(&emu);
    emu.press(Button::Back); // save the place
    deep
}

#[test]
fn a_re_decode_restores_the_reading_place_before_the_rest_decodes() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);

    // Simulate a CACHE_FORMAT bump / fresh install: every book re-decodes on open.
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    // Reopen: a page shows at once (not blank), and because the saved place's
    // *section* decodes first — out of order — the saved page appears while the
    // rest of the book is still decoding, not after it.
    let mut emu = open_book(store.clone());
    assert!(
        emu.ink_coverage() > 0.0,
        "a page shows immediately while re-decoding"
    );
    let mut landed = false;
    for _ in 0..10_000 {
        if frame(&emu) == deep_page {
            landed = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(
        landed,
        "the reader restores to the saved reading place during the re-decode"
    );
    assert!(
        emu.has_background_work(),
        "the place appeared out of order — the rest of the book is still decoding"
    );

    // Finishing the decode (forward, then the backfill) leaves the page put.
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "the finished decode leaves the reader on the restored place"
    );
}

/// A tiny cover section, then one large chapter — big enough that the open's
/// eager first flush cannot reach a place saved deep inside it, so the reader
/// parks (with the restore banner) while the target section streams in.
fn big_section_epub() -> Vec<u8> {
    let para = "The lantern swayed against the low grey sky as the road wound down toward the \
        harbour, past shuttered houses and the long line of empty market stalls, while the wind \
        carried the smell of salt and coal smoke over the rooftops. ";
    let body: String = (0..160)
        .map(|i| format!("<p>Deep paragraph {i}. {para}</p>"))
        .collect();
    epub_bytes(&[("s0", "<p>Cover text.</p>"), ("s1", &body)])
}

fn unstamp_progress(store: &MemoryStorage) {
    let progress = store.file(PROGRESS_PATH).expect("progress file");
    let text = std::str::from_utf8(&progress).expect("utf-8 progress");
    let (position, path) = text.trim_end().split_once(' ').expect("progress entry");
    let position = position.split_once('@').map_or(position, |(pos, _)| pos);
    store.seed(PROGRESS_PATH, format!("{position} {path}\n").as_bytes());
}

#[test]
fn leaving_during_a_restore_keeps_the_saved_place() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    store.seed("/novel.epub", &big_section_epub());
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..40 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back); // save the place
        page
    };

    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    // The fast lane lands immediately, while the canonical section rebuild
    // continues in the background. Leaving during that rebuild must not
    // replace the saved place with the partial canonical cache.
    {
        let mut emu = open_book(store.clone());
        assert!(
            store.paths().iter().any(|path| path.ends_with(".frg")),
            "the fast restore uses a session-only target fragment"
        );
        let mut landed = false;
        for _ in 0..10_000 {
            if frame(&emu) == deep_page {
                landed = true;
                break;
            }
            if !emu.step_background() {
                break;
            }
        }
        assert!(landed, "fast restore lands on the place");
        assert!(
            emu.has_background_work(),
            "canonical rebuild is still active"
        );
        emu.press(Button::Back);
    }

    // The place survived the early exit: reopening (still re-decoding) restores it.
    let mut emu = open_book(store);
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "leaving mid-restore must not overwrite the bookmark with the first page"
    );
}

#[test]
fn back_during_a_cold_open_cancels_promptly_and_keeps_the_place() {
    // #48 acceptance: while a cold open's first slices are still decoding, a
    // Back press must cancel the open at once (the builder drops, resumable
    // via the marker) instead of waiting out the decode — without losing the
    // saved place, and without the reader ever showing a bare blank page (the
    // progress banner is up until content lands).
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);
    // Cold cache: what a fresh install or a CACHE_FORMAT bump leaves behind.
    for path in store.paths() {
        if path.starts_with("/ferris/cache") {
            store.delete(&path);
        }
    }

    // Open, and press Back before a single background slice has run.
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.clone()));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert!(emu.has_background_work(), "the cold open decodes in slices");
    assert!(
        emu.scene()
            .iter()
            .any(|e| matches!(e, Element::Text { text, .. } if text.contains("Restoring"))),
        "the just-opened page wears the restore banner, not a bare blank"
    );
    let progress_before = store.file(PROGRESS_PATH).expect("saved place");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library", "Back cancels the open at once");
    assert_eq!(
        store.file(PROGRESS_PATH),
        Some(progress_before),
        "cancelling the open must not touch the saved place"
    );

    // Reopen in the same session: closing returns the decoder's borrowed
    // buffers before the marker resumes the build.
    emu.run_background_to_idle();
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "the place survives the cancelled open"
    );
}

#[test]
fn a_legacy_flat_bookmark_past_the_decoded_prefix_restores_once_decode_reaches_it() {
    // A bookmark saved by pre-tag firmware is a flat byte offset over the
    // concatenated section files. When the cache must rebuild (here: a stale
    // format stamp) the offset can't be translated at open — the prefix hasn't
    // decoded yet — but the rebuild reproduces identical section lengths, so
    // the reader must keep the flat place pending, re-translate it as sections
    // complete, and land exactly on it. Losing it (restoring from the start and
    // then overwriting the bookmark) is the failure this guards against.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);

    // Recover the tagged place the session saved, and flatten it: the global
    // byte offset = the lengths of the sections before it + the local offset.
    let progress = store.file(PROGRESS_PATH).expect("progress file");
    let progress = String::from_utf8(progress).expect("utf8");
    let (pos, _path) = progress
        .lines()
        .next()
        .and_then(|l| l.split_once(' '))
        .expect("a saved place");
    let block: u64 = pos
        .split_once('.')
        .expect("block.within")
        .0
        .parse()
        .unwrap();
    let (section, local) =
        ferris_core::doc::structured::split_section_position(block).expect("tagged place");
    let cache_dir = {
        let fbk = store
            .paths()
            .into_iter()
            .find(|p| p.ends_with(".fbk"))
            .expect("section files exist");
        fbk.rsplit_once('/').expect("dir").0.to_string()
    };
    let flat: u64 = (0..section)
        .map(|s| {
            store
                .file(&format!("{cache_dir}/{s}.fbk"))
                .map_or(0, |b| b.len() as u64)
        })
        .sum::<u64>()
        + local;
    store.seed(PROGRESS_PATH, format!("{flat}.0 /novel.epub\n").as_bytes());
    assert!(section > 0, "the saved place must be past section 0");

    // Force a rebuild the way a format bump does: restamp the marker stale.
    let marker_path = store
        .paths()
        .into_iter()
        .find(|p| p.ends_with(".don"))
        .expect("marker exists");
    let marker = store.file(&marker_path).expect("marker bytes");
    let counts = marker
        .iter()
        .position(|&b| b == b' ')
        .and_then(|space| marker.get(space..))
        .expect("marker holds counts");
    let mut restamped = b"3".to_vec();
    restamped.extend_from_slice(counts);
    store.seed(&marker_path, &restamped);

    let mut emu = open_book(store);
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "the flat bookmark translates as the rebuild passes it and restores exactly"
    );
}

#[test]
fn prev_works_shortly_after_a_deep_restore_before_the_backfill_finishes() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // The restore window decodes a couple of pages *before* the place right
    // after the place itself, and page history walks back through the
    // contiguously decoded range — so a reader who lands and immediately
    // presses Prev gets the previous page while most of the book is still
    // decoding. (Before the window, the earlier sections decoded dead last and
    // Prev was a no-op until the whole backfill landed.)
    let para = "The lantern swayed against the low grey sky as the road wound down toward the \
        harbour, past shuttered houses and the long line of empty market stalls, while the wind \
        carried the smell of salt and coal smoke over the rooftops. ";
    let bodies: Vec<String> = (0..6)
        .map(|n| {
            (0..40)
                .map(|i| format!("<p>Chapter {n}, paragraph {i}. {para}</p>"))
                .collect()
        })
        .collect();
    let refs: Vec<(&str, &str)> = bodies.iter().map(|b| ("s", b.as_str())).collect();
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &epub_bytes(&refs));
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..30 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back);
        page
    };
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    // Land on the restored place first.
    let mut landed = false;
    for _ in 0..50_000 {
        if frame(&emu) == deep_page {
            landed = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(landed, "restore lands");

    // Prev succeeds once the window's backward step has decoded — well before
    // the decode finishes.
    let mut prev_worked = false;
    for _ in 0..50_000 {
        emu.press(Button::Up);
        if frame(&emu) != deep_page {
            prev_worked = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(prev_worked, "Prev turns back within the restore window");
    assert!(
        emu.has_background_work(),
        "…while most of the book is still decoding"
    );
    // And Next returns to the restored page.
    emu.press(Button::Down);
    assert_eq!(frame(&emu), deep_page, "Next returns to the restored place");
}

#[test]
fn after_a_deep_restore_prev_pages_back_into_the_backfilled_sections() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // The deep restore decodes the place's section first and backfills the
    // earlier sections last; once the backfill lands, Prev must walk back into
    // those sections exactly as if the book had decoded in order.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let (deep_page, page_before) = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..7 {
            emu.press(Button::Down);
        }
        let before = frame(&emu);
        emu.press(Button::Down);
        let deep = frame(&emu);
        emu.press(Button::Back);
        (deep, before)
    };

    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    emu.run_background_to_idle();
    assert_eq!(frame(&emu), deep_page, "restored to the place");
    emu.press(Button::Up);
    assert_eq!(
        frame(&emu),
        page_before,
        "Prev from a restored place pages back through the backfilled sections"
    );
}

#[test]
fn a_cache_format_bump_restores_the_reading_place() {
    // Exactly what a firmware upgrade with a CACHE_FORMAT bump leaves on the
    // card: a complete cache whose marker carries the *old* format stamp, the
    // old section files, the old page-map, and a deep bookmark. The reader must
    // re-decode and land back on the saved page — never trust the stale map or
    // the stale section offsets (seen on device: resuming through a stale map
    // walked the bookmark onto wrong pages).
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);

    // "Upgrade": restamp the marker with an older format, leaving all cache
    // artifacts (section files, pages.idx) in place.
    let marker_path = store
        .paths()
        .into_iter()
        .find(|p| p.ends_with(".don"))
        .expect("completion marker exists");
    let marker = store.file(&marker_path).expect("marker bytes");
    let counts = marker
        .iter()
        .position(|&b| b == b' ')
        .and_then(|space| marker.get(space..))
        .expect("marker holds counts");
    let mut restamped = b"3".to_vec();
    restamped.extend_from_slice(counts);
    store.seed(&marker_path, &restamped);

    let mut emu = open_book(store);
    assert!(
        emu.has_background_work(),
        "a stale format stamp forces a re-decode"
    );
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "after a format-bump re-decode the reader restores the saved page"
    );
}

#[test]
fn the_restore_banner_draws_in_a_pill_and_resolves_onto_the_place() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // A place saved deep inside a large section parks the reader (briefly, on
    // that section's first page) wearing "Restoring your place — N%" in the
    // banner pill; the moment the place's content streams in, the banner
    // resolves onto the saved page. (This asserts the banner's form and its
    // resolution; the percent's movement has its own test below.)
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &big_section_epub());
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..40 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back);
        page
    };
    unstamp_progress(&store);
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    let marker = |emu: &Emulator| -> Option<String> {
        emu.scene().iter().find_map(|e| match e {
            Element::Text { text, .. } if text.contains("Restoring") => Some(text.to_string()),
            _ => None,
        })
    };
    marker(&emu).expect("parked with a restore marker");
    assert!(
        emu.scene()
            .iter()
            .any(|e| matches!(e, Element::FillRounded { .. })),
        "the restore marker draws inside a banner pill, not as a bare line"
    );

    // The restore resolves onto the saved page — and does so while the book
    // still has background work (the banner never waits for the whole book).
    let mut landed = false;
    for _ in 0..10_000 {
        if frame(&emu) == deep_page {
            landed = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(landed, "the restore resolves onto the saved page");
    assert!(marker(&emu).is_none(), "the banner cleared on landing");
    emu.run_background_to_idle();
    assert_eq!(frame(&emu), deep_page);
}

#[test]
fn the_restore_banner_percent_moves_within_the_awaited_section() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // The restore waits on exactly one section, so a section-count percent
    // sat at 0 for the banner's whole life. The percent is byte-granular now
    // (compressed input consumed) — it must visibly climb while that single
    // section decodes.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &big_section_epub());
    {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..40 {
            emu.press(Button::Down);
        }
        emu.press(Button::Back);
    }
    unstamp_progress(&store);
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    let pct = |emu: &Emulator| -> Option<u32> {
        emu.scene().iter().find_map(|e| match e {
            Element::Text { text, .. } if text.contains("Restoring") => {
                text.split(&['-', '%'][..]).nth(1)?.trim().parse().ok()
            }
            _ => None,
        })
    };
    let mut seen: std::vec::Vec<u32> = std::vec::Vec::new();
    for _ in 0..10_000 {
        match pct(&emu) {
            Some(p) if seen.last() != Some(&p) => seen.push(p),
            Some(_) => {}
            // Banner gone: the restore landed.
            None if !seen.is_empty() => break,
            None => {}
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(
        seen.len() >= 2,
        "the restore percent must move while its section decodes, saw {seen:?}"
    );
    assert!(
        seen.iter().zip(seen.iter().skip(1)).all(|(a, b)| a <= b),
        "the restore percent must be monotonic, saw {seen:?}"
    );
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
        "the row's value shows the author: {texts:?}"
    );
}
