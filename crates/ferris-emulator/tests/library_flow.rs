//! Library browser and Recent Books flows: listing/filtering/sorting,
//! directory navigation, page jumps, book selection recording recents,
//! the no-card screen, and host-directory (DirStorage) end-to-end — all
//! through the real application core.
//!
//! The browser has no state accessor on purpose; tests observe it the way
//! a reader does — through navigation side effects and the recents file
//! it writes (selecting an entry proves which row was selected).

use std::path::PathBuf;

use ferris_core::render::Element;
use ferris_core::state_paths::{RECENT_PATH, SETTINGS_PATH};
use ferris_core::typography::text_width;
use ferris_core::{doc::structured, doc::Position, progress::Progress, Settings};
use ferris_emulator::{DeviceProfile, DirStorage, Emulator, MemoryStorage};
use ferris_hal::{Button, RefreshMode};

mod common;
use common::epub_bytes_titled;

fn snapshot(emu: &Emulator, name: &str) {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("ui-snapshots")
        .join(format!("{name}.png"));
    emu.save_png(&path).expect("write snapshot png");
}

/// Recents file content as paths, or empty if absent.
fn recents_in(store: &MemoryStorage) -> Vec<String> {
    let Some(bytes) = store.file(RECENT_PATH) else {
        return Vec::new();
    };
    String::from_utf8(bytes)
        .expect("recents file is utf-8")
        .lines()
        .map(str::to_string)
        .collect()
}

fn scene_has_text(emu: &Emulator, expected: &str) -> bool {
    emu.scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == expected))
}

fn decode_status(emu: &Emulator) -> Option<String> {
    emu.scene().iter().find_map(|element| match element {
        Element::Text { text, .. } if text.starts_with("Decoding ") => Some(text.to_string()),
        _ => None,
    })
}

fn scene_has_sheet_text(emu: &Emulator, expected: &str) -> bool {
    let (_, height) = emu.screen_size();
    emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, y, .. } if text == expected && *y > height as i32 - 100),
    )
}

fn scene_has_hold_hint(emu: &Emulator) -> bool {
    emu.scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text.starts_with("Hold ")))
}

/// Boot an X4 on the given storage and open the Library (first home entry).
fn open_library(store: MemoryStorage) -> Emulator {
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "library");
    emu
}

/// Confirm on the selected book: it opens in the reader (recording recents on
/// the way in). Back out of the reader, returning to the list unchanged, so
/// the caller can keep navigating. Selecting a book is now a round trip
/// through the reader rather than an in-place record.
fn select_book(emu: &mut Emulator) {
    emu.press(Button::Confirm);
    assert_eq!(
        emu.activity(),
        "reader",
        "selecting a book opens the reader"
    );
    emu.press(Button::Back);
    assert_eq!(
        emu.activity(),
        "library",
        "Back leaves the reader for the list"
    );
}

#[test]
fn browser_lists_dirs_first_then_files_case_insensitively() {
    // Expected visible order: Books (folder first), alpha.txt, Zebra.epub
    // (case-insensitive name sort).
    let store = MemoryStorage::new();
    store.seed("/Zebra.epub", b"z");
    store.seed("/alpha.txt", b"a");
    store.seed("/Books/nested.epub", b"n");
    let mut emu = open_library(store.clone());
    snapshot(&emu, "x4-library-root");
    assert!(scene_has_text(&emu, "Books"));
    assert!(scene_has_text(&emu, ">"));
    assert!(!scene_has_text(&emu, "[Books]"));
    assert_eq!(
        emu.scene()
            .iter()
            .filter(|element| matches!(element, Element::EntryIcon { .. }))
            .count(),
        3,
        "each visible folder/book has one icon"
    );

    // Index 0 must be the directory: Confirm descends instead of opening a
    // reader.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "library");
    assert_eq!(recents_in(&store), Vec::<String>::new());
    assert!(scene_has_text(&emu, "Hold Back: root"));
    assert!(!scene_has_text(&emu, "Hold Up/Down: page"));
    snapshot(&emu, "x4-library-books-dir");

    // Inside /Books the only row is nested.epub; selecting it records the
    // full path and opens the reader.
    select_book(&mut emu);
    assert_eq!(recents_in(&store), ["/Books/nested.epub"]);

    // Back out of /Books to the root, re-selecting the directory we came out
    // of: one Down then lands on alpha.txt.
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
    emu.press(Button::Down);
    select_book(&mut emu);
    assert_eq!(recents_in(&store), ["/alpha.txt", "/Books/nested.epub"]);

    // One more Down: Zebra.epub sorts after alpha.txt.
    emu.press(Button::Down);
    select_book(&mut emu);
    assert_eq!(
        recents_in(&store),
        ["/Zebra.epub", "/alpha.txt", "/Books/nested.epub"]
    );
}

