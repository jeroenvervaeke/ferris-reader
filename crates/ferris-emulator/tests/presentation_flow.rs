//! Presentation-cadence flows: the emulator driven through the firmware's
//! presentation policy with virtual time ([`PacedEmulator`]), so
//! render-timing behaviour — debounce coalescing, route changes presenting
//! immediately, background decode never starving repaints, standby/power
//! transitions bypassing the debounce — reproduces on host instead of only
//! on hardware.
//!
//! Assertions are on presented frames (panel pushes and their pixels), not
//! app state: the whole point of pacing is that the two diverge inside the
//! debounce window.

use ferris_core::present::RENDER_DEBOUNCE_MS;
use ferris_core::render::Element;
use ferris_core::settings::InactivityTimeout;
use ferris_core::state_paths::{PROGRESS_PATH, SETTINGS_PATH};
use ferris_core::Settings;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage, PacedEmulator};
use ferris_hal::{Button, RefreshMode};

mod common;
use common::epub_bytes;

const AUTO_SLEEP_MS: u64 = 5 * 60 * 1_000;

/// A .txt long enough to page through (mirrors reader_flow's fixture).
fn multi_page_book() -> String {
    let paragraph = "The lantern swayed against the low grey sky as the road wound down toward \
        the harbour, past shuttered houses and the long line of empty market stalls, while the \
        wind carried the smell of salt and coal smoke over the rooftops and the last of the \
        daylight slipped quietly away behind the hills. ";
    (0..40)
        .map(|i| format!("Chapter {i}. {paragraph}\n\n"))
        .collect()
}

/// Boot a paced emulator on `store` and open the single book at the library
/// root. Non-Reader routes and already-ready books present immediately; a cold
/// EPUB may leave the Library frame up while its first page is prepared.
fn open_book_paced(store: MemoryStorage) -> PacedEmulator {
    let emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
    let mut paced = PacedEmulator::new(emu);
    paced.finish_boot();
    let frames = paced.frames().len();
    paced.press(Button::Confirm); // Home -> Library
    assert_eq!(paced.activity(), "library");
    assert_eq!(
        paced.frames().len(),
        frames + 1,
        "non-Reader navigation must present immediately"
    );
    let frames = paced.frames().len();
    paced.press(Button::Confirm); // the one book -> reader
    assert_eq!(paced.activity(), "reader");
    if !paced.has_background_work() {
        assert_eq!(
            paced.frames().len(),
            frames + 1,
            "an already-ready Reader navigation must present immediately"
        );
    }
    paced
}

fn enable_auto_sleep(store: &MemoryStorage) {
    store.seed(
        SETTINGS_PATH,
        &Settings {
            inactivity_timeout: InactivityTimeout::Minutes5,
            ..Settings::default()
        }
        .encode(),
    );
}

#[test]
fn a_press_burst_coalesces_into_one_frame_after_the_debounce() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut paced = open_book_paced(store.clone());

    let page0 = paced.gray_frame().pixels;
    let frames = paced.frames().len();

    // Three page turns 50ms apart: state advances, the glass must not — the
    // debounce holds the frame while input is still moving.
    for _ in 0..3 {
        paced.press(Button::Down);
        paced.advance_ms(50);
    }
    assert_eq!(
        paced.frames().len(),
        frames,
        "no frame may present while the burst is inside the debounce window"
    );
    assert_eq!(
        paced.gray_frame().pixels,
        page0,
        "the glass still shows the pre-burst page (the dirty window)"
    );

    // Input goes quiet: the deadline fires and exactly one frame lands.
    paced.advance_ms(RENDER_DEBOUNCE_MS);
    assert_eq!(
        paced.frames().len(),
        frames + 1,
        "a settled burst presents exactly once"
    );

    // Parity: the coalesced frame is pixel-identical to the same presses on
    // the present-after-every-event emulator (page 3).
    let mut plain = {
        let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
        emu.finish_boot();
        emu.press(Button::Confirm);
        emu.press(Button::Confirm);
        emu
    };
    for _ in 0..3 {
        plain.press(Button::Down);
    }
    assert_eq!(
        paced.gray_frame().pixels,
        plain.gray_frame().pixels,
        "the coalesced frame must land on the same final page"
    );
}

#[test]
fn a_lone_press_presents_after_one_debounce_interval() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut paced = open_book_paced(store);

    let frames = paced.frames().len();
    paced.press(Button::Down);
    paced.advance_ms(RENDER_DEBOUNCE_MS - 1);
    assert_eq!(paced.frames().len(), frames, "one tick early: still held");
    paced.advance_ms(1);
    assert_eq!(
        paced.frames().len(),
        frames + 1,
        "deadline reached: present"
    );
}

