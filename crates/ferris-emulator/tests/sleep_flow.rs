//! Sleep/wake flow tests: a Power short-press toggles device sleep. Sleep
//! entry paints once — the button sheet is replaced by the full-width
//! wake badge over the untouched body — then the panel holds that
//! frame at zero power: input is swallowed, nothing else repaints, and the
//! wake press repaints with a Full flash on the freshly woken panel.

use std::path::PathBuf;

use ferris_core::render::Element;
use ferris_core::typography::text_width;
use ferris_core::Rotation;
use ferris_emulator::{DeviceProfile, Emulator};
use ferris_hal::{BatteryReading, Button, RefreshMode};

/// Booted-to-Home emulator, the state most tests start from.
fn on_home() -> Emulator {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    emu
}

fn snapshot(emu: &Emulator, name: &str) {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("ui-snapshots")
        .join(format!("{name}.png"));
    emu.save_png(&path).expect("write snapshot png");
}

/// The battery indicator is the only chrome showing a `%`-suffixed label.
fn has_battery_indicator(emu: &Emulator) -> bool {
    scene_has_text(emu, "%")
}

fn scene_has_text(emu: &Emulator, needle: &str) -> bool {
    emu.scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.contains(needle)))
}

/// The sleep badge: its wake hint plus the full-width filled bar.
fn has_sleep_badge(emu: &Emulator) -> bool {
    let (width, _) = emu.screen_size();
    scene_has_text(emu, "Power to wake")
        && emu
            .scene()
            .iter()
            .any(|e| matches!(e, Element::FillRounded { x: 0, w, .. } if *w == width))
}

#[test]
fn power_press_paints_the_sleep_badge_once() {
    let mut emu = on_home();
    let frames = emu.frames().len();
    emu.press(Button::Power);
    assert!(emu.is_sleeping());
    assert_eq!(
        emu.frames().len(),
        frames + 1,
        "sleep entry paints exactly once (the badge); the panel then holds that frame"
    );
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Fast),
        "only the sheet strip changes — no full flash to fall asleep"
    );
    assert!(has_sleep_badge(&emu), "the badge must be on the held frame");
    assert!(
        !scene_has_text(&emu, "Select"),
        "the button sheet is replaced by the badge, not overdrawn"
    );
    assert!(
        scene_has_text(&emu, "Library"),
        "the body stays on screen — a reader keeps their page"
    );
    snapshot(&emu, "x4-sleep-badge");
}

#[test]
fn wake_hint_fits_both_profiles_and_orientations() {
    for mut emu in [
        Emulator::new(DeviceProfile::x3()),
        Emulator::new(DeviceProfile::x4()),
    ] {
        emu.finish_boot();
        for rotation in [Rotation::Portrait, Rotation::LandscapeCcw] {
            emu.set_rotation(rotation);
            emu.press(Button::Power);
            let (width, height) = emu.screen_size();
            let (font, weight, x, y) = emu
                .scene()
                .iter()
                .find_map(|element| match element {
                    Element::Text {
                        text,
                        font,
                        weight,
                        x,
                        y,
                        ..
                    } if text == "Power to wake" => Some((*font, *weight, *x, *y)),
                    _ => None,
                })
                .expect("wake hint");
            let half = text_width(font, weight, "Power to wake") as i32 / 2;
            assert!(x - half >= 0 && x + half < width as i32);
            assert!(y >= 0 && y < height as i32);
            emu.press(Button::Power);
        }
    }
}

#[test]
fn power_press_drives_the_panel_typestate() {
    let mut emu = on_home();
    assert_eq!(emu.panel_sleeps(), 0);
    emu.press(Button::Power);
    assert_eq!(emu.panel_sleeps(), 1, "the shell must deep-sleep the panel");
    emu.press(Button::Power);
    assert_eq!(emu.panel_sleeps(), 1, "waking is not another sleep");
    emu.press(Button::Power);
    assert_eq!(
        emu.panel_sleeps(),
        2,
        "a second sleep round-trips the typestate"
    );
}

#[test]
fn wake_repaints_once_with_a_full_flash() {
    let mut emu = on_home();
    emu.press(Button::Power);
    let frames = emu.frames().len();
    emu.press(Button::Power);
    assert!(!emu.is_sleeping());
    assert_eq!(
        emu.frames().len(),
        frames + 1,
        "wake paints exactly one frame"
    );
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Full),
        "the woken panel's RAM is gone (and pre-sleep ghosting is stale): wake is a Full flash"
    );
    assert_eq!(emu.activity(), "home", "wake returns to the same screen");
    assert!(
        !has_sleep_badge(&emu),
        "the badge leaves with the sleep it announced"
    );
    assert!(
        scene_has_text(&emu, "Select"),
        "the button sheet is back once the buttons work again"
    );
}

#[test]
fn input_is_swallowed_while_sleeping() {
    let mut emu = on_home();
    emu.press(Button::Power);
    let frames = emu.frames().len();
    emu.press(Button::Confirm);
    emu.press(Button::Down);
    emu.long_press(Button::Back);
    assert!(
        emu.is_sleeping(),
        "non-Power input must not wake the device"
    );
    assert_eq!(emu.frames().len(), frames, "swallowed input must not paint");
    emu.press(Button::Power);
    assert_eq!(
        emu.activity(),
        "home",
        "swallowed presses must not have navigated (Confirm would have opened the Library)"
    );
}

#[test]
fn ticks_are_swallowed_while_sleeping() {
    let mut emu = on_home();
    emu.press(Button::Power);
    let frames = emu.frames().len();
    // finish_boot dispatches the shell's Tick heartbeat.
    emu.finish_boot();
    assert!(emu.is_sleeping(), "a tick must not wake the device");
    assert_eq!(emu.frames().len(), frames);
}

#[test]
fn long_press_power_does_not_sleep() {
    let mut emu = on_home();
    emu.long_press(Button::Power);
    assert!(
        !emu.is_sleeping(),
        "only a short press toggles sleep (long press stays reserved for power-off)"
    );
}

#[test]
fn power_press_during_boot_skips_the_splash_instead_of_sleeping() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.press(Button::Power);
    assert!(
        !emu.is_sleeping(),
        "sleep is refused while the splash owns the screen"
    );
    assert_eq!(
        emu.activity(),
        "home",
        "on the splash, Power acts as a plain skip-to-Home press"
    );
}

#[test]
fn battery_readings_are_stored_while_sleeping() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    emu.press(Button::Power);
    let frames = emu.frames().len();
    emu.set_battery(BatteryReading {
        percent: 73,
        millivolts: 3900,
        milliamps: -100,
    })
    .expect("the X3 has a fuel gauge");
    assert_eq!(
        emu.frames().len(),
        frames,
        "a battery poll never paints, asleep or not"
    );
    emu.press(Button::Power);
    assert!(
        has_battery_indicator(&emu),
        "the reading stored during sleep must show on the wake repaint"
    );
}
