//! Settings flows: the Settings screen, the front-button remap, the
//! persistence path (store → boot → edit → store), and the fast-refresh
//! escalation policy — all through the real application core.

use std::path::PathBuf;

use ferris_core::settings::{FrontButtonLayout, RefreshFrequency};
use ferris_core::Settings;
use ferris_emulator::{DeviceProfile, Emulator, MemorySettingsStore};
use ferris_hal::{Button, RefreshMode};

fn snapshot(emu: &Emulator, name: &str) {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("ui-snapshots")
        .join(format!("{name}.png"));
    emu.save_png(&path).expect("write snapshot png");
}

/// Home menu order: Library, Recent Books, Settings, About.
fn open_settings(emu: &mut Emulator) {
    emu.finish_boot();
    emu.press(Button::Down);
    emu.press(Button::Down);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "settings");
}

/// An X4 emulator booted on the given (cloneable) memory store.
fn boot_on(store: MemorySettingsStore) -> Emulator {
    Emulator::with_store(DeviceProfile::x4(), Box::new(store))
}

/// An X4 emulator booted with specific stored settings.
fn boot_with(settings: Settings) -> Emulator {
    boot_on(MemorySettingsStore::with_blob(&settings.encode()))
}

#[test]
fn settings_screen_opens_from_home_and_returns() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    snapshot(&emu, "x4-settings");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn changing_a_value_repaints_fast_and_commits() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    assert_eq!(emu.settings(), Settings::default());
    emu.press(Button::Confirm); // cycle front-button layout forward
    assert_eq!(
        emu.settings().front_button_layout,
        FrontButtonLayout::LeftRightBackConfirm
    );
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Fast));
    snapshot(&emu, "x4-settings-changed");
    // Left cycles back to the default.
    // Careful: the remap is already live — under LeftRightBackConfirm the
    // *logical* Left lives on the physical Back button.
    emu.press(Button::Back);
    assert_eq!(emu.settings(), Settings::default());
}

#[test]
fn front_button_remap_applies_to_navigation() {
    // Boot straight into the swapped layout: physical Back/Confirm act as
    // Left/Right, physical Left/Right act as Back/Confirm
    // (CrossPointSettings.cpp LEFT_RIGHT_BACK_CONFIRM).
    let mut emu = boot_with(Settings {
        front_button_layout: FrontButtonLayout::LeftRightBackConfirm,
        ..Settings::default()
    });
    emu.finish_boot();

    // Physical Confirm = logical Right: moves the menu selection.
    for _ in 0..3 {
        emu.press(Button::Confirm);
    }
    assert_eq!(emu.activity(), "home", "logical Right must not navigate");
    // Physical Right = logical Confirm: opens the selected item (About).
    emu.press(Button::Right);
    assert_eq!(emu.activity(), "about");
    // Physical Left = logical Back: pops back home.
    emu.press(Button::Left);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn settings_survive_a_reboot_through_the_store() {
    let store = MemorySettingsStore::new();

    let mut first = boot_on(store.clone());
    open_settings(&mut first);
    first.press(Button::Down); // select "Full refresh"
    first.press(Button::Confirm); // Every15 -> Every30
    assert_eq!(
        first.settings().refresh_frequency,
        RefreshFrequency::Every30
    );
    drop(first);

    // "Reboot": a fresh emulator on the same store.
    let second = boot_on(store);
    assert_eq!(
        second.settings().refresh_frequency,
        RefreshFrequency::Every30
    );
    assert_eq!(
        second.settings().front_button_layout,
        FrontButtonLayout::default(),
        "untouched settings stay at defaults"
    );
}

#[test]
fn corrupt_stored_blob_falls_back_to_defaults() {
    let store = MemorySettingsStore::with_blob(&[0xDE, 0xAD, 0xBE, 0xEF, 0x42]);
    let emu = boot_on(store);
    assert_eq!(emu.settings(), Settings::default());
}

#[test]
fn nth_consecutive_fast_update_escalates_to_scrub() {
    // Refresh frequency 5: menu moves 1-4 are Fast, the 5th is escalated to
    // a Half scrub to clear accumulated ghosting, then the streak restarts.
    let mut emu = boot_with(Settings {
        refresh_frequency: RefreshFrequency::Every5,
        ..Settings::default()
    });
    emu.finish_boot();

    for round in 0..2 {
        for i in 0..4 {
            emu.press(Button::Down);
            assert_eq!(
                emu.last_refresh(),
                Some(RefreshMode::Fast),
                "round {round}, move {i} should stay fast"
            );
        }
        emu.press(Button::Down);
        assert_eq!(
            emu.last_refresh(),
            Some(RefreshMode::Half),
            "round {round}: 5th consecutive fast must scrub"
        );
    }
}

#[test]
fn navigation_scrub_resets_the_fast_streak() {
    let mut emu = boot_with(Settings {
        refresh_frequency: RefreshFrequency::Every5,
        ..Settings::default()
    });
    emu.finish_boot();

    // 3 fast moves (streak 3 of 5), then navigate to About and back — the
    // navigation Half scrubs must reset the streak, so 4 more moves all
    // stay Fast instead of the 2nd escalating.
    for _ in 0..3 {
        emu.press(Button::Down);
    }
    emu.press(Button::Confirm); // selection is on About after 3 downs
    assert_eq!(emu.activity(), "about");
    emu.press(Button::Back);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Half));
    for i in 0..4 {
        emu.press(Button::Down);
        assert_eq!(
            emu.last_refresh(),
            Some(RefreshMode::Fast),
            "move {i} after a scrub must stay fast"
        );
    }
}

#[test]
fn long_press_is_ignored_where_unbound_without_a_refresh() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    emu.finish_boot();
    let frames = emu.frames().len();
    emu.long_press(Button::Confirm);
    emu.long_press(Button::Back);
    assert_eq!(emu.activity(), "home");
    assert_eq!(
        emu.frames().len(),
        frames,
        "unbound long-presses must not burn a refresh"
    );
}