#[test]
fn directory_changes_use_a_fast_refresh() {
    // Regression: descending, ascending, and root-jumping inside the browser
    // used to force a ~2.7s full flash — the whole reason browsing "felt
    // slow af". They must be Fast (the every-N streak clears ghosting).
    let store = MemoryStorage::new();
    store.seed("/Folder/Sub/book.txt", b"x");
    store.seed("/Folder/near.txt", b"x");
    let mut emu = open_library(store); // finish_boot + push Library (fresh streak)
    emu.press(Button::Confirm); // descend into [Folder]
    assert_eq!(emu.activity(), "library");
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Fast),
        "descend must be Fast"
    );
    emu.press(Button::Confirm); // descend into [Sub]
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Fast));
    emu.long_press(Button::Back); // jump to root
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Fast),
        "root-jump must be Fast"
    );
    emu.press(Button::Confirm); // back into [Folder]
    emu.press(Button::Back); // ascend to root
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Fast),
        "ascend must be Fast"
    );
}

#[test]
fn sibling_directories_open_to_their_own_contents() {
    // Two sibling dirs with distinct contents: moving between them then
    // descending must open the right one — a path-building slip would show
    // the other's file.
    let store = MemoryStorage::new();
    store.seed("/AA/apple.txt", b"a");
    store.seed("/BB/banana.txt", b"b");
    let mut emu = open_library(store.clone());
    // Root lists [AA], [BB]. Move between them, land back on AA.
    emu.press(Button::Down); // onto [BB]
    emu.press(Button::Up); // back onto [AA]
    emu.press(Button::Confirm); // descend into /AA
    select_book(&mut emu); // apple.txt -> reader -> back to /AA
    assert_eq!(recents_in(&store), ["/AA/apple.txt"]);

    // Back to root, over to BB, descend into it.
    emu.press(Button::Back); // /AA -> root
    emu.press(Button::Down); // onto [BB]
    emu.press(Button::Confirm); // descend
    select_book(&mut emu); // banana.txt -> reader -> back to /BB
    assert_eq!(recents_in(&store), ["/BB/banana.txt", "/AA/apple.txt"]);
}

#[test]
fn backing_out_and_re_descending_stays_correct() {
    // Descend, back out to the parent, descend again — the re-read listing
    // must stay correct.
    let store = MemoryStorage::new();
    store.seed("/Docs/one.txt", b"1");
    store.seed("/Docs/two.txt", b"2");
    let mut emu = open_library(store.clone());
    emu.press(Button::Confirm); // into /Docs (only dir at root)
    select_book(&mut emu); // one.txt (sorts before two.txt) -> reader -> /Docs
    emu.press(Button::Back); // /Docs -> root
    emu.press(Button::Confirm); // into /Docs again
    emu.press(Button::Down); // two.txt
    select_book(&mut emu); // two.txt -> reader -> /Docs
    assert_eq!(recents_in(&store), ["/Docs/two.txt", "/Docs/one.txt"]);
}

#[test]
fn browser_hides_dotfiles_state_dir_and_foreign_extensions() {
    let store = MemoryStorage::new();
    store.seed("/notes.pdf", b"x");
    store.seed("/.hidden.epub", b"x");
    store.seed("/ferris/settings.bin", b"x");
    store.seed("/System Volume Information/x.epub", b"x");
    store.seed_dir("/.git");
    let mut emu = open_library(store.clone());
    snapshot(&emu, "x4-library-empty");
    assert!(scene_has_sheet_text(&emu, "Back"));
    for dead in ["Select", "Open", "Up", "Down", "Retry"] {
        assert!(!scene_has_sheet_text(&emu, dead));
    }

    // Everything is filtered: the list is empty, so Confirm neither
    // navigates, records, nor burns a refresh.
    let frames = emu.frames().len();
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "library");
    assert_eq!(recents_in(&store), Vec::<String>::new());
    assert_eq!(emu.frames().len(), frames, "empty-list input must be free");

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn selection_wraps_and_extension_matching_ignores_case() {
    let store = MemoryStorage::new();
    store.seed("/b.txt", b"x");
    store.seed("/A.EPUB", b"x");
    let mut emu = open_library(store.clone());

    // Up from the first entry wraps to the last (b.txt).
    emu.press(Button::Up);
    select_book(&mut emu);
    assert_eq!(recents_in(&store), ["/b.txt"]);

    // Down wraps forward again to A.EPUB (uppercase extension included).
    emu.press(Button::Down);
    select_book(&mut emu);
    assert_eq!(recents_in(&store), ["/A.EPUB", "/b.txt"]);
}

