use super::*;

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
        .any(|e| matches!(e, Element::Text { text, .. } if text == "Clean screen")));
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

    emu.press(Button::Confirm); // Menu still keeps manual screen cleaning
    emu.press(Button::Right); // Jump
    emu.press(Button::Right); // Reading settings
    emu.press(Button::Right); // Clean screen
    let before = emu.display_busy_ms();
    emu.press(Button::Confirm);
    assert_eq!(emu.last_refresh(), Some(ferris_hal::RefreshMode::Half));
    assert!(
        emu.display_busy_ms() > before,
        "screen cleaning remains actionable from the menu"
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
    let before_loading = emu.display_busy_ms();
    emu.press(Button::Confirm);
    assert_eq!(
        emu.display_busy_ms(),
        before_loading,
        "the transient loading state must not spend a panel refresh"
    );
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
fn paused_decode_contents_resolves_same_section_fragments() {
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
    let filler = "Enough prose to put each heading on a distinct page. ".repeat(60);
    let mut opening = String::new();
    let mut links = String::new();
    for index in 0..4 {
        opening.push_str(&format!(
            "<h1 id=\"anchor-{index}\">ANCHOR {index}</h1><p>{filler}</p>"
        ));
        links.push_str(&format!(
            "<li><a href=\"s0.xhtml#anchor-{index}\">Jump {index}</a></li>"
        ));
    }
    let tail = "Keep the decoder active while Contents borrows its heap. ".repeat(400);
    links.push_str("<li><a href=\"s1.xhtml\">Tail</a></li>");
    store.seed(
        "/book.epub",
        &epub_bytes_with_nav(&[("opening", &opening), ("tail", &tail)], &links),
    );

    let mut emu = open_book(store);
    assert!(
        emu.has_background_work(),
        "the fixture must still be decoding"
    );
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.run_background_to_idle();

    for _ in 0..3 {
        emu.press(Button::Right);
    }
    emu.press(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text.contains("ANCHOR 3"))));
    assert!(
        emu.has_background_work(),
        "jumping from paused Contents must resume the decoder"
    );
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
