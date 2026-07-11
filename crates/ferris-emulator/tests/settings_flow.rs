//! Settings flows: the compact Settings screen, the remap wizard, the
//! persistence path (store → boot → edit → store), the button-sheet
//! chrome, and the fast-refresh escalation policy — all through the real
//! application core.

use std::path::PathBuf;

use ferris_core::settings::{FrontButtonMap, RefreshFrequency, FRONT_POSITIONS};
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

/// From Settings, open the remap wizard (first row is Front buttons).
fn open_wizard(emu: &mut Emulator) {
    open_settings(emu);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "remap");
}

/// An X4 emulator booted on the given (cloneable) memory store.
fn boot_on(store: MemorySettingsStore) -> Emulator {
    Emulator::with_store(DeviceProfile::x4(), Box::new(store))
}

/// An X4 emulator booted with specific stored settings.
fn boot_with(settings: Settings) -> Emulator {
    boot_on(MemorySettingsStore::with_blob(&settings.encode()))
}

/// The reverse layout: physical row Back,Confirm,Left,Right holds roles
/// Right,Left,Confirm,Back.
fn reversed() -> FrontButtonMap {
    use Button::{Back, Confirm, Left, Right};
    FrontButtonMap::new([Right, Left, Confirm, Back]).expect("permutation")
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
fn navigation_never_changes_values() {
    // The regression that prompted the redesign: moving around the settings
    // list used to remap buttons by accident.
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    for _ in 0..3 {
        emu.press(Button::Down);
        emu.press(Button::Up);
        emu.press(Button::Left);
        emu.press(Button::Right);
    }
    assert_eq!(emu.settings(), Settings::default());
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
    assert_eq!(emu.settings(), Settings::default());
}

#[test]
fn confirm_cycles_refresh_frequency() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    emu.press(Button::Down); // select "Full refresh"
    emu.press(Button::Confirm);
    assert_eq!(emu.settings().refresh_frequency, RefreshFrequency::Every30);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Fast));
    emu.press(Button::Confirm);
    assert_eq!(emu.settings().refresh_frequency, RefreshFrequency::Every1);
}

#[test]
fn wizard_assigns_all_roles_and_saves() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_wizard(&mut emu);
    snapshot(&emu, "x4-remap-start");
    // Assign roles Back, Confirm, Left, Right to physical presses in
    // reverse physical order: Right, Left, Confirm, Back.
    emu.press(Button::Right);
    emu.press(Button::Left);
    snapshot(&emu, "x4-remap-mid");
    emu.press(Button::Confirm);
    emu.press(Button::Back);
    // Wizard commits and pops back to Settings.
    assert_eq!(emu.activity(), "settings");
    assert_eq!(emu.settings().front_buttons, reversed());
    snapshot(&emu, "x4-settings-remapped");
}

#[test]
fn wizard_rejects_duplicate_assignment() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_wizard(&mut emu);
    emu.press(Button::Confirm); // role Back -> physical Confirm
    emu.press(Button::Confirm); // rejected: already holds Back
    snapshot(&emu, "x4-remap-duplicate");
    // Still in the wizard, nothing committed.
    assert_eq!(emu.activity(), "remap");
    assert_eq!(emu.settings(), Settings::default());
    // Recovers: three more distinct presses complete the wizard.
    emu.press(Button::Back);
    emu.press(Button::Left);
    emu.press(Button::Right);
    assert_eq!(emu.activity(), "settings");
    use Button::{Back, Confirm, Left, Right};
    assert_eq!(
        emu.settings().front_buttons,
        FrontButtonMap::new([Confirm, Back, Left, Right]).expect("permutation")
    );
}

#[test]
fn wizard_side_down_cancels_without_changes() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_wizard(&mut emu);
    emu.press(Button::Confirm); // partial assignment
    emu.press(Button::Down); // cancel
    assert_eq!(emu.activity(), "settings");
    assert_eq!(emu.settings(), Settings::default());
}

#[test]
fn wizard_side_up_resets_to_default_mapping() {
    let mut emu = boot_with(Settings {
        front_buttons: reversed(),
        ..Settings::default()
    });
    open_wizard_reversed(&mut emu);
    emu.press(Button::Up); // reset
    assert_eq!(emu.activity(), "settings");
    assert_eq!(emu.settings().front_buttons, FrontButtonMap::default());
}

