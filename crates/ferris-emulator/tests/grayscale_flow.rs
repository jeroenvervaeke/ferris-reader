//! Grayscale pipeline flow tests: the gray test card driven through the real
//! `App`, asserting the 4-level composition on the emulated glass, the panel
//! sequence economics (one gray refresh per present, zero scrub reverts), and
//! the residue policy (the next refresh after gray is the Half scrub).

use std::path::PathBuf;

use ferris_core::render::{Element, Ink};
use ferris_emulator::{DeviceProfile, Emulator, DARK_GRAY, LIGHT_GRAY};
use ferris_hal::{Button, RefreshMode};

fn snapshot(emu: &Emulator, name: &str) {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("ui-snapshots")
        .join(format!("{name}.png"));
    emu.save_png(&path).expect("write snapshot png");
}

fn card(profile: DeviceProfile) -> Emulator {
    let mut emu = Emulator::new(profile);
    emu.finish_boot();
    emu.open_gray_card();
    assert_eq!(emu.activity(), "graycard");
    emu
}

/// A probe point inside each tone band, found from the laid-out scene: the
/// four full-band `Fill`s in scene order (white, light, dark, black). Probed
/// at an eighth of the width in — vertically centered but clear of the
/// centered label glyphs.
fn band_centers(emu: &Emulator) -> Vec<(u32, u32, Ink)> {
    emu.scene()
        .iter()
        .filter_map(|e| match e {
            Element::Fill { x, y, w, h, color } if *h > 50 => Some((
                (*x + *w as i32 / 8) as u32,
                (*y + *h as i32 / 2) as u32,
                *color,
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn gray_card_shows_all_four_tones_on_glass() {
    let emu = card(DeviceProfile::x3());
    let bands = band_centers(&emu);
    assert_eq!(bands.len(), 4, "four tone bands laid out");
    for (x, y, ink) in bands {
        let expected = match ink {
            Ink::White => 255,
            Ink::LightGray => LIGHT_GRAY,
            Ink::DarkGray => DARK_GRAY,
            Ink::Black => 0,
        };
        assert_eq!(
            emu.gray_pixel(x, y),
            expected,
            "band {ink:?} tone at ({x},{y})"
        );
    }
    snapshot(&emu, "x3-gray-card");
}

#[test]
fn gray_present_fires_one_gray_refresh_and_no_revert() {
    let emu = card(DeviceProfile::x3());
    assert_eq!(emu.gray_refreshes(), 1, "one gray refresh for the card");
    assert_eq!(
        emu.gray_reverts(),
        0,
        "the sequence rebases; a revert would be an extra flash on hardware"
    );
}

#[test]
fn gray_card_base_frame_paints_grays_black() {
    // What `shot` (and the BW framebuffer) reports for a gray band is black:
    // the base state the gray drive lifts from. The 4-level tone lives only
    // on the glass (the composed gray frame).
    let emu = card(DeviceProfile::x3());
    let bands = band_centers(&emu);
    for (x, y, ink) in bands {
        if ink.is_gray() {
            assert!(emu.pixel(x, y), "gray band {ink:?} is black in the BW base");
        }
    }
}

#[test]
fn leaving_the_card_scrubs_with_half_and_clears_the_overlay() {
    let mut emu = card(DeviceProfile::x3());
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Half),
        "the first refresh after gray is the residue-clearing scrub"
    );
    assert_eq!(emu.gray_reverts(), 0, "rebase means no scrub revert");
    let (w, h) = emu.screen_size();
    let mut grays = 0u32;
    for y in 0..h {
        for x in 0..w {
            let tone = emu.gray_pixel(x, y);
            if tone != 0 && tone != 255 {
                grays += 1;
            }
        }
    }
    assert_eq!(grays, 0, "no gray overlay survives the next BW frame");
}

#[test]
fn plain_screens_never_fire_the_gray_path() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Up);
    assert_eq!(emu.gray_refreshes(), 0, "no gray ink, no gray refresh");
}

#[test]
fn repeated_gray_command_does_not_stack_cards() {
    let mut emu = card(DeviceProfile::x3());
    emu.open_gray_card();
    emu.press(Button::Back);
    assert_eq!(
        emu.activity(),
        "home",
        "a second `gray` on the open card must not push a second copy"
    );
}

#[test]
fn gray_card_works_on_the_x4_profile_too() {
    let profile = DeviceProfile::x4();
    let mut emu = Emulator::new(profile);
    emu.finish_boot();
    let before = emu.display_busy_ms();
    emu.open_gray_card();
    assert_eq!(emu.gray_refreshes(), 1);
    assert_eq!(
        emu.display_busy_ms() - before,
        profile.timings.fast_ms + 61,
        "X4 gray nudge is calibrated from five on-device BUSY samples"
    );
    snapshot(&emu, "x4-gray-card");
}
