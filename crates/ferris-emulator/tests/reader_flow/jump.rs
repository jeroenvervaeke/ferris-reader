use super::*;

fn exact_text(emu: &Emulator, expected: &str) -> bool {
    emu.scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == expected))
}

fn mapped_epub_on(profile: DeviceProfile) -> (MemoryStorage, Emulator) {
    let store = MemoryStorage::new();
    let prose = "Mapped jump prose fills enough lines to make many pages. ".repeat(400);
    store.seed(
        "/mapped.epub",
        &epub_bytes(&[("chapter", &format!("<h1>Mapped</h1><p>{prose}</p>"))]),
    );
    let mut emu = open_book_on(profile, store.clone());
    emu.run_background_to_idle();
    (store, emu)
}

fn open_jump(emu: &mut Emulator) {
    emu.press(Button::Confirm); // Menu.
    emu.press(Button::Down); // Contents -> Jump to.
    emu.press(Button::Confirm);
}

fn decode_row_statuses(emu: &Emulator) -> Vec<String> {
    emu.scene()
        .iter()
        .filter_map(|element| match element {
            Element::Text {
                text,
                align: Align::Right,
                ..
            } if text.starts_with("Decoding ") && text.ends_with('%') => Some(text.to_string()),
            _ => None,
        })
        .collect()
}

fn destination_page(emu: &Emulator) -> u32 {
    scene_texts(emu)
        .iter()
        .find_map(|text| text.strip_prefix("Page ")?.parse().ok())
        .expect("destination page label")
}

fn total_pages(emu: &Emulator) -> u32 {
    scene_texts(emu)
        .iter()
        .find_map(|text| text.strip_prefix("of ")?.parse().ok())
        .expect("total page label")
}

#[test]
fn page_jump_adjusts_confirms_persists_and_keeps_prev_working() {
    let (store, mut emu) = mapped_epub_on(DeviceProfile::x3());
    let first = frame(&emu);

    open_jump(&mut emu);
    let total = total_pages(&emu);
    assert!(exact_text(&emu, "Jump to page"));
    assert!(exact_text(&emu, &format!("Current: Page 1 of {total}")));
    assert_eq!(destination_page(&emu), 1);
    assert!(
        scene_texts(&emu).iter().all(|text| !text.contains('%')),
        "the page picker contains no percentage controls"
    );
    for label in [
        "Cancel",
        "Jump",
        "-10 pages",
        "+10 pages",
        "-1 page",
        "+1 page",
    ] {
        assert!(scene_has_text(&emu, label), "dialog contains {label:?}");
    }
    snapshot(&emu, "x3-reader-jump-page");

    emu.press(Button::Right);
    emu.press(Button::Down);
    assert_eq!(destination_page(&emu), 12, "coarse + fine page adjustment");
    emu.press(Button::Confirm);
    let jumped = frame(&emu);
    assert_ne!(jumped, first, "confirm replaces the visible page");

    emu.press(Button::Confirm);
    assert!(exact_text(&emu, &format!("Page 12 of {total}")));
    emu.press(Button::Back);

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
    assert_eq!(frame(&emu), jumped, "reopening restores the jumped page");
}

#[test]
fn page_jump_cancel_preserves_the_page_and_saved_progress() {
    let (store, mut emu) = mapped_epub_on(DeviceProfile::x4());
    emu.press(Button::Down);
    let page = frame(&emu);
    let progress = store.file(PROGRESS_PATH);

    open_jump(&mut emu);
    emu.press(Button::Right);
    emu.press(Button::Down);
    emu.press(Button::Back); // Dialog -> menu.
    assert!(exact_text(&emu, "Jump to page"));
    emu.press(Button::Back); // Menu -> unchanged page.

    assert_eq!(frame(&emu), page);
    assert_eq!(
        store.file(PROGRESS_PATH),
        progress,
        "drafting and cancelling never saves a destination"
    );
}

#[test]
fn page_jump_clamps_at_both_boundaries() {
    let (_, mut emu) = mapped_epub_on(DeviceProfile::x4());

    open_jump(&mut emu);
    emu.press(Button::Left);
    emu.press(Button::Up);
    assert_eq!(destination_page(&emu), 1, "lower adjustments clamp");

    let total = total_pages(&emu);
    for _ in 0..total.div_ceil(10) {
        emu.press(Button::Right);
    }
    emu.press(Button::Right);
    emu.press(Button::Down);
    assert_eq!(destination_page(&emu), total, "upper adjustments clamp");
    emu.press(Button::Confirm);
    assert!(scene_has_text(&emu, "· End ·"));
}

#[test]
fn text_book_explains_that_page_jump_needs_a_page_map() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book_on(DeviceProfile::x3(), store);
    let page = frame(&emu);

    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Jump to page"));
    assert!(exact_text(&emu, "Unavailable"));
    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Page numbers are unavailable"));
    assert!(exact_text(&emu, "This book has no completed page map"));
    assert!(!scene_has_sheet_text(&emu, "Jump"));
    snapshot(&emu, "x3-reader-jump-unavailable");

    emu.press(Button::Back);
    emu.press(Button::Back);
    assert_eq!(frame(&emu), page);
}

#[test]
fn incomplete_epub_menu_reports_matching_live_decode_percentages() {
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
        &epub_bytes(&[("body", &format!("<h1>Readable opening</h1><p>{prose}</p>"))]),
    );
    let mut emu = open_book(store.clone());
    assert!(emu.has_background_work());
    let progress = store.file(PROGRESS_PATH);

    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Jump to page"));
    let initial = decode_row_statuses(&emu);
    assert_eq!(initial.len(), 2, "Contents and Jump both show a percentage");
    assert_eq!(initial[0], initial[1], "both rows use the same status");
    assert!(!exact_text(&emu, "Decoding"));
    assert!(!exact_text(&emu, "Preparing"));

    let mut advanced = None;
    for _ in 0..10_000 {
        if !emu.step_background() {
            break;
        }
        let current = decode_row_statuses(&emu);
        if current.len() == 2 && current[0] != initial[0] {
            advanced = Some(current);
            break;
        }
    }
    let advanced = advanced.expect("the visible percentage advances within one section");
    assert_eq!(advanced[0], advanced[1]);
    assert_ne!(advanced[0], "Decoding 100%", "updates before completion");

    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Book decoding is still in progress"));
    assert!(exact_text(&emu, "Keep reading and try again shortly"));
    assert!(!scene_has_sheet_text(&emu, "Jump"));
    snapshot(&emu, "x4-reader-jump-preparing");

    emu.press(Button::Back);
    emu.press(Button::Back);
    assert_eq!(store.file(PROGRESS_PATH), progress);
}
