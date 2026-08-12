//! Power flows: short Power locks/unlocks the physical buttons behind a banner;
//! long Power paints the dark off screen and deep-sleeps the panel/device.

use std::path::PathBuf;

use ferris_core::render::{Element, ImageData, Ink};
use ferris_core::typography::{text_width, Align, Font, Weight};
use ferris_core::Rotation;
use ferris_emulator::{DeviceProfile, Emulator};
use ferris_hal::{BatteryReading, Button, DeviceModel, RefreshMode};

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

fn scene_has_text(emu: &Emulator, needle: &str) -> bool {
    emu.scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.contains(needle)))
}

fn assert_lock_badge(emu: &Emulator) {
    let (width, height) = emu.screen_size();
    let scene = emu.scene();
    assert!(scene.iter().any(|element| matches!(
        element,
        Element::Fill { x: 0, y, w, color: Ink::Black, .. }
            if *y > height as i32 / 2 && *w == width
    )));
    assert!(!scene.iter().any(|element| matches!(
        element,
        Element::FillRounded { x: 0, y, w, .. } if *y > height as i32 / 2 && *w == width
    )));
    let key_y = scene.iter().find_map(|element| match element {
        Element::Fill {
            y,
            w: 19,
            h: 5,
            color: Ink::White,
            ..
        } => Some(*y),
        _ => None,
    });
    assert!(scene.iter().any(|element| matches!(
        element,
        Element::Text {
            text,
            font: Font::Medium,
            align: Align::Center,
            color: Ink::White,
            ..
        } if text.as_ref() == "locked"
    )));
    let label_y = scene.iter().find_map(|element| match element {
        Element::Text { text, y, .. } if text.as_ref() == "locked" => Some(*y),
        _ => None,
    });
    assert_eq!(key_y.map(|y| y + 2), label_y.map(|y| y - 2));
    assert!(
        scene_has_text(emu, "Library"),
        "the current page stays visible"
    );
    assert!(
        !scene_has_text(emu, "Select"),
        "the button sheet is replaced"
    );
    assert!(!scene_has_text(emu, "turn on"));
    assert!(emu.pixel(0, height - 1));
    assert!(emu.pixel(width - 1, height - 1));
    assert!(
        emu.ink_coverage() < 0.35,
        "lock must retain the light page, got {:.1}% black",
        emu.ink_coverage() * 100.0
    );
}

