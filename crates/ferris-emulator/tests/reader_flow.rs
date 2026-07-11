//! TXT reader flows, driven through the real application core: opening a book
//! from the library, paging forward and back, resuming at the saved place
//! across a "reboot", the end-of-book state, empty books, and the
//! not-yet-supported EPUB notice — plus X3 tilt paging.
//!
//! Pages are compared by their rendered pixels (`gray_frame`): the reader has
//! no state accessor, so "the page changed" / "we came back to the same page"
//! is observed exactly as a human would see it on the panel.

use std::path::PathBuf;

use ferris_core::progress::PROGRESS_PATH;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{Button, TiltDirection};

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
    let paragraph = "It was the best of times, it was the worst of times, it was the age of \
        wisdom, it was the age of foolishness, it was the epoch of belief, it was the epoch of \
        incredulity, it was the season of Light, it was the season of Darkness. ";
    (0..40)
        .map(|i| format!("Chapter {i}. {paragraph}\n\n"))
        .collect()
}

/// The rendered screen pixels — a page fingerprint for equality checks.
fn frame(emu: &Emulator) -> Vec<u8> {
    emu.gray_frame().pixels
}

/// Boot X4 on `store`, open the Library, and select the single book at the
/// root (index 0), landing in the reader.
fn open_book(store: MemoryStorage) -> Emulator {
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Library
    assert_eq!(emu.activity(), "library");
    emu.press(Button::Confirm); // the one book -> reader
    assert_eq!(emu.activity(), "reader");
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
fn epub_shows_the_unsupported_notice_and_saves_no_position() {
    let store = MemoryStorage::new();
    // Real-ish EPUB bytes: a zip local-file header, i.e. binary, not text.
    store.seed(
        "/book.epub",
        b"PK\x03\x04\x14\x00\x00\x00\x08\x00 binary zip payload",
    );
    let mut emu = open_book(store.clone());
    assert!(emu.ink_coverage() > 0.0, "the notice must render");
    snapshot(&emu, "x4-reader-epub-unsupported");

    let frames = emu.frames().len();
    emu.press(Button::Down); // paging an unsupported book is inert
    assert_eq!(emu.frames().len(), frames);

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
    // No reading position is stored for a format we can't page.
    assert!(
        store.file(PROGRESS_PATH).is_none(),
        "an unsupported book must not write a saved position"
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
fn x3_tilt_pages_the_reader() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Library
    emu.press(Button::Confirm); // book -> reader
    assert_eq!(emu.activity(), "reader");

    let page0 = frame(&emu);
    snapshot(&emu, "x3-reader-page0");
    emu.tilt(TiltDirection::Forward).expect("x3 has an imu");
    let page1 = frame(&emu);
    assert_ne!(page0, page1, "tilt forward turns the page");
    emu.tilt(TiltDirection::Backward).expect("x3 has an imu");
    assert_eq!(frame(&emu), page0, "tilt backward returns to the page");
}