#[test]
fn long_press_pages_through_a_long_list() {
    // 40 books: book-00 .. book-39; both devices fit 14 rows plus the hint.
    let store = MemoryStorage::new();
    for i in 0..40 {
        store.seed(&format!("/book-{i:02}.txt"), b"x");
    }
    let mut emu = open_library(store.clone());
    assert!(scene_has_text(&emu, "Hold Up/Down: page"));
    assert!(!scene_has_text(&emu, "Hold Back: root"));
    snapshot(&emu, "x4-library-paged");

    // Long-press Down jumps to the top of page 2.
    emu.long_press(Button::Down);
    select_book(&mut emu);
    assert_eq!(recents_in(&store)[0], "/book-14.txt");

    // Two more forward jumps: page 3 (index 28), then wrap to index 0.
    emu.long_press(Button::Down);
    select_book(&mut emu);
    assert_eq!(recents_in(&store)[0], "/book-28.txt");
    emu.long_press(Button::Down);
    select_book(&mut emu);
    assert_eq!(recents_in(&store)[0], "/book-00.txt");

    // Long-press Up from page 1 wraps to the last page's start.
    emu.long_press(Button::Up);
    select_book(&mut emu);
    assert_eq!(recents_in(&store)[0], "/book-28.txt");
}

#[test]
fn nested_long_list_shows_both_library_hold_actions() {
    let store = MemoryStorage::new();
    for i in 0..30 {
        store.seed(&format!("/Shelf/book-{i:02}.txt"), b"x");
    }
    let mut emu = open_library(store.clone());
    emu.press(Button::Confirm);

    assert!(scene_has_text(&emu, "Hold Up/Down: page | Hold Back: root"));
    snapshot(&emu, "x4-library-paged-below-root");
    emu.long_press(Button::Down);
    select_book(&mut emu);
    assert_eq!(recents_in(&store)[0], "/Shelf/book-14.txt");
}

#[test]
fn longest_library_hold_hint_fits_both_profiles() {
    const HINT: &str = "Hold Up/Down: page | Hold Back: root";
    for profile in [DeviceProfile::x3(), DeviceProfile::x4()] {
        let store = MemoryStorage::new();
        for i in 0..30 {
            store.seed(&format!("/Shelf/book-{i:02}.txt"), b"x");
        }
        let mut emu = Emulator::with_storage(profile, Box::new(store));
        emu.finish_boot();
        emu.press(Button::Confirm);
        emu.press(Button::Confirm);
        let (width, height) = emu.screen_size();
        let (font, weight, x, y) = emu
            .scene()
            .iter()
            .find_map(|element| match element {
                Element::Text {
                    text,
                    font,
                    weight,
                    x,
                    y,
                    ..
                } if text == HINT => Some((*font, *weight, *x, *y)),
                _ => None,
            })
            .expect("combined hold hint");
        let text_width = text_width(font, weight, HINT) as i32;
        assert!(x - text_width / 2 >= 24);
        assert!(x + text_width / 2 <= width as i32 - 24);
        assert!(y < height as i32 - 40, "hint stays above the button tabs");
    }
}

#[test]
fn empty_library_folder_shows_no_hold_hint() {
    let store = MemoryStorage::new();
    store.seed_dir("/Empty");
    let mut emu = open_library(store);
    emu.press(Button::Confirm);

    assert!(!scene_has_hold_hint(&emu));
    snapshot(&emu, "x4-library-empty-below-root");
}

