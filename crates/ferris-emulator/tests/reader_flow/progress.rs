use super::*;

fn header_percent(emu: &Emulator) -> Option<u8> {
    emu.scene().iter().find_map(|element| match element {
        Element::Text {
            text,
            align: Align::Right,
            y,
            ..
        } if (20..60).contains(y) => text.strip_suffix('%')?.parse().ok(),
        _ => None,
    })
}

fn menu_percent(emu: &mut Emulator) -> Option<u8> {
    emu.press(Button::Confirm);
    let percent = emu.scene().iter().find_map(|element| match element {
        Element::Text {
            text,
            align: Align::Left,
            ..
        } => text.strip_suffix('%')?.parse().ok(),
        _ => None,
    });
    emu.press(Button::Back);
    percent
}

fn exact_text(emu: &Emulator, expected: &str) -> bool {
    emu.scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == expected))
}

#[test]
fn txt_progress_updates_persists_and_refreshes_recent_books() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store);
    assert_eq!(header_percent(&emu), None);
    assert_eq!(menu_percent(&mut emu), Some(0));

    for _ in 0..3 {
        emu.press(Button::Down);
    }
    let middle = menu_percent(&mut emu).expect("middle percentage");
    assert!((1..100).contains(&middle), "{middle}% is a middle place");

    emu.press(Button::Back); // Reader -> Library; save.
    emu.press(Button::Confirm); // Reopen.
    assert_eq!(header_percent(&emu), None);
    assert_eq!(
        menu_percent(&mut emu),
        Some(middle),
        "reopen restores the menu percentage"
    );

    emu.press(Button::Back); // Library.
    emu.press(Button::Back); // Home.
    emu.press(Button::Down); // Recent Books.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "recent-books");
    assert!(exact_text(&emu, &format!("{middle}%")));

    emu.press(Button::Confirm); // Open from Recent Books.
    for _ in 0..100 {
        if scene_has_text(&emu, "· End ·") {
            break;
        }
        emu.press(Button::Down);
    }
    assert!(scene_has_text(&emu, "· End ·"), "fixture reaches its end");
    assert_eq!(header_percent(&emu), None);
    assert_eq!(menu_percent(&mut emu), Some(100));

    emu.press(Button::Back); // Reveal the existing Recent Books activity.
    assert_eq!(emu.activity(), "recent-books");
    assert!(
        exact_text(&emu, "100%"),
        "the revealed parent reloads the saved percentage"
    );
}

#[test]
fn complete_epub_menu_shows_metadata_and_large_exact_page() {
    use ferris_core::typography::Font;

    let store = MemoryStorage::new();
    let prose = "A mapped paragraph with enough words to wrap across the screen. ".repeat(160);
    store.seed(
        "/mapped.epub",
        &epub_bytes_titled(
            "Mapped Garden",
            "Ada Fixture",
            &[("chapter", &format!("<h1>Chapter</h1><p>{prose}</p>"))],
        ),
    );
    let mut emu = open_book(store);
    emu.run_background_to_idle();
    assert_eq!(header_percent(&emu), None);

    emu.press(Button::Confirm);
    assert_eq!(header_percent(&emu), None);
    let page = emu
        .scene()
        .iter()
        .find_map(|element| match element {
            Element::Text {
                text,
                font: Font::Medium,
                ..
            } if text.starts_with("Page 1 of ") => Some(text.to_string()),
            _ => None,
        })
        .expect("large exact page count in the menu");
    let total: u32 = page
        .strip_prefix("Page 1 of ")
        .expect("page prefix")
        .parse()
        .expect("page total");
    assert!(total > 1);
    for expected in ["Mapped Garden", "Ada Fixture"] {
        assert!(exact_text(&emu, expected), "menu contains {expected:?}");
    }
    assert!(!exact_text(&emu, "0%"), "exact pages replace percentage");
    snapshot(&emu, "x4-reader-details-menu");

    emu.press(Button::Back);
    assert_eq!(header_percent(&emu), None);
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert!(
        exact_text(&emu, &format!("Page 2 of {total}")),
        "ordinary turns keep the exact page number"
    );
}

#[test]
fn partial_epub_does_not_claim_reading_progress() {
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
    let prose = "Background decoding remains active for this section. ".repeat(400);
    store.seed(
        "/partial.epub",
        &epub_bytes(&[
            ("opening", "<h1>Readable opening</h1><p>First page.</p>"),
            ("body", &format!("<p>{prose}</p>")),
        ]),
    );
    let mut emu = open_book(store);
    assert!(emu.has_background_work(), "fixture is still partial");
    assert_eq!(header_percent(&emu), None, "the title corner stays empty");

    emu.press(Button::Confirm);
    assert!(exact_text(&emu, "Progress unavailable"));
    assert!(
        scene_texts(&emu)
            .iter()
            .all(|text| !text.starts_with("Page ")),
        "no guessed page number is shown"
    );
}

#[test]
fn menu_uses_the_front_page_image_as_an_aspect_correct_bw_cover() {
    use ferris_core::typography::Font;

    let store = MemoryStorage::new();
    let tail: String = (0..80)
        .map(|i| format!("<p>Text-only paragraph {i} fills later pages.</p>"))
        .collect();
    store.seed(
        "/pictures.epub",
        &common::epub_bytes_with_images(
            &[("book", &format!("<img src=\"cover.png\"/>{tail}"))],
            &[("cover.png", &common::four_tone_png(200, 300))],
        ),
    );
    let mut emu = open_book_on(DeviceProfile::x3(), store);
    emu.run_background_to_idle();
    for _ in 0..10 {
        if emu
            .scene()
            .iter()
            .all(|element| !matches!(element, Element::Image { .. }))
        {
            break;
        }
        emu.press(Button::Down);
    }
    assert!(
        emu.scene()
            .iter()
            .all(|element| !matches!(element, Element::Image { .. })),
        "current page is text-only before opening the menu"
    );

    let gray_before = emu.gray_refreshes();
    let page = frame(&emu);
    emu.press(Button::Confirm);
    let cover = emu
        .scene()
        .iter()
        .find_map(|element| match element {
            Element::Image {
                x, y, w, h, data, ..
            } => Some((*x, *y, *w, *h, data.has_gray())),
            _ => None,
        })
        .expect("menu cover");
    assert_eq!((cover.2, cover.3, cover.4), (85, 128, false));
    let title = emu
        .scene()
        .iter()
        .find_map(|element| match element {
            Element::Text {
                text,
                align: Align::Left,
                x,
                y,
                ..
            } if text == "pictures" => Some((*x, *y)),
            _ => None,
        })
        .expect("menu title");
    assert!(title.0 > cover.0 + cover.2 as i32);
    assert_eq!(title.1, cover.1 + (Font::Medium.line_advance() / 2) as i32);
    assert_eq!(
        emu.gray_refreshes(),
        gray_before,
        "the dithered menu thumbnail stays on the B&W refresh path"
    );
    snapshot(&emu, "x3-reader-cover-menu");
    emu.press(Button::Back);
    assert_eq!(
        frame(&emu),
        page,
        "looking up the front-page cover preserves the visible page"
    );
}