#[test]
fn a_short_cold_epub_skips_the_progress_frame() {
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &epub_bytes(&[("chapter", "<h1>Chapter One</h1><p>Ready.</p>")]),
    );
    let ready_frame = {
        let mut plain = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.fork()));
        plain.finish_boot();
        plain.press(Button::Confirm);
        plain.press(Button::Confirm);
        plain.run_background_to_idle();
        assert!(
            plain
                .scene()
                .iter()
                .any(|element| matches!(element, Element::Text { text, .. } if text == "Ready.")),
            "reference render must contain the readable page"
        );
        plain
            .frames()
            .last()
            .expect("reference reader frame")
            .bits
            .clone()
    };
    let mut paced = open_book_paced(store);
    let frames = paced.frames().len();

    assert!(paced.has_background_work());
    while paced.has_background_work() {
        paced.step_background();
        paced.advance_ms(1);
        assert!(
            paced.now_ms() < RENDER_DEBOUNCE_MS,
            "short fixture did not become ready inside the grace period"
        );
    }
    assert_eq!(paced.frames().len(), frames + 1);
    assert_eq!(
        paced.frames().last().expect("reader frame").bits,
        ready_frame,
        "the transient progress scene must not reach the panel"
    );
    assert_eq!(
        paced.last_refresh(),
        Some(RefreshMode::Full),
        "the first settled page keeps its ghost-clearing refresh"
    );
    paced.advance_ms(RENDER_DEBOUNCE_MS - paced.now_ms());
    assert_eq!(
        paced.frames().len(),
        frames + 1,
        "the obsolete cold-open deadline must not repaint"
    );
}

