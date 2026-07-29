use super::*;

use ferris_core::progress::Progress;
use ferris_core::settings::ImageTones;
use ferris_core::state_paths::RECENT_PATH;
use ferris_core::typography::{Font, ReadSize};
use ferris_core::Settings;
use ferris_emulator::{DARK_GRAY, LIGHT_GRAY};
use ferris_hal::Storage as _;

fn open_reading_settings(emu: &mut Emulator) {
    emu.press(Button::Confirm); // reader menu
    emu.press(Button::Right); // Jump -> Reading settings (text has no Contents)
    emu.press(Button::Confirm);
    assert!(scene_has_text(emu, "Reading settings"));
}

fn reading_font(emu: &Emulator) -> ReadSize {
    emu.scene()
        .iter()
        .find_map(|element| match element {
            Element::Text {
                font: Font::Reading(size),
                ..
            } => Some(*size),
            _ => None,
        })
        .expect("reading text")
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
    assert_eq!(
        reading_font(&emu),
        ReadSize::ExtraLarge,
        "font changes preview on the page behind the sheet"
    );
    emu.press(Button::Right); // Text smoothing
    emu.press(Button::Down); // Off -> On
    assert!(
        emu.gray_frame()
            .pixels
            .iter()
            .any(|pixel| matches!(*pixel, LIGHT_GRAY | DARK_GRAY)),
        "text smoothing previews before Apply"
    );
    emu.press(Button::Right); // Images
    emu.press(Button::Down); // Grayscale -> B&W small
    assert_eq!(
        emu.settings(),
        Settings::default(),
        "live previews do not persist before Apply"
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
    assert_eq!(
        reading_font(&emu),
        ReadSize::ExtraLarge,
        "the draft is visible before Cancel"
    );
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
    let mut card = store.clone();
    card.remove_file(&section).expect("remove decoded section");
    emu.press(Button::Down); // the live X-Large preview fails transactionally
    assert_eq!(emu.activity(), "reader");
    assert_eq!(emu.settings().font_size, ReadSize::Large);
    assert!(scene_has_text(&emu, "Couldn't update preview"));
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
    assert!(!scene_has_text(&emu, "Couldn't update preview"));
}

#[test]
fn apply_persists_a_live_preview_without_reflowing_again() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[("chapter", &format!("<p>{}</p>", multi_page_book()))]),
    );
    let mut emu = open_book(store.clone());
    emu.run_background_to_idle();
    let section = store
        .paths()
        .into_iter()
        .find(|path| path.ends_with("/0.fbk"))
        .expect("decoded section");

    emu.press(Button::Confirm);
    emu.press(Button::Right);
    emu.press(Button::Right);
    emu.press(Button::Confirm);
    emu.press(Button::Down); // preview X-Large while the source is readable
    assert_eq!(reading_font(&emu), ReadSize::ExtraLarge);

    let mut card = store.clone();
    card.remove_file(&section).expect("remove decoded section");
    emu.press(Button::Confirm); // Apply only persists the existing preview

    assert!(!scene_has_text(&emu, "Reading settings"));
    assert_eq!(emu.settings().font_size, ReadSize::ExtraLarge);
}

#[test]
fn failed_cancel_keeps_the_preview_until_rollback_can_retry() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[("chapter", &format!("<p>{}</p>", multi_page_book()))]),
    );
    let mut emu = open_book(store.clone());
    emu.run_background_to_idle();
    let page = frame(&emu);
    let section = store
        .paths()
        .into_iter()
        .find(|path| path.ends_with("/0.fbk"))
        .expect("decoded section");
    let section_bytes = store.file(&section).expect("decoded section bytes");

    emu.press(Button::Confirm);
    emu.press(Button::Right);
    emu.press(Button::Right);
    emu.press(Button::Confirm);
    emu.press(Button::Down); // preview X-Large
    assert_eq!(reading_font(&emu), ReadSize::ExtraLarge);

    let mut card = store.clone();
    card.remove_file(&section).expect("remove decoded section");
    emu.press(Button::Back); // Cancel cannot re-read the original layout yet
    assert!(scene_has_text(&emu, "Couldn't update preview"));
    assert_eq!(
        reading_font(&emu),
        ReadSize::ExtraLarge,
        "a failed rollback leaves the valid preview intact"
    );
    assert_eq!(emu.settings().font_size, ReadSize::Large);

    store.seed(&section, &section_bytes);
    emu.press(Button::Back); // retry Cancel
    assert!(!scene_has_text(&emu, "Reading settings"));
    assert_eq!(reading_font(&emu), ReadSize::Large);
    assert_eq!(frame(&emu), page, "Cancel restores the exact visible page");
}

#[test]
fn image_tone_preview_is_live_and_cancel_restores_the_exact_frame() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &common::epub_bytes_with_images(
            &[("chapter", "<img src=\"tones.png\"/><p>Visible prose.</p>")],
            &[("tones.png", &common::four_tone_png(44, 28))],
        ),
    );
    let mut emu = open_book_on(DeviceProfile::x3(), store.clone());
    emu.run_background_to_idle();
    let image = store
        .paths()
        .into_iter()
        .find(|path| path.ends_with(".fim"))
        .expect("decoded image");
    let image_bytes = store.file(&image).expect("decoded image bytes");
    let (x, y, w, h) = emu
        .scene()
        .iter()
        .find_map(|element| match element {
            Element::Image { x, y, w, h, .. } => Some((*x, *y, *w, *h)),
            _ => None,
        })
        .expect("page image");
    let probe_x = (x + w as i32 / 2) as u32;
    let dark_band_y = (y + h as i32 * 3 / 8) as u32;
    let page = emu.gray_frame().pixels;
    assert_eq!(emu.gray_pixel(probe_x, dark_band_y), DARK_GRAY);

    emu.press(Button::Confirm);
    emu.press(Button::Right);
    emu.press(Button::Right);
    emu.press(Button::Confirm);
    emu.press(Button::Down); // font: Large -> X-Large
    assert_eq!(reading_font(&emu), ReadSize::ExtraLarge);
    emu.press(Button::Right); // Images
    emu.press(Button::Down); // Grayscale -> B&W small images
    assert_eq!(emu.gray_pixel(probe_x, dark_band_y), 0);
    assert_eq!(emu.settings().image_tones, ImageTones::Gray);

    let mut card = store.clone();
    card.remove_file(&image).expect("remove decoded image");
    emu.press(Button::Back);
    assert!(scene_has_text(&emu, "Couldn't update preview"));
    assert_eq!(
        emu.gray_pixel(probe_x, dark_band_y),
        0,
        "failed Cancel keeps the valid preview drawable"
    );

    store.seed(&image, &image_bytes);
    emu.press(Button::Back);
    assert_eq!(emu.gray_frame().pixels, page);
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
