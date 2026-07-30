//! Reader image flow: an EPUB with pictures driven through the real `App` —
//! the decode → dither → `.fim` → preload → 4-level blit pipeline asserted on
//! the emulated glass, plus the grayscale-refresh economics around it (issue
//! #32: only image pages pay the gray pass; text pages keep the BW cadence).

mod common;

use ferris_core::render::Element;
use ferris_core::settings::{ImageTones, Settings};
use ferris_core::state_paths::SETTINGS_PATH;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage, DARK_GRAY, LIGHT_GRAY};
use ferris_hal::{Button, RefreshMode};

/// [`open_book`], with the image-tones setting persisted before boot.
fn open_book_with_tones(bytes: &[u8], tones: ImageTones) -> Emulator {
    let store = MemoryStorage::new();
    store.seed("/pictures.epub", bytes);
    let settings = Settings {
        image_tones: tones,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Home -> Library
    emu.press(Button::Confirm); // the book -> reader
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    emu
}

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
            } => Some((*x, *y, *w, *h, !data.is_missing())),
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
fn progressive_jpeg_adam7_png_and_animated_gif_reach_the_glass() {
    use ferris_core::render::ImageData;

    let fixtures: &[(&str, &[u8])] = &[
        (
            "progressive.jpg",
            include_bytes!("../../../testdata/images/gradient-progressive-96x64.jpg"),
        ),
        (
            "adam7.png",
            include_bytes!("../../../testdata/images/four-tone-adam7-96x64.png"),
        ),
        (
            "animated.gif",
            include_bytes!("../../../testdata/images/four-tone-first-frame-96x64.gif"),
        ),
    ];
    for &(name, bytes) in fixtures {
        let emu = open_book(&common::epub_bytes_with_images(
            &[(
                "s",
                &format!("<img src=\"{name}\" alt=\"fixture\"/><p>after</p>"),
            )],
            &[(name, bytes)],
        ));
        let scene = emu.scene();
        let (x, y, w, h, data) = scene
            .iter()
            .find_map(|element| match element {
                Element::Image {
                    x, y, w, h, data, ..
                } => Some((*x, *y, *w, *h, *data)),
                _ => None,
            })
            .expect("fixture image");
        assert_eq!((w, h), (96, 64), "{name}");
        assert!(
            matches!(data, ImageData::Resident(_) | ImageData::Banded(_)),
            "{name}: {data:?}"
        );
        assert!(data.has_gray(), "{name} keeps grayscale");
        if name != "progressive.jpg" {
            let px = (x + w as i32 / 2) as u32;
            let band = |n: i32| (y + (h as i32 * (n * 2 + 1)) / 8) as u32;
            assert_eq!(emu.gray_pixel(px, band(0)), 0, "{name}: first band");
            assert_eq!(
                emu.gray_pixel(px, band(3)),
                255,
                "{name}: first frame's last band"
            );
        }
    }
}