fn assert_power_off(emu: &Emulator, model: DeviceModel, rotation: Rotation) {
    let (width, height) = emu.screen_size();
    let scene = emu.scene();
    assert!(matches!(
        scene.first(),
        Some(Element::Fill {
            x: 0,
            y: 0,
            w,
            h,
            color: Ink::Black,
        }) if (*w, *h) == (width, height)
    ));
    let logo = scene.iter().find_map(|element| match element {
        Element::Image {
            x,
            y,
            w,
            h,
            data: ImageData::Static(_),
            ..
        } => Some((*x, *y, *w, *h)),
        _ => None,
    });
    let (logo_x, logo_y, logo_w, logo_h) = logo.expect("off screen Ferris logo");
    assert_eq!(logo_x, (width - logo_w) as i32 / 2);
    let title = scene.iter().find_map(|element| match element {
        Element::Text {
            text,
            font: Font::Title,
            align: Align::Center,
            x,
            y,
            color: Ink::White,
            ..
        } if text.as_ref() == "Ferris reader" => Some((*x, *y)),
        _ => None,
    });
    let (title_x, title_y) = title.expect("off screen product name");
    assert_eq!(title_x, width as i32 / 2);
    assert_eq!(
        2 * logo_y + logo_h as i32 + 24 + Font::Title.line_advance() as i32,
        height as i32,
        "logo and title form one vertically centered group"
    );
    assert_eq!(
        title_y,
        logo_y + logo_h as i32 + 24 + Font::Title.line_advance() as i32 / 2
    );

    let hint = scene.iter().find_map(|element| match element {
        Element::Text {
            text,
            font: Font::Medium,
            align,
            x,
            y,
            color: Ink::White,
            ..
        } if text.as_ref() == "turn on" => Some((*x, *y, *align)),
        _ => None,
    });
    let cue_nudge = text_width(Font::Medium, Weight::Regular, "on") as i32;
    let expected_hint = match (model, rotation) {
        (DeviceModel::X3, Rotation::Portrait) => {
            (width as i32 - 49 - cue_nudge, 34 + cue_nudge, Align::Center)
        }
        (DeviceModel::X3, Rotation::PortraitInverted) => (48, height as i32 - 34, Align::Center),
        (DeviceModel::X3, Rotation::LandscapeCcw) => (28, 48, Align::Left),
        (DeviceModel::X3, Rotation::LandscapeCw) => {
            (width as i32 - 28, height as i32 - 49, Align::Right)
        }
        (DeviceModel::X4, Rotation::Portrait) => (width as i32 - 28, 146, Align::Right),
        (DeviceModel::X4, Rotation::PortraitInverted) => (28, height as i32 - 147, Align::Left),
        (DeviceModel::X4, Rotation::LandscapeCcw) => (146, 34, Align::Center),
        (DeviceModel::X4, Rotation::LandscapeCw) => {
            (width as i32 - 147, height as i32 - 34, Align::Center)
        }
    };
    assert_eq!(hint, Some(expected_hint), "hint points at the physical key");
    if model == DeviceModel::X3 && rotation == Rotation::Portrait {
        assert!(
            !emu.pixel(
                (width as i32 - 49 - cue_nudge) as u32,
                (1 + cue_nudge) as u32
            ),
            "the arrow moves left and down with the hint"
        );
        assert!(
            emu.pixel(width - 49, 1),
            "the arrow must leave its old position"
        );
    }
    assert!(!scene_has_text(emu, "Library"));
    assert!(!scene_has_text(emu, "locked"));
    for (x, y) in [
        (0, 0),
        (width - 1, 0),
        (0, height - 1),
        (width - 1, height - 1),
    ] {
        assert!(emu.pixel(x, y), "off-screen corner ({x},{y}) must be black");
    }
    assert!(
        emu.ink_coverage() > 0.95,
        "off screen must be a black field, got {:.1}% black",
        emu.ink_coverage() * 100.0
    );
    let white_logo_pixels = (logo_y as u32..logo_y as u32 + logo_h)
        .map(|y| {
            (logo_x as u32..logo_x as u32 + logo_w)
                .filter(|&x| !emu.pixel(x, y))
                .count()
        })
        .sum::<usize>();
    assert!(
        white_logo_pixels > 0 && white_logo_pixels < logo_w as usize * logo_h as usize / 2,
        "the normal mark needs a white outline, not an inverted white tile"
    );
}

#[test]
fn short_power_press_locks_buttons_behind_the_banner() {
    let mut emu = on_home();
    let frames = emu.frames().len();
    let busy = emu.display_busy_ms();
    let half_ms = DeviceProfile::x4().timings.half_ms;

    emu.press(Button::Power);

    assert!(emu.is_standby());
    assert!(
        !emu.is_sleeping(),
        "a short press must not turn the device off"
    );
    assert_eq!(emu.panel_sleeps(), 0, "the panel remains awake");
    assert_eq!(emu.frames().len(), frames + 1);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    assert_eq!(
        emu.display_busy_ms() - busy,
        2 * half_ms,
        "lock must scrub white before driving the banner"
    );
    assert_lock_badge(&emu);
    snapshot(&emu, "x4-buttons-locked");
}

#[test]
fn second_short_power_press_unlocks_without_deep_sleep() {
    let mut emu = on_home();
    emu.press(Button::Power);
    emu.press(Button::Power);

    assert!(!emu.is_standby());
    assert!(!emu.is_sleeping());
    assert_eq!(emu.panel_sleeps(), 0);
    assert_eq!(emu.activity(), "home");
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    assert!(!scene_has_text(&emu, "locked"));
    assert!(scene_has_text(&emu, "Select"));
}

#[test]
fn lock_banner_works_on_both_profiles_and_orientations() {
    for mut emu in [
        Emulator::new(DeviceProfile::x3()),
        Emulator::new(DeviceProfile::x4()),
    ] {
        emu.finish_boot();
        for rotation in [
            Rotation::Portrait,
            Rotation::PortraitInverted,
            Rotation::LandscapeCcw,
            Rotation::LandscapeCw,
        ] {
            emu.set_rotation(rotation);
            emu.press(Button::Power);
            assert_lock_badge(&emu);
            emu.press(Button::Power);
        }
    }
}

