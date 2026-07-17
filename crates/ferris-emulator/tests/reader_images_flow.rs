//! Reader image flow: an EPUB with pictures driven through the real `App` —
//! the decode → dither → `.fim` → preload → 4-level blit pipeline asserted on
//! the emulated glass, plus the grayscale-refresh economics around it (issue
//! #32: only image pages pay the gray pass; text pages keep the BW cadence).

mod common;

use ferris_core::render::Element;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage, DARK_GRAY, LIGHT_GRAY};
use ferris_hal::{Button, RefreshMode};

/// Open a seeded EPUB as the library's only book and fully decode it.
fn open_book(bytes: &[u8]) -> Emulator {
    let store = MemoryStorage::new();
    store.seed("/pictures.epub", bytes);
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Home -> Library
    emu.press(Button::Confirm); // the book -> reader
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    emu
}

/// The one image element on the current page: `(x, y, w, h, has_data)`.
fn image_box(emu: &Emulator) -> (i32, i32, u32, u32, bool) {
    let scene = emu.scene();
    let images: Vec<_> = scene
        .iter()
        .filter_map(|e| match e {
            Element::Image {
                x, y, w, h, data, ..
            } => Some((*x, *y, *w, *h, data.is_some())),
            _ => None,
        })
        .collect();
    assert_eq!(images.len(), 1, "exactly one image on the page");
    images[0]
}

#[test]
fn an_image_page_shows_all_four_tones_on_glass() {
    let emu = open_book(&common::epub_bytes_with_images(
        &[(
            "s",
            "<img src=\"tones.png\"/><p>Prose after the picture.</p>",
        )],
        &[("tones.png", &common::four_tone_png(200, 120))],
    ));
    let (x, y, w, h, has_data) = image_box(&emu);
    assert!(has_data, "the reader preloaded the page's pixels");
    assert_eq!((w, h), (200, 120), "narrower than the content width: 1:1");

    // Probe the vertical center of each horizontal band.
    let probe_x = (x + w as i32 / 2) as u32;
    let band_y = |band: u32| (y + (h as i32 * (band as i32 * 2 + 1)) / 8) as u32;
    assert_eq!(emu.gray_pixel(probe_x, band_y(0)), 0, "black band");
    assert_eq!(emu.gray_pixel(probe_x, band_y(1)), DARK_GRAY, "dark band");
    assert_eq!(emu.gray_pixel(probe_x, band_y(2)), LIGHT_GRAY, "light band");
    assert_eq!(emu.gray_pixel(probe_x, band_y(3)), 255, "white band");
    // The initial decode may present twice (placeholder first, then the
    // picture filling in); the steady-state cadence is pinned by
    // `text_pages_keep_the_bw_cadence_and_returning_pays_gray_again`.
    assert!(
        emu.gray_refreshes() >= 1,
        "the gray pass presented the page"
    );
}

#[test]
fn text_pages_keep_the_bw_cadence_and_returning_pays_gray_again() {
    let long_tail: String = (0..40).map(|i| format!("<p>Paragraph {i}.</p>")).collect();
    let mut emu = open_book(&common::epub_bytes_with_images(
        &[("s", &format!("<img src=\"tones.png\"/>{long_tail}"))],
        &[("tones.png", &common::four_tone_png(200, 120))],
    ));
    assert_eq!(emu.gray_refreshes(), 1, "the image page paid one gray pass");

    // Forward to a text-only page: no further gray refresh, and the first
    // refresh after gray is the residue-clearing Half scrub.
    emu.press(Button::Down);
    assert!(
        emu.scene()
            .iter()
            .all(|e| !matches!(e, Element::Image { .. })),
        "page 1 is text-only"
    );
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    assert_eq!(emu.gray_refreshes(), 1, "text pages stay BW");

    // Back to the image page: the gray pass fires again.
    emu.press(Button::Up);
    assert_eq!(emu.gray_refreshes(), 2);
}

#[test]
fn a_black_and_white_image_never_fires_the_gray_pass() {
    let emu = open_book(&common::epub_bytes_with_images(
        &[("s", "<img src=\"checker.png\"/><p>Text below.</p>")],
        &[("checker.png", &common::bw_png(64, 64))],
    ));
    let (.., has_data) = image_box(&emu);
    assert!(has_data);
    assert_eq!(
        emu.gray_refreshes(),
        0,
        "a pure-BW picture must not pay the gray refresh"
    );
    assert!(emu.ink_coverage() > 0.0, "the checker inked the page");
}

#[test]
fn a_missing_image_is_skipped_and_the_text_still_reads() {
    let emu = open_book(&common::epub_bytes_with_images(
        &[("s", "<p>before</p><img src=\"gone.png\"/><p>after</p>")],
        &[],
    ));
    let scene = emu.scene();
    assert!(
        scene.iter().all(|e| !matches!(e, Element::Image { .. })),
        "an unresolvable image leaves no element behind"
    );
    let texts: Vec<&str> = scene
        .iter()
        .filter_map(|e| match e {
            Element::Text { text, .. } => Some(text.as_ref()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|t| t.contains("before")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("after")), "{texts:?}");
    assert_eq!(emu.gray_refreshes(), 0);
}

#[test]
fn a_pages_picture_fills_in_when_its_background_decode_finishes() {
    // A large image's pixel decode now runs as bounded background slices and
    // outlives the open: the page shows a correctly-sized placeholder first,
    // then repaints to the real picture once the pixels land — without any
    // page turn.
    let store = MemoryStorage::new();
    store.seed(
        "/pictures.epub",
        &common::epub_bytes_with_images(
            &[(
                "s",
                "<img src=\"chart.png\"/><p>Caption below the chart.</p>",
            )],
            &[("chart.png", &common::noise_png(1200, 1600))],
        ),
    );
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    let (.., has_data) = image_box(&emu);
    assert!(
        !has_data,
        "right after open the pixels are still decoding: placeholder"
    );
    emu.run_background_to_idle();
    let (.., has_data) = image_box(&emu);
    assert!(has_data, "the finished decode filled the picture in");
    assert!(
        emu.gray_refreshes() >= 1,
        "the repaint presented the noise chart's gray tones"
    );
}

#[test]
fn a_wide_image_lays_out_scaled_to_the_content_width() {
    // Wider than the stored cap (the content width): stored pre-scaled, and
    // laid out at exactly the content width.
    let emu = open_book(&common::epub_bytes_with_images(
        &[("s", "<img src=\"wide.png\"/><p>caption</p>")],
        &[("wide.png", &common::four_tone_png(1200, 300))],
    ));
    let (_, _, w, h, has_data) = image_box(&emu);
    assert!(has_data);
    let (screen_w, _) = emu.screen_size();
    assert!(w <= screen_w, "fits the screen");
    assert!(w > screen_w / 2, "fills the content width");
    // Aspect preserved through decode-time scaling (1200x300 = 4:1).
    assert_eq!(h, w / 4, "aspect kept: {w}x{h}");
}