#[test]
fn back_walks_up_and_long_press_back_jumps_to_root() {
    let store = MemoryStorage::new();
    store.seed("/a/b/deep.epub", b"x");
    store.seed("/top.txt", b"x");
    let mut emu = open_library(store.clone());

    // Descend /a then /a/b ([a] and [b] are the only dirs, sorted first).
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    select_book(&mut emu); // deep.epub -> reader -> back to /a/b
    assert_eq!(recents_in(&store), ["/a/b/deep.epub"]);

    // Long-press Back jumps straight to the root: selecting the first
    // entry now descends into /a again (proving we're at the root), and
    // Back exits to home from the root.
    emu.long_press(Button::Back);
    emu.press(Button::Down); // move off [a] onto top.txt
    select_book(&mut emu); // top.txt -> reader -> back to root
    assert_eq!(recents_in(&store)[0], "/top.txt");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn recent_books_truncates_a_long_title() {
    // The shared `widgets::row` truncation must apply to Recent Books too
    // (it used to pass raw names, overflowing the row). Long name in, no
    // ink past the right margin.
    let long = "/An Extremely Long Book Title That Runs Well Past The Right Edge.epub";
    let store = MemoryStorage::new();
    store.seed(long, b"x");
    let mut recents = String::from(long);
    recents.push('\n');
    store.seed(RECENT_PATH, recents.as_bytes());
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");
    // The label row sits at METRICS.list_top (110) .. +row_height; assert no
    // black pixels in the rightmost margin band of that row (truncation
    // keeps the `...` clear of the edge).
    let (w, _) = emu.screen_size();
    let mut right_margin_ink = 0;
    for y in 112..150 {
        for x in (w - 12)..w {
            if emu.pixel(x, y) {
                right_margin_ink += 1;
            }
        }
    }
    assert_eq!(
        right_margin_ink, 0,
        "truncated label must not paint into the right margin"
    );
    snapshot(&emu, "x4-recent-books-long-title");
}

#[test]
fn recent_books_repaints_as_predecode_advances() {
    let store = MemoryStorage::new();
    let body = "Background preparation should visibly advance on this list. ".repeat(500);
    store.seed(
        "/background.epub",
        &epub_bytes_titled(
            "Prepared in the Background",
            "Ferris Worker",
            &[("one", &body), ("two", &body), ("three", &body)],
        ),
    );
    store.seed(RECENT_PATH, b"/background.epub\n");
    let mut progress = Progress::default();
    progress.set(
        "/background.epub",
        Position {
            block: structured::section_position(1, 0),
            within: 0,
        },
    );
    progress.save(&mut store.clone()).expect("save bookmark");
    store.seed(
        SETTINGS_PATH,
        &Settings {
            predecode_books: true,
            ..Settings::default()
        }
        .encode(),
    );

    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");

    assert_eq!(decode_status(&emu).as_deref(), Some("Decoding 0%"));

    // The first heartbeat may also pick up metadata written by the decoder
    // during the navigation present. Establish the settled visible state.
    emu.tick();
    let first = decode_status(&emu).expect("a queued recent EPUB reports decode progress");

    let frames = emu.frames().len();
    emu.tick();
    assert_eq!(
        emu.frames().len(),
        frames,
        "an unchanged percentage does not refresh the e-ink panel"
    );

    let mut advanced = None;
    for _ in 0..1_000 {
        for _ in 0..8 {
            let _ = emu.step_background();
        }
        let frames = emu.frames().len();
        emu.tick();
        if let Some(status) = decode_status(&emu).filter(|status| status != &first) {
            assert_eq!(emu.frames().len(), frames + 1);
            advanced = Some(status);
            break;
        }
    }
    assert!(advanced.is_some(), "the visible percentage advances");

    emu.run_background_to_idle();
    let frames = emu.frames().len();
    emu.tick();
    assert_eq!(emu.frames().len(), frames + 1);
    assert!(
        decode_status(&emu).is_none(),
        "completed work is no longer busy"
    );
    assert!(
        !scene_has_text(&emu, "Decoded 100%"),
        "completed decoding does not masquerade as reading progress"
    );
    assert!(emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, .. } if text.starts_with("Prepared in"))
    ));
    assert!(scene_has_text(&emu, "Ferris Worker"));
    assert!(
        emu.scene().iter().any(|element| matches!(
            element,
            Element::ProgressBar {
                percent: 1..=99,
                ..
            }
        )),
        "a percent-less bookmark gains reading progress from its completed cache"
    );
}

