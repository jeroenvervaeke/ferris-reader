use super::*;

fn exact_text(emu: &Emulator, expected: &str) -> bool {
    emu.scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == expected))
}

#[test]
fn txt_jump_adjusts_confirms_persists_and_keeps_prev_working() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book_on(DeviceProfile::x3(), store.clone());
    let first = frame(&emu);

    emu.press(Button::Confirm); // Menu; Jump to is first for TXT.
    assert!(exact_text(&emu, "Jump to"));
    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Current: 0%"));
    assert!(exact_text(&emu, "0%"));
    for label in ["Cancel", "Jump", "-10%", "+10%", "-1%", "+1%"] {
        assert!(scene_has_text(&emu, label), "dialog contains {label:?}");
    }
    snapshot(&emu, "x3-reader-jump");

    emu.press(Button::Right);
    emu.press(Button::Down);
    assert!(exact_text(&emu, "11%"), "coarse + fine adjustment");
    emu.press(Button::Confirm);
    let jumped = frame(&emu);
    assert_ne!(jumped, first, "confirm replaces the visible page");

    emu.press(Button::Up);
    assert_ne!(frame(&emu), jumped, "Prev works after a direct jump");
    emu.press(Button::Down);
    assert_eq!(frame(&emu), jumped, "Next returns to the jumped page");

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");
    let saved = store.file(PROGRESS_PATH).expect("jumped place was saved");
    assert_ne!(
        saved.split(|byte| *byte == b'.').next(),
        Some(b"0".as_slice()),
        "the persisted block is no longer the start"
    );
    emu.press(Button::Confirm);
    assert_eq!(frame(&emu), jumped, "reopening restores the jumped place");
}

#[test]
fn jump_cancel_preserves_the_page_and_saved_progress() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store.clone());
    emu.press(Button::Down);
    let page = frame(&emu);
    let progress = store.file(PROGRESS_PATH);

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.press(Button::Right);
    emu.press(Button::Down);
    emu.press(Button::Back); // Dialog -> menu.
    assert!(exact_text(&emu, "Jump to"));
    emu.press(Button::Back); // Menu -> unchanged page.

    assert_eq!(frame(&emu), page);
    assert_eq!(
        store.file(PROGRESS_PATH),
        progress,
        "drafting and cancelling never saves a destination"
    );
}

#[test]
fn txt_jump_clamps_at_both_boundaries() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.press(Button::Left);
    emu.press(Button::Up);
    assert!(exact_text(&emu, "0%"), "lower adjustments clamp");

    for _ in 0..10 {
        emu.press(Button::Right);
    }
    emu.press(Button::Right);
    emu.press(Button::Down);
    assert!(exact_text(&emu, "100%"), "upper adjustments clamp");
    emu.press(Button::Confirm);
    assert!(scene_has_text(&emu, "· End ·"));
}

#[test]
fn complete_epub_jump_shows_pages_and_lands_on_a_mapped_page() {
    let store = MemoryStorage::new();
    let prose = "Mapped jump prose fills enough lines to make many pages. ".repeat(400);
    store.seed(
        "/mapped.epub",
        &epub_bytes(&[("chapter", &format!("<h1>Mapped</h1><p>{prose}</p>"))]),
    );
    let mut emu = open_book(store);
    emu.run_background_to_idle();
    let first = frame(&emu);

    emu.press(Button::Confirm);
    emu.press(Button::Down); // Contents -> Jump to.
    emu.press(Button::Confirm);
    assert!(scene_texts(&emu)
        .iter()
        .any(|text| text.starts_with("Current: 0% - Page 1 of ")));
    assert!(scene_texts(&emu)
        .iter()
        .any(|text| text.starts_with("Page 1 of ")));
    snapshot(&emu, "x4-reader-jump-pages");

    emu.press(Button::Right);
    emu.press(Button::Confirm);
    let jumped = frame(&emu);
    assert_ne!(jumped, first);
    emu.press(Button::Up);
    assert_ne!(frame(&emu), jumped, "mapped EPUB retains Prev");
}

#[test]
fn incomplete_epub_explains_why_jump_is_not_ready() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    store.seed(
        SETTINGS_PATH,
        &Settings {
            disable_cache: true,
            ..Settings::default()
        }
        .encode(),
    );
    let prose = "Background decoding remains active for jump status. ".repeat(400);
    store.seed(
        "/partial.epub",
        &epub_bytes(&[
            ("opening", "<h1>Readable opening</h1><p>First page.</p>"),
            ("body", &format!("<p>{prose}</p>")),
        ]),
    );
    let mut emu = open_book(store.clone());
    assert!(emu.has_background_work());
    let page = frame(&emu);
    let progress = store.file(PROGRESS_PATH);

    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Jump to"));
    assert!(exact_text(&emu, "Preparing"));
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Book decoding is still in progress"));
    assert!(exact_text(&emu, "Keep reading and try again shortly"));
    assert!(!scene_has_sheet_text(&emu, "Jump"));
    snapshot(&emu, "x4-reader-jump-preparing");

    emu.press(Button::Back);
    emu.press(Button::Back);
    assert_eq!(frame(&emu), page);
    assert_eq!(store.file(PROGRESS_PATH), progress);
}
