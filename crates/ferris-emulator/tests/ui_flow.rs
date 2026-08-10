//! Full UI-flow tests: the real `ferris-core` application driven through the
//! emulator, headless and fully deterministic. Every step can also dump a
//! PNG snapshot (see `target/tmp/ui-snapshots/` after a run) so a human can
//! review what each screen actually looked like.

use std::path::PathBuf;

use ferris_core::render::{Element, ImageData};
use ferris_core::Rotation;
use ferris_emulator::{DeviceProfile, Emulator, EmulatorError};
use ferris_hal::{BatteryReading, Button, Clock, RefreshMode};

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

fn assert_logo_is_on_glass(emu: &Emulator) {
    let (x, y, w, h) = emu
        .scene()
        .iter()
        .find_map(|element| match element {
            Element::Image {
                x,
                y,
                w,
                h,
                data: ImageData::Static(_),
                ..
            } => Some((*x as u32, *y as u32, *w, *h)),
            _ => None,
        })
        .expect("screen carries the static logo");
    let ink = (y..y + h)
        .flat_map(|py| (x..x + w).map(move |px| emu.pixel(px, py)))
        .filter(|&black| black)
        .count();
    assert!(
        ink > (w * h / 20) as usize,
        "logo pixels reach the displayed framebuffer"
    );
}

#[test]
fn boot_splash_renders_with_full_refresh() {
    let emu = Emulator::new(DeviceProfile::x4());
    assert_eq!(emu.activity(), "boot");
    assert_eq!(emu.frames().len(), 1, "power-on paints exactly one frame");
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Full));
    assert!(emu.ink_coverage() > 0.001, "splash must draw something");
    assert!(
        !emu.scene()
            .iter()
            .any(|element| matches!(element, Element::Image { .. })),
        "startup keeps the original text-only splash"
    );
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
    assert_logo_is_on_glass(&emu);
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
fn a_buffered_press_burst_coalesces_to_one_frame() {
    // Presses that pile in the input channel while the panel is mid-repaint are
    // drained and handled together, then presented ONCE — the firmware
    // run_app's drain-before-render. Three separate presses paint three frames;
    // the same three delivered as one buffered burst paint one, and both land
    // on the same screen (Home menu Down wraps, so 3 moves == same selection).
    let mut separate = Emulator::new(DeviceProfile::x4());
    separate.finish_boot();
    let before = separate.frames().len();
    separate.press(Button::Down);
    separate.press(Button::Down);
    separate.press(Button::Down);
    assert_eq!(
        separate.frames().len() - before,
        3,
        "three separate presses present three frames"
    );

    let mut burst = Emulator::new(DeviceProfile::x4());
    burst.finish_boot();
    let before = burst.frames().len();
    burst.press_burst(&[Button::Down, Button::Down, Button::Down]);
    assert_eq!(
        burst.frames().len() - before,
        1,
        "a coalesced burst of three presses presents a single frame"
    );

    // Same destination: coalescing skips only the intermediate frames, never
    // changes where the input lands.
    assert_eq!(burst.activity(), separate.activity());
    assert_eq!(
        burst.gray_frame().pixels,
        separate.gray_frame().pixels,
        "the coalesced final frame is pixel-identical to per-press handling"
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
fn battery_indicator_appears_on_x4() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    emu.set_battery(reading(80)).expect("X4 has an ADC rail");
    emu.press(Button::Confirm);
    assert!(has_battery_indicator(&emu));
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

fn clk(hour: u8, minute: u8) -> Clock {
    Clock::new(hour, minute).expect("valid time")
}

/// The clock indicator's text: the first `HH:MM` label on screen.
fn clock_text(emu: &Emulator) -> Option<String> {
    emu.scene().iter().find_map(|e| match e {
        Element::Text { text, .. } if text.len() == 5 && text.as_bytes().get(2) == Some(&b':') => {
            Some(text.to_string())
        }
        _ => None,
    })
}

#[test]
fn clock_is_rejected_on_x4() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    assert_eq!(emu.set_clock(clk(10, 30)), Err(EmulatorError::NoRtc));
}

#[test]
fn clock_indicator_appears_on_x3_but_not_the_boot_splash() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.set_clock(clk(10, 30)).expect("X3 has an RTC");
    assert_eq!(
        clock_text(&emu),
        None,
        "the chrome-less boot splash shows no clock indicator"
    );
    emu.finish_boot();
    assert_eq!(
        clock_text(&emu),
        Some("10:30".to_string()),
        "home carries chrome, so the clock shows once boot completes"
    );
    snapshot(&emu, "x3-home-clock");
}