#[test]
fn missing_sd_root_shows_the_error_screen_and_stays_navigable() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("does-not-exist");
    let _ = std::fs::remove_dir_all(&root);
    let mut emu =
        Emulator::with_storage(DeviceProfile::x4(), Box::new(DirStorage::new(root.clone())));
    emu.finish_boot();
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "library");
    assert!(
        emu.ink_coverage() > 0.0,
        "error screen must render something"
    );
    assert!(scene_has_text(&emu, "No SD card"));
    assert!(scene_has_sheet_text(&emu, "Back"));
    assert!(scene_has_sheet_text(&emu, "Retry"));
    for dead in ["Select", "Open", "Up", "Down"] {
        assert!(!scene_has_sheet_text(&emu, dead));
    }
    snapshot(&emu, "x4-library-no-card");

    // A failed retry stays on the same clear, actionable error.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "library");
    assert!(scene_has_text(&emu, "No SD card"));
    assert!(scene_has_sheet_text(&emu, "Retry"));

    // Inserting a card before Retry reloads this Library in place.
    std::fs::create_dir_all(&root).expect("insert card");
    std::fs::write(root.join("recovered.txt"), b"Readable after retry.").expect("seed book");
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "library");
    assert!(scene_has_text(&emu, "recovered"));
    assert!(!scene_has_sheet_text(&emu, "Retry"));

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
    drop(emu);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn dir_storage_browses_and_persists_on_the_host_filesystem() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("sd-e2e");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("Novels")).expect("seed dirs");
    std::fs::write(root.join("Novels/the-silent-meadow.epub"), b"content").expect("seed book");

    let mut emu =
        Emulator::with_storage(DeviceProfile::x4(), Box::new(DirStorage::new(root.clone())));
    emu.finish_boot();
    emu.press(Button::Confirm); // Library
    emu.press(Button::Confirm); // [Novels]
    emu.press(Button::Confirm); // the-silent-meadow.epub -> reader
    assert_eq!(emu.activity(), "reader");
    let recents = std::fs::read_to_string(root.join("ferris/recent.txt")).expect("recents file");
    assert_eq!(recents, "/Novels/the-silent-meadow.epub\n");

    // A settings change persists into the same mounted directory.
    emu.press(Button::Back); // reader -> /Novels
    emu.long_press(Button::Back); // library root
    emu.press(Button::Back); // home
    emu.press(Button::Down);
    emu.press(Button::Down);
    emu.press(Button::Confirm); // Settings
    emu.press(Button::Right); // select Font size
    emu.press(Button::Confirm); // adjust font size
    let settings_file = root.join(SETTINGS_PATH.trim_start_matches('/'));
    assert!(
        settings_file.is_file(),
        "settings must persist on the mounted SD dir"
    );
}

#[test]
fn recent_books_screen_lists_selects_and_removes() {
    let store = MemoryStorage::new();
    store.seed("/one.epub", b"1");
    store.seed("/two.txt", b"2");
    store.seed(RECENT_PATH, b"/one.epub\n/two.txt\n");
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.clone()));
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");
    assert!(scene_has_text(&emu, "Hold Select: remove"));
    snapshot(&emu, "x4-recent-books");

    // Confirm on the second row re-records it as most recent and opens the
    // reader; Back returns to the (re-ordered) list.
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert_eq!(recents_in(&store), ["/two.txt", "/one.epub"]);
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "recent-books");

    // Long-press Confirm removes the (now first) selected row.
    emu.long_press(Button::Confirm);
    assert_eq!(recents_in(&store), ["/one.epub"]);

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn recent_books_screen_prunes_vanished_books_on_entry() {
    let store = MemoryStorage::new();
    store.seed("/kept.epub", b"k");
    store.seed(RECENT_PATH, b"/kept.epub\n/vanished.epub\n");
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.clone()));
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");
    assert_eq!(recents_in(&store), ["/kept.epub"]);
}

#[test]
fn home_with_recents_stays_simple_and_keeps_library_first() {
    let store = MemoryStorage::new();
    store.seed("/kept.txt", b"Readable book.");
    store.seed(RECENT_PATH, b"/vanished.epub\n/kept.txt\n");
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.clone()));
    emu.finish_boot();

    assert!(!scene_has_text(&emu, "kept"));
    assert!(!scene_has_text(&emu, "Continue reading"));
    assert_eq!(recents_in(&store), ["/vanished.epub", "/kept.txt"]);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "library");
}

#[test]
fn empty_recent_books_screen_is_inert_but_renders() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");
    assert!(emu.ink_coverage() > 0.0);
    assert!(!scene_has_hold_hint(&emu));
    assert!(scene_has_sheet_text(&emu, "Back"));
    for dead in ["Select", "Up", "Down", "Retry"] {
        assert!(!scene_has_sheet_text(&emu, dead));
    }
    snapshot(&emu, "x4-recent-books-empty");
    let frames = emu.frames().len();
    emu.press(Button::Confirm);
    emu.long_press(Button::Confirm);
    emu.press(Button::Down);
    assert_eq!(emu.frames().len(), frames, "empty-list input must be free");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn browser_survives_a_reboot_with_recents_intact() {
    let store = MemoryStorage::new();
    store.seed("/persisted.epub", b"x");
    {
        let mut first = open_library(store.clone());
        first.press(Button::Confirm);
        assert_eq!(recents_in(&store), ["/persisted.epub"]);
    }
    // "Reboot": recents list is still there for the new session.
    let mut second = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.clone()));
    second.finish_boot();
    second.press(Button::Down);
    second.press(Button::Confirm);
    assert_eq!(second.activity(), "recent-books");
    assert_eq!(recents_in(&store), ["/persisted.epub"]);
}
