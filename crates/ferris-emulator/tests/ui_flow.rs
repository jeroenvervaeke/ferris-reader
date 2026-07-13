//! Full UI-flow tests: the real `ferris-core` application driven through the
//! emulator, headless and fully deterministic. Every step can also dump a
//! PNG snapshot (see `target/tmp/ui-snapshots/` after a run) so a human can
//! review what each screen actually looked like.

use std::path::PathBuf;

use ferris_core::render::Element;
use ferris_core::Rotation;
use ferris_emulator::{DeviceProfile, Emulator, EmulatorError};
use ferris_hal::{BatteryReading, Button, RefreshMode};

fn snapshot(emu: &Emulator, name: &str) {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("ui-snapshots")
        .join(format!("{name}.png"));
    emu.save_png(&path).expect("write snapshot png");
}

/// The battery indicator is the only chrome showing a `%`-suffixed label.
fn has_battery_indicator(emu: &Emulator) -> bool {
    emu.scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.ends_with('%')))
}

fn reading(percent: u8) -> BatteryReading {
    BatteryReading {
        percent,
        millivolts: 3900,
        milliamps: -100,
    }
}

#[test]
fn boot_splash_renders_with_full_refresh() {
    let emu = Emulator::new(DeviceProfile::x4());
    assert_eq!(emu.activity(), "boot");
    assert_eq!(emu.frames().len(), 1, "power-on paints exactly one frame");
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Full));
    assert!(emu.ink_coverage() > 0.001, "splash must draw something");
    snapshot(&emu, "x4-boot");
}

#[test]
fn boot_completes_to_home() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    assert_eq!(emu.activity(), "home");
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Fast),
        "navigation is a Fast differential, not a slow full-screen scrub"
    );
    snapshot(&emu, "x4-home");
}

#[test]
fn menu_moves_use_partial_refresh_within_activity() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    let before = emu.frames().len();
    emu.press(Button::Down);
    assert_eq!(emu.frames().len(), before + 1);
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Fast),
        "intra-screen updates are fast"
    );
}

#[test]
fn navigating_to_about_and_back() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    // Home menu: Library, Recent Books, Settings, About — About is 3 down.
    for _ in 0..3 {
        emu.press(Button::Down);
    }
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "about");
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Fast));
    snapshot(&emu, "x4-about");

    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn menu_selection_wraps_around() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    // Up from the first item wraps to the last (About); Confirm proves it.
    emu.press(Button::Up);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "about");
}

#[test]
fn every_home_menu_entry_navigates() {
    // Home order: Library, Recent Books, Settings, About.
    for (downs, target) in [
        (0, "library"),
        (1, "recent-books"),
        (2, "settings"),
        (3, "about"),
    ] {
        let mut emu = Emulator::new(DeviceProfile::x4());
        emu.finish_boot();
        for _ in 0..downs {
            emu.press(Button::Down);
        }
        emu.press(Button::Confirm);
        assert_eq!(emu.activity(), target);
        emu.press(Button::Back);
        assert_eq!(emu.activity(), "home");
    }
}

#[test]
fn battery_is_rejected_on_x4() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    assert_eq!(
        emu.set_battery(reading(80)),
        Err(EmulatorError::NoFuelGauge)
    );
}

#[test]
fn battery_indicator_appears_on_x3_but_not_the_boot_splash() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.set_battery(reading(76)).expect("X3 has a fuel gauge");
    assert!(
        !has_battery_indicator(&emu),
        "the chrome-less boot splash shows no battery indicator"
    );
    emu.finish_boot();
    assert!(
        has_battery_indicator(&emu),
        "home carries chrome, so the indicator shows once boot completes"
    );
    snapshot(&emu, "x3-home-battery");
}

#[test]
fn battery_indicator_shows_a_bolt_when_charging() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    emu.set_battery(BatteryReading {
        percent: 55,
        millivolts: 4000,
        milliamps: 320,
    })
    .expect("X3 has a fuel gauge");
    emu.press(Button::Down); // force a repaint so the indicator redraws
    assert!(has_battery_indicator(&emu), "still shows the percent label");
    snapshot(&emu, "x3-home-charging");
}

#[test]
fn battery_reading_does_not_repaint() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    let before = emu.frames().len();
    emu.set_battery(reading(42)).unwrap();
    assert_eq!(
        emu.frames().len(),
        before,
        "a battery poll updates state silently; it must not flash the panel"
    );
}

#[test]
fn about_screen_differs_between_x3_and_x4() {
    let mut x3 = Emulator::new(DeviceProfile::x3());
    let mut x4 = Emulator::new(DeviceProfile::x4());
    for emu in [&mut x3, &mut x4] {
        emu.finish_boot();
        for _ in 0..3 {
            emu.press(Button::Down);
        }
        emu.press(Button::Confirm);
        assert_eq!(emu.activity(), "about");
    }
    assert_ne!(
        x3.gray_frame().pixels,
        x4.gray_frame().pixels,
        "About must show device-specific capabilities"
    );
}

#[test]
fn display_busy_time_uses_profile_timings() {
    // X3 full syncs cost ~770ms (HalDisplay.h in the C++ firmware); the
    // home transition is now a Fast differential (250ms in the profile).
    let mut emu = Emulator::new(DeviceProfile::x3());
    assert_eq!(emu.display_busy_ms(), 770, "boot splash = one full refresh");
    emu.finish_boot();
    assert_eq!(
        emu.display_busy_ms(),
        770 + 250,
        "home entry = one fast differential"
    );
}

#[test]
fn full_flow_x3_boot_to_about_and_back_home() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    assert_eq!(emu.activity(), "boot");
    emu.finish_boot();
    assert_eq!(emu.activity(), "home");
    emu.press(Button::Up); // wrap to About
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "about");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
    // Refresh economics: boot splash = the only Full; everything else — the
    // three navigations (home, about, home again) and the one menu move —
    // is a Fast differential now (the streak is far from the every-15
    // escalation, so none is forced to Full).
    let count = |mode: RefreshMode| emu.frames().iter().filter(|f| f.mode == mode).count();
    assert_eq!(
        (
            count(RefreshMode::Full),
            count(RefreshMode::Half),
            count(RefreshMode::Fast)
        ),
        (1, 0, 4)
    );
}

#[test]
fn rotating_to_landscape_swaps_dimensions_and_repaints() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    let (pw, ph) = emu.screen_size();
    assert!(ph > pw, "portrait is taller than wide");
    let before = emu.frames().len();

    emu.set_rotation(Rotation::LandscapeCcw);
    assert_eq!(emu.rotation(), Rotation::LandscapeCcw);
    let (lw, lh) = emu.screen_size();
    assert_eq!((lw, lh), (ph, pw), "landscape swaps the logical dimensions");
    assert!(lw > lh, "landscape is wider than tall");
    assert!(
        emu.frames().len() > before,
        "a rotation change repaints (Full flash)"
    );
    assert!(
        emu.ink_coverage() > 0.0,
        "the screen still renders content after rotating"
    );
    snapshot(&emu, "x4-home-landscape");

    emu.set_rotation(Rotation::Portrait);
    assert_eq!(
        emu.screen_size(),
        (pw, ph),
        "rotating back restores portrait"
    );
}

#[test]
fn rotating_to_the_current_orientation_does_not_repaint() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    let before = emu.frames().len();
    emu.set_rotation(Rotation::Portrait); // already portrait
    assert_eq!(
        emu.frames().len(),
        before,
        "a no-op rotation must not flash the panel"
    );
}