#[test]
fn power_off_screen_tracks_each_models_power_key_through_rotation() {
    for profile in [DeviceProfile::x3(), DeviceProfile::x4()] {
        let mut emu = Emulator::new(profile);
        emu.finish_boot();
        for rotation in [
            Rotation::Portrait,
            Rotation::PortraitInverted,
            Rotation::LandscapeCcw,
            Rotation::LandscapeCw,
        ] {
            emu.set_rotation(rotation);
            emu.long_press(Button::Power);
            assert_power_off(&emu, profile.model, rotation);
            if profile.model == DeviceModel::X3 && rotation == Rotation::Portrait {
                snapshot(&emu, "x3-power-off");
            }
            emu.press(Button::Power);
        }
    }
}

#[test]
fn physical_input_is_swallowed_while_buttons_are_locked() {
    let mut emu = on_home();
    emu.press(Button::Power);
    let frames = emu.frames().len();

    emu.press(Button::Confirm);
    emu.press(Button::Down);
    emu.long_press(Button::Back);

    assert!(emu.is_standby());
    assert!(!emu.is_sleeping());
    assert_eq!(emu.frames().len(), frames);
    emu.press(Button::Power);
    assert_eq!(
        emu.activity(),
        "home",
        "locked presses must not navigate the underlying screen"
    );
}

#[test]
fn configured_inactivity_still_powers_off() {
    let mut emu = on_home();
    emu.sleep_for_inactivity();

    assert!(emu.is_standby());
    assert!(emu.is_sleeping());
    assert_eq!(emu.panel_sleeps(), 1);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    assert_power_off(&emu, DeviceModel::X4, Rotation::Portrait);
}

#[test]
fn long_power_press_really_turns_off() {
    let mut emu = on_home();
    let frames = emu.frames().len();

    emu.long_press(Button::Power);

    assert!(emu.is_sleeping());
    assert!(emu.is_standby());
    assert_eq!(emu.frames().len(), frames + 1);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    assert_eq!(emu.panel_sleeps(), 1);
    assert_power_off(&emu, DeviceModel::X4, Rotation::Portrait);
    snapshot(&emu, "x4-power-off");
}

#[test]
fn long_power_press_turns_off_from_the_lock_banner() {
    let mut emu = on_home();
    emu.press(Button::Power);
    let frames = emu.frames().len();

    emu.long_press(Button::Power);

    assert!(emu.is_sleeping());
    assert_eq!(emu.panel_sleeps(), 1);
    assert_eq!(
        emu.frames().len(),
        frames + 1,
        "the lock banner must be replaced by the distinct off screen"
    );
    assert_power_off(&emu, DeviceModel::X4, Rotation::Portrait);
}

#[test]
fn power_wake_repaints_the_retained_screen() {
    let mut emu = on_home();
    emu.long_press(Button::Power);
    let frames = emu.frames().len();

    emu.press(Button::Power);

    assert!(!emu.is_sleeping());
    assert!(!emu.is_standby());
    assert_eq!(emu.frames().len(), frames + 1);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Full));
    assert_eq!(emu.activity(), "home");
    assert!(scene_has_text(&emu, "Select"));
}

#[test]
fn input_and_ticks_are_swallowed_while_powered_off() {
    let mut emu = on_home();
    emu.long_press(Button::Power);
    let frames = emu.frames().len();

    emu.press(Button::Confirm);
    emu.press(Button::Down);
    emu.long_press(Button::Back);
    emu.tick();

    assert!(emu.is_sleeping());
    assert_eq!(emu.frames().len(), frames);
    emu.press(Button::Power);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn short_power_press_during_boot_skips_the_splash() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.press(Button::Power);
    assert!(!emu.is_standby());
    assert_eq!(emu.activity(), "home");
}

#[test]
fn long_power_press_during_boot_turns_off() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.long_press(Button::Power);
    assert!(emu.is_sleeping());
    assert_eq!(emu.panel_sleeps(), 1);
    assert_power_off(&emu, DeviceModel::X4, Rotation::Portrait);
}

#[test]
fn battery_readings_are_stored_while_powered_off() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    emu.long_press(Button::Power);
    let frames = emu.frames().len();
    emu.set_battery(BatteryReading {
        percent: 73,
        millivolts: 3900,
        milliamps: -100,
    })
    .expect("the X3 has a fuel gauge");
    assert_eq!(emu.frames().len(), frames);

    emu.press(Button::Power);

    assert!(
        scene_has_text(&emu, "%"),
        "the reading stored while off must show on the wake repaint"
    );
}