#[test]
fn background_decode_presents_progress_instead_of_starving_repaints() {
    // Regression (found on hardware, fixed in PR #25): back-to-back decode
    // slices re-armed the debounce every iteration, so no repaint landed
    // until the whole book had decoded — the "Restoring your place — N%"
    // progress never painted and the device read as frozen. The policy must
    // present one debounce interval after the first background repaint
    // request, while slices keep running.
    //
    // A fresh book decodes *silently* by design (no repaints), so the
    // repro needs the resume path: a deep saved reading position and no
    // cache, which parks the reader on the progress banner while the decode
    // races to reach the saved place.
    let long = "A sentence of chapter prose to give the decoder real work. ".repeat(40);
    let sections: Vec<(String, String)> = (0..12)
        .map(|i| {
            (
                format!("Ch{i}"),
                format!("<h1>Chapter {i}</h1><p>{long}</p>"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = sections
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    let epub = epub_bytes(&refs);

    // Session 1 (plain emulator): read deep into the book and leave, so a
    // position well past the first section is persisted.
    let session1 = MemoryStorage::new();
    session1.seed("/book.epub", &epub);
    let mut emu = {
        let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(session1.clone()));
        emu.finish_boot();
        emu.press(Button::Confirm);
        emu.press(Button::Confirm);
        emu
    };
    emu.run_background_to_idle();
    for _ in 0..20 {
        emu.press(Button::Down);
    }
    emu.press(Button::Back); // persists the reading position
    let progress = session1
        .file(PROGRESS_PATH)
        .expect("session 1 must persist a reading position");

    // Session 2 (paced): same book and position, but no cache — opening
    // must re-decode toward the saved place, repainting progress per section.
    let store = MemoryStorage::new();
    store.seed("/book.epub", &epub);
    store.seed(PROGRESS_PATH, &progress);
    let restoring_frame = {
        let mut plain = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.fork()));
        plain.finish_boot();
        plain.press(Button::Confirm);
        plain.press(Button::Confirm);
        let texts: Vec<_> = plain
            .scene()
            .iter()
            .filter_map(|element| match element {
                Element::Text { text, .. } => Some(text.to_string()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|text| text.contains("Restoring")),
            "reference render must contain restore progress: {texts:?}"
        );
        plain
            .frames()
            .last()
            .expect("reference restore frame")
            .bits
            .clone()
    };
    let mut paced = open_book_paced(store);
    assert!(
        paced.has_background_work(),
        "an uncached open must leave the decode running in the background"
    );
    paced.step_background(); // the firmware worker runs before the deadline

    let frames_at_open = paced.frames().len();
    paced.advance_ms(RENDER_DEBOUNCE_MS - 1);
    assert_eq!(
        paced.frames().len(),
        frames_at_open,
        "the cold-open grace period holds the Library frame"
    );
    paced.advance_ms(1);
    assert!(
        paced.has_background_work(),
        "the deep restore is still cold"
    );
    assert_eq!(paced.frames().len(), frames_at_open + 1);
    assert_eq!(paced.last_refresh(), Some(RefreshMode::Fast));
    assert_eq!(
        paced.frames().last().expect("restore frame").bits,
        restoring_frame,
        "the recorded panel frame must match an independent restore-progress render"
    );

    let frames_at_progress = paced.frames().len();
    let mut presented_mid_decode = false;
    // Pump slices at 50ms each, the back-to-back cadence that starved the
    // repaint on device.
    while paced.step_background() {
        paced.advance_ms(50);
        if paced.frames().len() > frames_at_progress {
            presented_mid_decode = true;
            break;
        }
        assert!(
            paced.now_ms() < 10 * RENDER_DEBOUNCE_MS,
            "no frame presented after many debounce intervals: repaints are starving"
        );
    }
    assert!(
        presented_mid_decode,
        "a repaint must land while the decode is still running (fixture too small?)"
    );
}

#[test]
fn standby_and_power_transitions_bypass_the_debounce() {
    let mut paced = PacedEmulator::new(Emulator::new(DeviceProfile::x4()));
    paced.finish_boot();

    let frames = paced.frames().len();
    paced.press(Button::Power);
    assert!(paced.is_standby());
    assert!(!paced.is_sleeping());
    assert_eq!(
        paced.frames().len(),
        frames + 1,
        "button-lock banner must present immediately, not after the debounce"
    );
    assert_eq!(paced.panel_sleeps(), 0, "locking leaves the panel awake");

    paced.press(Button::Power);
    assert!(!paced.is_standby());
    assert_eq!(paced.frames().len(), frames + 2);

    paced.long_press(Button::Power);
    assert!(paced.is_sleeping());
    assert_eq!(
        paced.frames().len(),
        frames + 3,
        "power-off standby must present immediately"
    );
    assert_eq!(paced.panel_sleeps(), 1);

    paced.press(Button::Power);
    assert!(!paced.is_sleeping());
    assert_eq!(
        paced.frames().len(),
        frames + 4,
        "the wake repaint must present immediately on the woken panel"
    );
}

#[test]
fn real_input_resets_the_inactivity_deadline() {
    let store = MemoryStorage::new();
    enable_auto_sleep(&store);
    let mut paced =
        PacedEmulator::new(Emulator::with_storage(DeviceProfile::x4(), Box::new(store)));
    paced.finish_boot();

    paced.advance_ms(AUTO_SLEEP_MS - 1);
    assert!(!paced.is_sleeping());
    paced.press(Button::Down);
    paced.advance_ms(AUTO_SLEEP_MS - 1);
    assert!(!paced.is_sleeping(), "the Down press reset the deadline");
    paced.advance_ms(1);
    assert!(paced.is_sleeping());
}

#[test]
fn inactivity_sleep_saves_reader_place_and_power_wakes_the_same_screen() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    enable_auto_sleep(&store);
    let mut paced = open_book_paced(store.clone());
    paced.press(Button::Down);
    assert!(
        store.file(PROGRESS_PATH).is_none(),
        "page turn alone is not yet durable"
    );

    paced.advance_ms(AUTO_SLEEP_MS);
    assert!(paced.is_standby());
    assert!(paced.is_sleeping());
    assert!(
        store.file(PROGRESS_PATH).is_some(),
        "automatic sleep uses the normal reader-save path"
    );

    paced.press(Button::Power);
    assert!(!paced.is_standby());
    assert_eq!(paced.activity(), "reader");
}

#[test]
fn background_decode_blocks_inactivity_sleep_until_it_finishes() {
    let store = MemoryStorage::new();
    let body = format!("<p>{}</p>", "Long decoding body. ".repeat(4_000));
    store.seed(
        "/book.epub",
        &epub_bytes(&[("cover", "<p>Cover.</p>"), ("body", &body)]),
    );
    enable_auto_sleep(&store);
    let mut paced = open_book_paced(store);
    assert!(paced.has_background_work());
    paced.step_background();
    assert!(
        paced.has_background_work(),
        "fixture must still be decoding"
    );

    paced.advance_ms(AUTO_SLEEP_MS);
    assert!(
        !paced.is_sleeping(),
        "automatic sleep must not interrupt queued decoding"
    );
    assert!(
        paced.has_background_work(),
        "ignored inactivity must leave decoding active"
    );
    let mut slices = 0;
    while paced.step_background() {
        slices += 1;
        assert!(slices < 10_000, "fixture decode did not finish");
    }
    paced.advance_ms(AUTO_SLEEP_MS);
    assert!(
        paced.is_sleeping(),
        "automatic sleep resumes once decoding is idle"
    );
}