#[test]
fn clock_minute_rollover_repaints_with_an_incidental_fast() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    emu.set_clock(clk(10, 30)).unwrap();
    // A repeated same-minute reading (from the sub-minute poll) stores silently.
    let before = emu.frames().len();
    emu.set_clock(clk(10, 30)).unwrap();
    assert_eq!(
        emu.frames().len(),
        before,
        "the same minute must not flash the panel"
    );
    // The next minute repaints — a plain Fast, never escalated to a Full flash
    // by the clock tick alone.
    emu.set_clock(clk(10, 31)).unwrap();
    assert_eq!(
        emu.frames().len(),
        before + 1,
        "a minute rollover presents exactly one frame"
    );
    assert_eq!(
        emu.last_refresh(),
        Some(RefreshMode::Fast),
        "an incidental clock repaint is a Fast, not a full-screen flash"
    );
    assert_eq!(clock_text(&emu), Some("10:31".to_string()));
}

/// Whether any text element on screen is exactly `needle`.
fn scene_has_text(emu: &Emulator, needle: &str) -> bool {
    emu.scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.as_ref() == needle))
}

/// Navigate Home → Settings (menu order: Library, Recent Books, Settings, About).
fn open_settings(emu: &mut Emulator) {
    emu.press(Button::Down);
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "settings");
}

#[test]
fn set_clock_row_is_absent_without_an_rtc() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    open_settings(&mut emu);
    assert!(
        !scene_has_text(&emu, "Set clock"),
        "the X4 has no RTC, so Settings shows no clock row"
    );
}

#[test]
fn setting_the_clock_from_settings_updates_the_indicator() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    // A prior poll seeds the picker (and the Settings row) with 10:55 AM.
    emu.set_clock(clk(10, 55)).unwrap();
    open_settings(&mut emu);
    assert!(
        scene_has_text(&emu, "Set clock"),
        "the X3 shows the clock row"
    );

    // Settings rows: Front buttons, Font size, Text smoothing, Images,
    // Clean screen, Auto sleep, Light sleep, Pre-decode, Developer, Set clock.
    for _ in 0..9 {
        emu.press(Button::Right);
    }
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "set-clock");

    // Seeded from 10:55. `+` steps the hour up to 11. On minutes, +10 wraps
    // 55 -> 05 and -10 wraps back to 55; a final +10 is committed as 11:05.
    emu.press(Button::Down); // + : hour 10 -> 11
    emu.press(Button::Confirm); // advance to the minute field
    emu.press(Button::Right); // +10m : 55 -> 05
    emu.press(Button::Left); // -10m : 05 -> 55
    emu.press(Button::Right); // +10m : 55 -> 05
    assert!(scene_has_text(&emu, "-10m"));
    assert!(scene_has_text(&emu, "+10m"));
    snapshot(&emu, "x3-set-clock");
    emu.press(Button::Confirm); // commit

    assert_eq!(
        emu.activity(),
        "settings",
        "committing pops back to Settings"
    );
    assert_eq!(
        emu.clock(),
        Clock::new(11, 5),
        "the indicator now shows the set time (24-hour)"
    );
    assert!(
        emu.clock_overridden(),
        "a manual set freezes the host-time auto-updates"
    );
    // The revealed Settings row shows the new time, not its opening snapshot.
    assert!(
        !scene_has_text(&emu, "10:55"),
        "the 'Set clock' row refreshed off its stale 10:55 snapshot"
    );
}

#[test]
fn cancelling_the_clock_setter_leaves_the_time_unchanged() {
    let mut emu = Emulator::new(DeviceProfile::x3());
    emu.finish_boot();
    emu.set_clock(clk(9, 15)).unwrap();
    open_settings(&mut emu);
    for _ in 0..9 {
        emu.press(Button::Right);
    }
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "set-clock");
    emu.press(Button::Up); // change the draft...
    emu.press(Button::Back); // ...then cancel
    assert_eq!(emu.activity(), "settings");
    assert_eq!(emu.clock(), Clock::new(9, 15), "cancel keeps the old time");
    assert!(!emu.clock_overridden(), "cancel does not count as a set");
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
    // X3 full syncs cost ~770ms (measured on hardware); the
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
