use super::*;

use ferris_core::progress::Progress;
use ferris_core::settings::ImageTones;
use ferris_core::state_paths::RECENT_PATH;
use ferris_core::typography::ReadSize;
use ferris_core::Settings;
use ferris_hal::Storage as _;

fn open_reading_settings(emu: &mut Emulator) {
    emu.press(Button::Confirm); // reader menu
    emu.press(Button::Right); // Jump -> Reading settings (text has no Contents)
    emu.press(Button::Confirm);
    assert!(scene_has_text(emu, "Reading settings"));
}

#[test]
fn reading_settings_apply_updates_the_book_and_persists_once() {
    let store = MemoryStorage::new();
    let inspect = store.clone();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);
    let page = frame(&emu);
    let recents = inspect.file(RECENT_PATH).expect("book recorded once");

    open_reading_settings(&mut emu);
    snapshot(&emu, "x4-reader-reading-settings");
    emu.press(Button::Down); // font: Large -> X-Large
    emu.press(Button::Right); // Text smoothing
    emu.press(Button::Down); // Off -> On
    emu.press(Button::Right); // Images
    emu.press(Button::Down); // Grayscale -> B&W small
    assert_eq!(
        emu.settings(),
        Settings::default(),
        "draft changes are not live before Apply"
    );

    emu.press(Button::Confirm); // Apply
    assert_eq!(emu.settings().font_size, ReadSize::ExtraLarge);
    assert!(emu.settings().text_antialias);
    assert_eq!(emu.settings().image_tones, ImageTones::BwSmall);
    assert_ne!(frame(&emu), page, "the visible page reflows immediately");
    let mut persisted = inspect.clone();
    assert_eq!(
        Settings::load_from(&mut persisted),
        Some(emu.settings()),
        "Apply persists the existing Settings schema"
    );
    assert_eq!(
        inspect.file(RECENT_PATH).as_deref(),
        Some(recents.as_slice()),
        "applying in place does not add another Recent Books entry"
    );
}

#[test]
fn reading_settings_cancel_discards_the_whole_draft() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);
    let page = frame(&emu);
    let settings = emu.settings();

    open_reading_settings(&mut emu);
    emu.press(Button::Down);
    emu.press(Button::Right);
    emu.press(Button::Down);
    emu.press(Button::Right);
    emu.press(Button::Down);
    emu.press(Button::Back); // Cancel

    assert_eq!(emu.settings(), settings);
    assert_eq!(frame(&emu), page, "Cancel reveals the untouched page");
    assert!(!scene_has_text(&emu, "Reading settings"));
}

#[test]
fn font_reflow_preserves_the_exact_saved_position() {
    let store = MemoryStorage::new();
    let inspect = store.clone();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);
    for _ in 0..4 {
        emu.press(Button::Down);
    }
    emu.tick();
    emu.run_background_to_idle();
    let mut before_store = inspect.clone();
    let before = Progress::load(&mut before_store)
        .expect("saved progress")
        .position_for("/book.txt")
        .expect("book position");
    let page = frame(&emu);

    open_reading_settings(&mut emu);
    emu.press(Button::Down); // X-Large
    emu.press(Button::Confirm); // Apply
    let applied = frame(&emu);

    let mut after_store = inspect.clone();
    let after = Progress::load(&mut after_store)
        .expect("saved progress")
        .position_for("/book.txt")
        .expect("book position");
    assert_eq!(after, before, "font reflow keeps the block/byte position");
    assert_ne!(applied, page, "the same position uses the new layout");

    emu.press(Button::Up);
    assert_ne!(frame(&emu), applied, "Prev still works after reflow");
    emu.press(Button::Down);
    assert_eq!(frame(&emu), applied, "Next returns to the reflowed anchor");
    drop(emu);

    let reopened = open_book(inspect);
    assert_eq!(
        frame(&reopened),
        applied,
        "a reboot lays out the saved anchor as the live reflow did"
    );
}

#[test]
fn failed_epub_reflow_keeps_the_page_and_draft_then_retries() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[("chapter", &format!("<p>{}</p>", multi_page_book()))]),
    );
    let mut emu = open_book(store.clone());
    emu.run_background_to_idle();
    let page = emu.gray_frame().pixels;
    let section = store
        .paths()
        .into_iter()
        .find(|path| path.ends_with("/0.fbk"))
        .expect("decoded section");
    let section_bytes = store.file(&section).expect("decoded section bytes");

    emu.press(Button::Confirm); // reader menu
    emu.press(Button::Right); // Contents -> Jump
    emu.press(Button::Right); // Jump -> Reading settings
    emu.press(Button::Confirm);
    assert!(scene_has_text(&emu, "Reading settings"));
    emu.press(Button::Down); // keep X-Large in the draft
    let mut card = store.clone();
    card.remove_file(&section).expect("remove decoded section");
    emu.press(Button::Confirm); // Apply fails without touching the page
    assert_eq!(emu.activity(), "reader");
    assert_eq!(emu.settings().font_size, ReadSize::Large);
    assert!(scene_has_text(&emu, "Couldn't apply changes"));
    assert!(
        scene_has_text(&emu, "X-Large"),
        "failed draft remains visible"
    );
    let failed = emu.gray_frame().pixels;
    let visible_rows = emu.screen_size().0 as usize * 400;
    assert_eq!(
        failed.get(..visible_rows),
        page.get(..visible_rows),
        "the readable part of the page stays intact behind the failure sheet"
    );

    store.seed(&section, &section_bytes);
    emu.press(Button::Confirm); // Retry
    assert_eq!(emu.activity(), "reader");
    assert_eq!(emu.settings().font_size, ReadSize::ExtraLarge);
    assert!(!scene_has_text(&emu, "Couldn't apply changes"));
}

#[test]
fn x3_sheet_omits_text_smoothing_that_the_panel_cannot_apply() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book_on(DeviceProfile::x3(), store);
    open_reading_settings(&mut emu);

    assert!(scene_has_text(&emu, "Font size"));
    assert!(scene_has_text(&emu, "Images"));
    assert!(!scene_has_text(&emu, "Text smoothing"));
    snapshot(&emu, "x3-reader-reading-settings");
}