/// `open_wizard`, but driving physical buttons that carry the reversed
/// mapping: physical Confirm = logical Left (selection moves up/prev),
/// physical Left = logical Confirm.
fn open_wizard_reversed(emu: &mut Emulator) {
    emu.finish_boot();
    // Two logical-prev moves wrap the home selection Library -> About ->
    // Settings.
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.press(Button::Left); // logical Confirm -> open Settings
    assert_eq!(emu.activity(), "settings");
    emu.press(Button::Left); // logical Confirm on "Front buttons" -> wizard
    assert_eq!(emu.activity(), "remap");
}

#[test]
fn wizard_ignores_the_live_remap_while_capturing() {
    // Boot with the reversed map, run the wizard, and assign identity by
    // pressing physical Back, Confirm, Left, Right in order. If the wizard
    // saw *mapped* input this would capture the wrong buttons.
    let mut emu = boot_with(Settings {
        front_buttons: reversed(),
        ..Settings::default()
    });
    open_wizard_reversed(&mut emu);
    emu.press(Button::Back);
    emu.press(Button::Confirm);
    emu.press(Button::Left);
    emu.press(Button::Right);
    assert_eq!(emu.activity(), "settings");
    assert_eq!(emu.settings().front_buttons, FrontButtonMap::default());
}

#[test]
fn remap_applies_to_home_navigation_end_to_end() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_wizard(&mut emu);
    // Reverse the row.
    emu.press(Button::Right);
    emu.press(Button::Left);
    emu.press(Button::Confirm);
    emu.press(Button::Back);
    // Leave settings: logical Back now lives on physical Right.
    emu.press(Button::Right);
    assert_eq!(emu.activity(), "home");
    // Home selection is still "Settings"; physical Back = logical Right
    // moves it to About.
    emu.press(Button::Back);
    // Physical Left = logical Confirm: opens About.
    emu.press(Button::Left);
    assert_eq!(emu.activity(), "about");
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
        second.settings().front_buttons,
        FrontButtonMap::default(),
        "untouched settings stay at defaults"
    );
}

#[test]
fn corrupt_stored_blob_falls_back_to_defaults() {
    let store = MemorySettingsStore::with_blob(&[0xDE, 0xAD, 0xBE, 0xEF, 0x42]);
    let emu = boot_on(store);
    assert_eq!(emu.settings(), Settings::default());
}

/// Black-pixel count in the bottom `rows` of the logical screen — probes
/// the button-sheet strip.
fn bottom_ink(emu: &Emulator, rows: u32) -> u32 {
    let (w, h) = emu.screen_size();
    let mut ink = 0;
    for y in h - rows..h {
        for x in 0..w {
            if emu.pixel(x, y) {
                ink += 1;
            }
        }
    }
    ink
}

#[test]
fn button_sheet_shows_on_menus_but_not_on_boot() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    assert_eq!(emu.activity(), "boot");
    assert_eq!(bottom_ink(&emu, 12), 0, "boot splash has no sheet");
    emu.finish_boot();
    assert!(
        bottom_ink(&emu, 12) > 50,
        "home must draw the button-sheet tabs"
    );
    snapshot(&emu, "x4-home-sheet");
}

#[test]
fn sheet_labels_follow_the_remap() {
    // Default: home's "Select" label sits on physical Confirm (2nd tab).
    // After reversing the row, logical Confirm lives on physical Left, so
    // the tab pixels must move.
    let mut plain = Emulator::new(DeviceProfile::x4());
    plain.finish_boot();
    let mut remapped = boot_with(Settings {
        front_buttons: reversed(),
        ..Settings::default()
    });
    remapped.finish_boot();
    assert_ne!(
        plain.gray_frame().pixels,
        remapped.gray_frame().pixels,
        "sheet must relocate labels to the physical buttons holding the roles"
    );
    snapshot(&remapped, "x4-home-sheet-remapped");
}

#[test]
fn nth_consecutive_fast_update_escalates_to_full() {
    // Refresh frequency 5: menu moves 1-4 are Fast, the 5th is escalated to
    // a FULL flash, then the streak restarts. Full and not the Half scrub:
    // on the X3 the scrub does not clear the residue FAST updates build up
    // (hardware-observed), and the setting is literally "Full refresh".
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
            Some(RefreshMode::Full),
            "round {round}: 5th consecutive fast must full-flash"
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

/// Compile-time-ish sanity: FRONT_POSITIONS is the wizard's capture set.
#[test]
fn front_positions_are_the_four_front_buttons() {
    use Button::{Back, Confirm, Left, Right};
    assert_eq!(FRONT_POSITIONS, [Back, Confirm, Left, Right]);
}