#[test]
fn a_base64_data_uri_figure_reaches_the_glass() {
    // #55: an image embedded as a `data:` URI has no archive entry at all —
    // its payload streams out of the markup into the cache and must reach
    // the glass exactly like a path-referenced figure.
    let uri = format!(
        "data:image/png;base64,{}",
        common::base64(&common::four_tone_png(200, 120))
    );
    let emu = open_book(&common::epub_bytes(&[(
        "s",
        &format!("<img src=\"{uri}\"/><p>Prose after the picture.</p>"),
    )]));
    let (x, y, w, h, has_data) = image_box(&emu);
    assert!(has_data, "the reader preloaded the page's pixels");
    assert_eq!((w, h), (200, 120), "narrower than the content width: 1:1");

    // The four bands landed on the glass — real pixels, not a placeholder.
    let probe_x = (x + w as i32 / 2) as u32;
    let band_y = |band: u32| (y + (h as i32 * (band as i32 * 2 + 1)) / 8) as u32;
    assert_eq!(emu.gray_pixel(probe_x, band_y(0)), 0, "black band");
    assert_eq!(emu.gray_pixel(probe_x, band_y(1)), DARK_GRAY, "dark band");
    assert_eq!(emu.gray_pixel(probe_x, band_y(2)), LIGHT_GRAY, "light band");
    assert_eq!(emu.gray_pixel(probe_x, band_y(3)), 255, "white band");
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
fn bw_all_collapses_a_four_tone_figure_into_a_single_pass() {
    let emu = open_book_with_tones(
        &common::epub_bytes_with_images(
            &[(
                "s",
                "<img src=\"tones.png\"/><p>Prose after the picture.</p>",
            )],
            &[("tones.png", &common::four_tone_png(200, 120))],
        ),
        ImageTones::BwAll,
    );
    let (x, y, w, h, has_data) = image_box(&emu);
    assert!(has_data);
    assert_eq!(
        emu.gray_refreshes(),
        0,
        "a collapsed figure never fires the gray pass"
    );
    // Each tone band snaps to its nearer extreme.
    let probe_x = (x + w as i32 / 2) as u32;
    let band_y = |band: u32| (y + (h as i32 * (band as i32 * 2 + 1)) / 8) as u32;
    assert_eq!(emu.gray_pixel(probe_x, band_y(0)), 0, "black stays black");
    assert_eq!(emu.gray_pixel(probe_x, band_y(1)), 0, "dark gray -> black");
    assert_eq!(
        emu.gray_pixel(probe_x, band_y(2)),
        255,
        "light gray -> white"
    );
    assert_eq!(emu.gray_pixel(probe_x, band_y(3)), 255, "white stays white");
}

#[test]
fn bw_small_collapses_inline_size_images_but_keeps_figure_tones() {
    // Page 0: an equation-sized four-tone image; later page: a real figure.
    let long_tail: String = (0..40).map(|i| format!("<p>Paragraph {i}.</p>")).collect();
    let mut emu = open_book_with_tones(
        &common::epub_bytes_with_images(
            &[
                ("s0", &format!("<img src=\"eq.png\"/>{long_tail}")),
                (
                    "s1",
                    "<img src=\"fig.png\"/><p>The figure keeps its tones.</p>",
                ),
            ],
            &[
                ("eq.png", &common::four_tone_png(44, 28)),
                ("fig.png", &common::four_tone_png(200, 120)),
            ],
        ),
        ImageTones::BwSmall,
    );
    let (.., has_data) = image_box(&emu);
    assert!(has_data);
    assert_eq!(
        emu.gray_refreshes(),
        0,
        "the equation-sized image collapsed to BW - no gray pass"
    );
    // Page forward to the figure: it keeps the four tones and pays the pass.
    for _ in 0..30 {
        emu.press(Button::Down);
        if emu
            .scene()
            .iter()
            .any(|e| matches!(e, Element::Image { .. }))
        {
            break;
        }
    }
    let (.., figure_loaded) = image_box(&emu);
    assert!(figure_loaded, "walked forward to the figure page");
    assert!(
        emu.gray_refreshes() >= 1,
        "a real figure still renders in four tones"
    );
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
fn failed_images_show_bounded_alt_without_interrupting_prose() {
    use ferris_core::render::ImageData;

    fn assert_fallback(name: &str, bytes: Option<&[u8]>) {
        let images: Vec<(&str, &[u8])> = bytes.into_iter().map(|bytes| (name, bytes)).collect();
        let emu = open_book(&common::epub_bytes_with_images(
            &[(
                "s",
                &format!("<p>before</p><img src=\"{name}\" alt=\"Map &amp; legend\"/><p>after</p>"),
            )],
            &images,
        ));
        let scene = emu.scene();
        let (x, y, w, h, alt) = scene
            .iter()
            .find_map(|element| match element {
                Element::Image {
                    x,
                    y,
                    w,
                    h,
                    data: ImageData::Alt(alt),
                    ..
                } => Some((*x, *y, *w, *h, *alt)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{name}: alt image"));
        assert_eq!(alt, "Map & legend", "{name}");
        assert!(
            w <= 480 && h > 0 && h <= 1600,
            "{name}: bounded box {w}x{h}"
        );
        let interior_ink = ((y + 2)..(y + h as i32 - 2))
            .any(|py| ((x + 2)..(x + w as i32 - 2)).any(|px| emu.pixel(px as u32, py as u32)));
        assert!(interior_ink, "{name}: alt text is inked inside the box");
        let prose = scene_texts(&emu).join(" ");
        assert!(
            prose.contains("before") && prose.contains("after"),
            "{name}: {prose:?}"
        );
    }

    let png = common::four_tone_png(96, 64);
    let corrupt = &png[..png.len() / 2];
    let mut over_budget = png.clone();
    over_budget[16..20].copy_from_slice(&2049u32.to_be_bytes());
    assert_fallback("missing.png", None);
    assert_fallback("unsupported.webp", Some(b"RIFF....WEBP"));
    assert_fallback("corrupt.png", Some(corrupt));
    assert_fallback("over-budget.png", Some(&over_budget));
}

#[test]
fn contents_finishes_the_visible_picture_before_pausing_decode() {
    // A large image's pixel decode now runs as bounded background slices and
    // outlives the open: the page shows a correctly-sized placeholder first,
    // then repaints to the real picture once the pixels land — without any
    // page turn.
    let store = MemoryStorage::new();
    store.seed(
        "/pictures.epub",
        &common::epub_bytes_with_toc_and_images(
            &[
                (
                    "Chart",
                    "<img src=\"chart.png\"/><p>Caption below the chart.</p>",
                ),
                (
                    "Later",
                    "<p>Enough later prose to leave decoding active after the chart.</p>",
                ),
            ],
            &[("chart.png", &common::noise_png(1200, 1600))],
        ),
    );
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    // The open decodes nothing (#48): the first slices reveal the page's text
    // and its correctly-sized records — with the chart's pixels still pending.
    common::settle_open(&mut emu);
    let (.., has_data) = image_box(&emu);
    assert!(
        !has_data,
        "right after the open settles the pixels are still decoding: placeholder"
    );

    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    while !image_box(&emu).4 {
        assert!(emu.scene().iter().any(
            |element| matches!(element, Element::Text { text, .. } if text == "Loading contents")
        ));
        assert!(emu.step_background(), "visible image decode must progress");
    }
    emu.run_background_to_idle();
    let (.., has_data) = image_box(&emu);
    assert!(has_data, "Contents keeps the finished picture visible");
    assert!(!emu.has_background_work(), "the loaded sheet pauses decode");

    emu.press(Button::Back);
    assert!(emu.has_background_work(), "closing Contents resumes decode");
    emu.run_background_to_idle();
    assert!(image_box(&emu).4, "the resumed page keeps its picture");
    assert!(
        emu.gray_refreshes() >= 1,
        "the repaint presented the noise chart's gray tones"
    );
}

/// The visible text lines of the current page, in order.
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
fn a_mid_paragraph_image_flows_inline_without_splitting_the_prose() {
    // The equation sits mid-sentence: the whole pipeline (decode → inline table
    // → paginate → render) must keep the prose one continuous paragraph with the
    // picture flowing in it, not split it into blocks around a block-level image.
    let emu = open_book(&common::epub_bytes_with_images(
        &[(
            "s",
            "<p>The value <img src=\"eq.png\"/> is well within the bound and the \
             argument continues past it to the end of the paragraph.</p>",
        )],
        &[("eq.png", &common::four_tone_png(44, 28))],
    ));
    // The equation is on the glass as an image with real pixels.
    let (_, _, w, h, has_data) = image_box(&emu);
    assert!(has_data, "the reader preloaded the equation pixels");
    assert_eq!(
        (w, h),
        (44, 28),
        "inline-sized, kept 1:1 under content width"
    );
    // The prose flows continuously across the image: both the text before the
    // equation and the text after it are on the page, in order.
    let joined = scene_texts(&emu).join(" ");
    let value = joined.find("The value").expect("prose before the equation");
    let after = joined
        .find("is well within")
        .expect("prose after the equation");
    assert!(
        value < after,
        "the paragraph reads in order around the image"
    );
    assert!(
        joined.contains("end of the paragraph"),
        "the whole paragraph fits one continuous block: {joined:?}"
    );
}

#[test]
fn a_small_inline_image_shares_its_text_line() {
    // The equation is line-sized: it must flow *within* a text line, so prose
    // sits both to its left and to its right on the same row — not on its own
    // row. Verified against the laid-out element geometry.
    let emu = open_book(&common::epub_bytes_with_images(
        &[(
            "s",
            "<p>Before <img src=\"eq.png\"/> after the equation the sentence keeps \
             running on for a good while.</p>",
        )],
        &[("eq.png", &common::four_tone_png(40, 26))],
    ));
    let (ix, iy, iw, ih, has_data) = image_box(&emu);
    assert!(has_data);
    let mid_y = iy + ih as i32 / 2;
    // A text element sits to the right of the image, on the image's own row
    // (its baseline within a line-height of the image's centre).
    let right_of_image = emu.scene().iter().any(|e| match e {
        Element::Text { x, y, .. } => *x >= ix + iw as i32 && (*y - mid_y).abs() < 40,
        _ => false,
    });
    assert!(
        right_of_image,
        "text must continue to the right of the inline image on its row"
    );
}

#[test]
fn an_inline_gray_image_still_pays_the_gray_pass() {
    // The gray-refresh economics must follow the picture, not the block kind: an
    // inline gray equation flags its page for the gray pass just like a figure.
    let emu = open_book(&common::epub_bytes_with_images(
        &[(
            "s",
            "<p>text <img src=\"eq.png\"/> and more prose after the equation.</p>",
        )],
        &[("eq.png", &common::four_tone_png(40, 26))],
    ));
    let (.., has_data) = image_box(&emu);
    assert!(has_data);
    assert!(
        emu.gray_refreshes() >= 1,
        "an inline gray equation flags its page for the gray refresh"
    );
}

#[test]
fn an_inline_image_does_not_erase_its_neighbouring_text() {
    // draw_image overprints its whole box (white included); the line height and
    // box geometry must keep that box off the surrounding glyphs. With the image
    // early on a long line, the black text pixels to its right must survive.
    let emu = open_book(&common::epub_bytes_with_images(
        &[(
            "s",
            "<p>x<img src=\"eq.png\"/>iiiiiiiiiiiiiiiiiiiiiiiiiiiiii</p>",
        )],
        &[("eq.png", &common::four_tone_png(40, 26))],
    ));
    let (ix, _, iw, _, _) = image_box(&emu);
    let (screen_w, screen_h) = emu.screen_size();
    // Some black ink exists to the right of the image (the run of 'i's was not
    // knocked out by the image box overprinting white).
    let right_edge = (ix + iw as i32).max(0) as u32;
    let mut black_to_right = false;
    for y in 0..screen_h {
        for x in (right_edge + 2)..screen_w {
            if emu.gray_pixel(x, y) == 0 {
                black_to_right = true;
            }
        }
    }
    assert!(
        black_to_right,
        "text to the right of the inline image must not be erased"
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

#[test]
fn a_full_page_image_over_the_resident_budget_renders_banded_from_disk() {
    use ferris_core::render::ImageData;

    // 480x1600 (the MAX_TARGET_HEIGHT ceiling) at the X3's content width
    // decodes 1:1 into a 192 KB .fim — past the 128 KB resident budget and
    // bigger than the device's whole free heap, the acceptance case #57
    // names as "today impossible". The reader must fall back to a banded
    // entry drawn straight from the file, not a placeholder box.
    let emu = open_book(&common::epub_bytes_with_images(
        &[("s", "<img src=\"big.png\"/><p>Prose after the picture.</p>")],
        &[("big.png", &common::noise_png(480, 1600))],
    ));
    let scene = emu.scene();
    let image = scene
        .iter()
        .find_map(|e| match e {
            Element::Image {
                x, y, w, h, data, ..
            } => Some((*x, *y, *w, *h, *data)),
            _ => None,
        })
        .expect("the image is on the first page");
    let (x, y, w, h, data) = image;
    assert_eq!((w, h), (480, 1600), "stored 1:1 at the content width");
    assert!(
        matches!(data, ImageData::Banded(_)),
        "over-budget pixels must ride banded, got {data:?}"
    );

    // Real pixels on the glass, not the white-bodied placeholder: noise inks
    // roughly 3 in 4 pixels in the BW base (levels 0-2 paint black). Probe
    // the visible interior of the box.
    let mut black = 0u32;
    let mut probed = 0u32;
    for py in (y + 2)..(y + 300) {
        for px in (x + 2)..(x + w as i32 - 2) {
            probed += 1;
            black += u32::from(emu.pixel(px as u32, py as u32));
        }
    }
    assert!(
        black > probed / 2,
        "banded interior barely inked ({black}/{probed}) — placeholder?"
    );

    // And the grayscale planes rendered from the same band reads: both gray
    // tones appear in the composed frame.
    let mut dark = false;
    let mut light = false;
    for py in (y + 2)..(y + 300) {
        for px in (x + 2)..(x + w as i32 - 2) {
            match emu.gray_pixel(px as u32, py as u32) {
                DARK_GRAY => dark = true,
                LIGHT_GRAY => light = true,
                _ => {}
            }
        }
    }
    assert!(
        dark && light,
        "noise must show both gray tones (banded gray planes)"
    );
    assert!(
        emu.gray_refreshes() >= 1,
        "the gray pass presented the page"
    );
}

#[test]
fn a_banded_page_survives_page_turns_and_redraws_from_disk() {
    use ferris_core::render::ImageData;

    let long_tail: String = (0..40).map(|i| format!("<p>Paragraph {i}.</p>")).collect();
    let mut emu = open_book(&common::epub_bytes_with_images(
        &[("s", &format!("<img src=\"big.png\"/>{long_tail}"))],
        &[("big.png", &common::noise_png(480, 1200))],
    ));

    // Away to a text page and back: the banded entry must redraw the picture
    // (the pixels live on storage, so nothing to "lose" to eviction).
    emu.press(Button::Down);
    assert!(
        emu.scene()
            .iter()
            .all(|e| !matches!(e, Element::Image { .. })),
        "next page is text-only"
    );
    emu.press(Button::Up);
    let scene = emu.scene();
    let (x, y, data) = scene
        .iter()
        .find_map(|e| match e {
            Element::Image { x, y, data, .. } => Some((*x, *y, *data)),
            _ => None,
        })
        .expect("the image page again");
    assert!(matches!(data, ImageData::Banded(_)));
    let mut black = 0u32;
    for py in (y + 2)..(y + 100) {
        for px in (x + 2)..(x + 200) {
            black += u32::from(emu.pixel(px as u32, py as u32));
        }
    }
    assert!(
        black > 98 * 198 / 2,
        "the picture redrew after the return turn"
    );
}
