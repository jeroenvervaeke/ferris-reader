//! Settings flows: the compact Settings screen, the remap wizard, the
//! persistence path (store → boot → edit → store), the button-sheet
//! chrome, and the fast-refresh escalation policy — all through the real
//! application core.

use std::path::PathBuf;

use ferris_core::render::Element;
use ferris_core::settings::{
    FrontButtonMap, ImageTones, InactivityTimeout, LightSleepDelay, RefreshFrequency,
    FRONT_POSITIONS,
};
use ferris_core::state_paths::{RECENT_PATH, SETTINGS_PATH};
use ferris_core::typography::{text_width, Align, ReadSize};
use ferris_core::{Rotation, Settings};
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{Button, RefreshMode};

mod common;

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

/// From Settings, open the final Developer row.
fn open_developer(emu: &mut Emulator) {
    open_settings(emu);
    for _ in 0..8 {
        emu.press(Button::Right);
    }
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "developer");
}

/// An X4 emulator booted on the given (cloneable) memory storage.
fn boot_on(storage: MemoryStorage) -> Emulator {
    Emulator::with_storage(DeviceProfile::x4(), Box::new(storage))
}

/// An X4 emulator booted with specific settings already on storage.
fn boot_with(settings: Settings) -> Emulator {
    let storage = MemoryStorage::new();
    storage.seed(SETTINGS_PATH, &settings.encode());
    boot_on(storage)
}

/// The reverse layout: physical row Back,Confirm,Left,Right holds roles
/// Right,Left,Confirm,Back.
fn reversed() -> FrontButtonMap {
    use Button::{Back, Confirm, Left, Right};
    FrontButtonMap::new([Right, Left, Confirm, Back]).expect("permutation")
}

#[test]
fn benchmark_actions_bypass_swapped_back_confirm_through_contents() {
    let store = MemoryStorage::new();
    let swapped = FrontButtonMap::new([Button::Confirm, Button::Back, Button::Left, Button::Right])
        .expect("permutation");
    store.seed(
        SETTINGS_PATH,
        &Settings {
            front_buttons: swapped,
            ..Settings::default()
        }
        .encode(),
    );
    store.seed(
        "/book.epub",
        &common::epub_bytes_with_toc(&[
            ("Opening", "<h1>Opening</h1><p>First section.</p>"),
            ("Finale", "<h1>Finale</h1><p>Second section.</p>"),
        ]),
    );
    let mut emu = boot_on(store);
    emu.finish_boot();

    // TTFR's logical Confirm must open Library and its selected book even
    // though physical Confirm currently means Back.
    emu.action(Button::Confirm);
    assert_eq!(emu.activity(), "library");
    emu.action(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();

    // TOC benchmark actions keep their logical meaning through Menu,
    // Contents, and Back-to-page transitions.
    emu.action(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Contents")));
    emu.action(Button::Confirm);
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Opening")));
    emu.action(Button::Back);
    assert_eq!(emu.activity(), "reader");

    // Physical Back still follows the configured map (logical Confirm).
    emu.press(Button::Back);
    assert!(emu
        .scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == "Contents")));
    emu.action(Button::Back);
    emu.action(Button::Back);
    assert_eq!(emu.activity(), "library");
}

#[test]
fn settings_screen_opens_from_home_and_returns() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Fast));
    snapshot(&emu, "x4-settings");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
}

#[test]
fn front_up_down_navigation_never_changes_values() {
    // The regression that prompted the redesign: moving around the settings
    // list used to remap buttons by accident.
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    for _ in 0..3 {
        emu.press(Button::Right);
        emu.press(Button::Left);
    }
    assert_eq!(emu.settings(), Settings::default());
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "home");
    assert_eq!(emu.settings(), Settings::default());
}

#[test]
fn side_minus_plus_adjust_refresh_frequency_in_both_directions_and_wrap() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    emu.press(Button::Right); // Font size
    emu.press(Button::Right); // Text smoothing
    emu.press(Button::Right); // Images
    emu.press(Button::Right); // Clean screen
    emu.press(Button::Down);
    assert_eq!(emu.settings().refresh_frequency, RefreshFrequency::Every30);
    assert_eq!(emu.last_refresh(), Some(RefreshMode::Fast));
    emu.press(Button::Down);
    assert_eq!(emu.settings().refresh_frequency, RefreshFrequency::Every1);
    emu.press(Button::Up);
    assert_eq!(emu.settings().refresh_frequency, RefreshFrequency::Every30);
    emu.press(Button::Up);
    assert_eq!(emu.settings().refresh_frequency, RefreshFrequency::Every15);
}

#[test]
fn inactivity_timeout_cycles_and_persists() {
    let store = MemoryStorage::new();
    let mut emu = boot_on(store.clone());
    open_settings(&mut emu);
    for _ in 0..5 {
        emu.press(Button::Right);
    }
    assert_eq!(emu.settings().inactivity_timeout, InactivityTimeout::Off);
    emu.press(Button::Down);
    assert_eq!(
        emu.settings().inactivity_timeout,
        InactivityTimeout::Minutes5
    );
    emu.press(Button::Up);
    assert_eq!(emu.settings().inactivity_timeout, InactivityTimeout::Off);
    emu.press(Button::Up);
    assert_eq!(
        emu.settings().inactivity_timeout,
        InactivityTimeout::Minutes30
    );
    drop(emu);
    assert_eq!(
        boot_on(store).settings().inactivity_timeout,
        InactivityTimeout::Minutes30
    );
}

#[test]
fn light_sleep_delay_cycles_and_persists() {
    let store = MemoryStorage::new();
    let mut emu = boot_on(store.clone());
    open_settings(&mut emu);
    for _ in 0..6 {
        emu.press(Button::Right);
    }
    assert_eq!(emu.settings().light_sleep_delay, LightSleepDelay::Immediate);
    emu.press(Button::Down);
    assert_eq!(emu.settings().light_sleep_delay, LightSleepDelay::Seconds1);
    emu.press(Button::Up);
    assert_eq!(emu.settings().light_sleep_delay, LightSleepDelay::Immediate);
    emu.press(Button::Up);
    assert_eq!(emu.settings().light_sleep_delay, LightSleepDelay::Seconds30);
    drop(emu);
    assert_eq!(
        boot_on(store).settings().light_sleep_delay,
        LightSleepDelay::Seconds30
    );
}

#[test]
fn predecode_books_toggles_and_persists() {
    let store = MemoryStorage::new();
    let mut emu = boot_on(store.clone());
    open_settings(&mut emu);
    for _ in 0..7 {
        emu.press(Button::Right);
    }
    assert!(!emu.settings().predecode_books);
    assert!(scene_has_text(&emu, "Pre-decode books"));
    assert!(scene_has_text(&emu, "Off"));
    emu.press(Button::Confirm);
    assert!(emu.settings().predecode_books);
    drop(emu);
    assert!(boot_on(store).settings().predecode_books);
}

#[test]
fn confirm_adjusts_font_size_and_it_persists() {
    let store = MemoryStorage::new();
    let mut emu = boot_on(store.clone());
    open_settings(&mut emu);
    emu.press(Button::Right); // select "Font size"
    assert_eq!(emu.settings().font_size, ReadSize::default());
    snapshot(&emu, "x4-settings-font-size");
    emu.press(Button::Confirm);
    assert_ne!(
        emu.settings().font_size,
        ReadSize::default(),
        "confirm changes enum rows"
    );
    let cycled = emu.settings().font_size;
    drop(emu);

    // The chosen size survives a reboot through the store.
    let rebooted = boot_on(store);
    assert_eq!(
        rebooted.settings().font_size,
        cycled,
        "size survives reboot"
    );
}

#[test]
fn side_minus_plus_adjust_image_tones_and_wrap() {
    let store = MemoryStorage::new();
    let mut emu = boot_on(store.clone());
    open_settings(&mut emu);
    emu.press(Button::Right); // Font size
    emu.press(Button::Right); // Text smoothing
    emu.press(Button::Right); // Images
    assert_eq!(emu.settings().image_tones, ImageTones::Gray, "gray default");
    emu.press(Button::Up);
    assert_eq!(
        emu.settings().image_tones,
        ImageTones::BwAll,
        "previous wraps"
    );
    emu.press(Button::Down);
    assert_eq!(emu.settings().image_tones, ImageTones::Gray);
    emu.press(Button::Down);
    assert_eq!(emu.settings().image_tones, ImageTones::BwSmall);
    emu.press(Button::Down);
    assert_eq!(emu.settings().image_tones, ImageTones::BwAll);
    emu.press(Button::Down);
    assert_eq!(emu.settings().image_tones, ImageTones::Gray, "cycle wraps");
    emu.press(Button::Down); // land on B&W small, to persist
    drop(emu);

    // Reboot: the choice survives through the store.
    let rebooted = boot_on(store);
    assert_eq!(
        rebooted.settings().image_tones,
        ImageTones::BwSmall,
        "tones survive reboot"
    );
}

#[test]
fn confirm_toggles_text_antialias_and_it_persists() {
    let store = MemoryStorage::new();
    let mut emu = boot_on(store.clone());
    open_settings(&mut emu);
    emu.press(Button::Right); // Font size
    emu.press(Button::Right); // Text smoothing
    assert!(!emu.settings().text_antialias, "off by default");
    emu.press(Button::Confirm);
    assert!(emu.settings().text_antialias);
    assert!(
        emu.scene()
            .iter()
            .any(|element| matches!(element, Element::Text { text, .. } if text == "On")),
        "setting row shows its new value"
    );
    drop(emu);

    assert!(boot_on(store).settings().text_antialias);
}

#[test]
fn display_controls_use_plain_names_and_show_every_value() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    for old in ["Text antialias", "Image tones", "Full refresh"] {
        assert!(!scene_has_text(&emu, old));
    }

    emu.press(Button::Right); // Font size
    assert!(scene_has_text(&emu, "Applies when a book opens."));

    emu.press(Button::Right); // Text smoothing
    assert!(scene_has_text(&emu, "Text smoothing"));
    assert!(scene_has_text(
        &emu,
        "Smoothing can make page turns slower."
    ));
    snapshot(&emu, "x4-settings-text-smoothing-off");
    emu.press(Button::Confirm);
    snapshot(&emu, "x4-settings-text-smoothing-on");

    emu.press(Button::Right); // Images
    assert!(scene_has_text(&emu, "B&W modes make image pages faster."));
    for (tone, snapshot_name) in [
        (ImageTones::Gray, "x4-settings-images-grayscale"),
        (ImageTones::BwSmall, "x4-settings-images-bw-small"),
        (ImageTones::BwAll, "x4-settings-images-bw-all"),
    ] {
        assert_eq!(emu.settings().image_tones, tone);
        assert!(scene_has_text(&emu, tone.label()));
        snapshot(&emu, snapshot_name);
        emu.press(Button::Down);
    }

    emu.press(Button::Right); // Clean screen
    assert!(!scene_has_text(&emu, "Applies when a book opens."));
    for (frequency, snapshot_name) in [
        (
            RefreshFrequency::Every15,
            "x4-settings-clean-every-15-pages",
        ),
        (
            RefreshFrequency::Every30,
            "x4-settings-clean-every-30-pages",
        ),
        (RefreshFrequency::Every1, "x4-settings-clean-every-page"),
        (RefreshFrequency::Every5, "x4-settings-clean-every-5-pages"),
        (
            RefreshFrequency::Every10,
            "x4-settings-clean-every-10-pages",
        ),
    ] {
        assert_eq!(emu.settings().refresh_frequency, frequency);
        assert!(scene_has_text(&emu, frequency.label()));
        snapshot(&emu, snapshot_name);
        emu.press(Button::Down);
    }
}

#[test]
fn settings_sheet_labels_only_the_selected_rows_actions() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    assert!(scene_has_sheet_text(&emu, "Remap"));
    assert!(scene_has_sheet_text(&emu, "Up"));
    assert!(scene_has_sheet_text(&emu, "Down"));

    emu.press(Button::Right); // Font size
    assert!(scene_has_sheet_text(&emu, "Change"));
    assert!(scene_has_text(&emu, "-"));
    assert!(scene_has_text(&emu, "+"));
    assert!(!scene_has_sheet_text(&emu, "Remap"));

    emu.press(Button::Right); // Text smoothing
    assert!(scene_has_sheet_text(&emu, "Toggle"));
    assert!(!scene_has_text(&emu, "-"));
    assert!(!scene_has_text(&emu, "+"));

    emu.press(Button::Right); // Images
    assert!(scene_has_sheet_text(&emu, "Change"));

    emu.press(Button::Right); // Clean screen
    assert!(scene_has_sheet_text(&emu, "Change"));

    emu.press(Button::Right); // Auto sleep
    assert!(scene_has_sheet_text(&emu, "Change"));

    emu.press(Button::Right); // Light sleep
    assert!(scene_has_sheet_text(&emu, "Change"));

    emu.press(Button::Right); // Pre-decode books
    assert!(scene_has_sheet_text(&emu, "Toggle"));

    emu.press(Button::Right); // Developer
    assert!(scene_has_sheet_text(&emu, "Open"));
    assert!(!scene_has_sheet_text(&emu, "Change"));
}

#[test]
fn remapped_logical_controls_adjust_settings_on_both_profiles() {
    for profile in [DeviceProfile::x3(), DeviceProfile::x4()] {
        let storage = MemoryStorage::new();
        storage.seed(
            SETTINGS_PATH,
            &Settings {
                front_buttons: reversed(),
                ..Settings::default()
            }
            .encode(),
        );
        let mut emu = Emulator::with_storage(profile, Box::new(storage));
        emu.finish_boot();
        emu.press(Button::Down);
        emu.press(Button::Down);
        emu.press(Button::Left); // remapped logical Confirm
        assert_eq!(emu.activity(), "settings");

        emu.press(Button::Back); // remapped logical Right: Font size
        emu.press(Button::Left); // remapped logical Confirm: change
        assert_eq!(emu.settings().font_size, ReadSize::ExtraLarge);
        emu.press(Button::Up); // physical side minus
        assert_eq!(emu.settings().font_size, ReadSize::Large);
        emu.press(Button::Down); // physical side plus
        assert_eq!(emu.settings().font_size, ReadSize::ExtraLarge);
        emu.press(Button::Right); // remapped logical Back
        assert_eq!(emu.activity(), "home");
    }
}

#[test]
fn display_control_labels_fit_both_profiles_and_orientations() {
    let mut cases = Vec::new();
    for image_tones in ImageTones::ALL {
        cases.push((
            Settings {
                image_tones,
                ..Settings::default()
            },
            3,
            "Images",
            image_tones.label(),
        ));
    }
    for refresh_frequency in RefreshFrequency::ALL {
        cases.push((
            Settings {
                refresh_frequency,
                ..Settings::default()
            },
            4,
            "Clean screen",
            refresh_frequency.label(),
        ));
    }
    for inactivity_timeout in InactivityTimeout::ALL {
        cases.push((
            Settings {
                inactivity_timeout,
                ..Settings::default()
            },
            5,
            "Auto sleep",
            inactivity_timeout.label(),
        ));
    }
    for light_sleep_delay in LightSleepDelay::ALL {
        cases.push((
            Settings {
                light_sleep_delay,
                ..Settings::default()
            },
            6,
            "Light sleep",
            light_sleep_delay.label(),
        ));
    }
    for predecode_books in [false, true] {
        cases.push((
            Settings {
                predecode_books,
                ..Settings::default()
            },
            7,
            "Pre-decode books",
            if predecode_books { "On" } else { "Off" },
        ));
    }
    for text_antialias in [false, true] {
        cases.push((
            Settings {
                text_antialias,
                ..Settings::default()
            },
            2,
            "Text smoothing",
            if text_antialias { "On" } else { "Off" },
        ));
    }

    for (settings, moves, label, value) in cases {
        for profile in [DeviceProfile::x3(), DeviceProfile::x4()] {
            let storage = MemoryStorage::new();
            storage.seed(SETTINGS_PATH, &settings.encode());
            let mut emu = Emulator::with_storage(profile, Box::new(storage));
            open_settings(&mut emu);
            for _ in 0..moves {
                emu.press(Button::Right);
            }
            for rotation in [Rotation::Portrait, Rotation::LandscapeCcw] {
                emu.set_rotation(rotation);
                assert_scene_text_fits(&emu, label);
                assert_scene_text_fits(&emu, value);
                if moves < 4 {
                    assert_scene_text_fits(&emu, "Applies when a book opens.");
                }
                if moves == 2 {
                    assert_scene_text_fits(&emu, "Smoothing can make page turns slower.");
                } else if moves == 3 {
                    assert_scene_text_fits(&emu, "B&W modes make image pages faster.");
                }
            }
        }
    }
}

#[test]
fn main_settings_moves_cache_control_into_developer_screen() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_settings(&mut emu);
    assert!(scene_has_text(&emu, "Developer"));
    assert!(!scene_has_text(&emu, "Disable cache"));

    for _ in 0..8 {
        emu.press(Button::Right);
    }
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "developer");
    assert!(scene_has_text(&emu, "Warning: diagnostics only."));
    assert!(scene_has_text(
        &emu,
        "Disable cache forces EPUB re-decoding."
    ));
    assert!(scene_has_text(&emu, "Disable cache"));
    snapshot(&emu, "x4-developer-settings");
}

#[test]
fn existing_disable_cache_value_is_visible_and_still_persists() {
    let store = MemoryStorage::new();
    store.seed(
        SETTINGS_PATH,
        &Settings {
            disable_cache: true,
            ..Settings::default()
        }
        .encode(),
    );
    let mut emu = boot_on(store.clone());
    assert!(emu.settings().disable_cache);
    open_developer(&mut emu);
    assert!(scene_has_text(&emu, "On"));
    emu.press(Button::Confirm);
    assert!(!emu.settings().disable_cache);
    drop(emu);

    let mut rebooted = boot_on(store);
    assert!(!rebooted.settings().disable_cache, "toggle survives reboot");
    open_developer(&mut rebooted);
    assert!(scene_has_text(&rebooted, "Off"));
}

#[test]
fn wizard_assigns_all_roles_and_saves() {
    let mut emu = Emulator::new(DeviceProfile::x4());
    open_wizard(&mut emu);
    snapshot(&emu, "x4-remap-start");
    assert!(scene_has_text(&emu, "Reset"));
    assert!(scene_has_text(&emu, "Cancel"));
    // Assign roles Back, Confirm, Left, Right to physical presses in
    // reverse physical order: Right, Left, Confirm, Back.
    emu.press(Button::Right);
    assert!(scene_has_sheet_text(&emu, "Back"));
    snapshot(&emu, "x4-remap-confirm");
    emu.press(Button::Left);
    assert!(scene_has_sheet_text(&emu, "Confirm"));
    snapshot(&emu, "x4-remap-left");
    emu.press(Button::Confirm);
    assert!(scene_has_sheet_text(&emu, "Left"));
    snapshot(&emu, "x4-remap-right");
    emu.press(Button::Back);
    // Wizard commits and pops back to Settings.
    assert_eq!(emu.activity(), "settings");
    assert_eq!(emu.settings().front_buttons, reversed());
    snapshot(&emu, "x4-settings-remapped");
}

fn scene_has_text(emu: &Emulator, needle: &str) -> bool {
    emu.scene()
        .iter()
        .any(|element| matches!(element, Element::Text { text, .. } if text == needle))
}

fn scene_has_sheet_text(emu: &Emulator, needle: &str) -> bool {
    let (_, height) = emu.screen_size();
    emu.scene().iter().any(
        |element| matches!(element, Element::Text { text, y, .. } if text == needle && *y > height as i32 - 100),
    )
}

fn assert_scene_text_fits(emu: &Emulator, needle: &str) {
    let (font, weight, align, x) = emu
        .scene()
        .iter()
        .find_map(|element| match element {
            Element::Text {
                text,
                font,
                weight,
                align,
                x,
                ..
            } if text == needle => Some((*font, *weight, *align, *x)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing text {needle:?}"));
    let width = text_width(font, weight, needle) as i32;
    let (left, right) = match align {
        Align::Left => (x, x + width),
        Align::Center => (x - width / 2, x + (width + 1) / 2),
        Align::Right => (x - width, x),
    };
    let (screen_width, _) = emu.screen_size();
    assert!(
        left >= 0 && right <= screen_width as i32,
        "{needle:?} spans {left}..{right} on {screen_width}px"
    );
}

#[test]
fn remap_side_actions_fit_both_profiles_and_orientations() {
    for mut emu in [
        Emulator::new(DeviceProfile::x3()),
        Emulator::new(DeviceProfile::x4()),
    ] {
        open_wizard(&mut emu);
        for rotation in [Rotation::Portrait, Rotation::LandscapeCcw] {
            emu.set_rotation(rotation);
            let (width, height) = emu.screen_size();
            for label in ["Reset", "Cancel"] {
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
                        } if text == label => Some((*font, *weight, *x, *y)),
                        _ => None,
                    })
                    .expect("side action label");
                let half = text_width(font, weight, label) as i32 / 2;
                assert!(x - half >= 0 && x + half < width as i32);
                assert!(y >= 0 && y < height as i32);
            }
        }
    }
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
fn library_hold_hint_remains_truthful_after_remapping() {
    let store = MemoryStorage::new();
    store.seed(
        SETTINGS_PATH,
        &Settings {
            front_buttons: reversed(),
            ..Settings::default()
        }
        .encode(),
    );
    for i in 0..30 {
        store.seed(&format!("/book-{i:02}.txt"), b"x");
    }
    let mut emu = boot_on(store.clone());
    emu.finish_boot();
    emu.press(Button::Left); // mapped Confirm -> Library

    assert!(scene_has_text(&emu, "Hold Up/Down: page"));
    assert!(scene_has_sheet_text(&emu, "Up"));
    assert!(scene_has_sheet_text(&emu, "Down"));
    emu.long_press(Button::Back); // mapped Down -> next page
    emu.press(Button::Left); // mapped Confirm -> selected book
    assert_eq!(emu.activity(), "reader");
    assert_eq!(
        String::from_utf8(store.file(RECENT_PATH).expect("recent")).expect("utf-8"),
        "/book-14.txt\n"
    );
}

#[test]
fn retry_label_and_action_follow_button_remapping() {
    let store = MemoryStorage::new();
    store.seed(
        SETTINGS_PATH,
        &Settings {
            front_buttons: reversed(),
            ..Settings::default()
        }
        .encode(),
    );
    store.seed("/book.txt", b"Readable after retry.");
    let mut emu = boot_on(store.clone());
    emu.finish_boot();
    emu.press(Button::Left); // mapped Confirm -> Library
    store.delete("/book.txt");
    emu.press(Button::Left); // mapped Confirm -> stale listed book

    assert_eq!(emu.activity(), "reader");
    assert!(scene_has_sheet_text(&emu, "Retry"));
    assert!(!scene_has_sheet_text(&emu, "Menu"));
    assert!(!scene_has_sheet_text(&emu, "Prev"));
    assert!(!scene_has_sheet_text(&emu, "Next"));

    store.seed("/book.txt", b"Readable after retry.");
    emu.press(Button::Left); // mapped Confirm -> Retry
    assert_eq!(emu.activity(), "reader");
    assert!(scene_has_text(&emu, "Readable after retry."));
    assert!(!scene_has_sheet_text(&emu, "Retry"));
}

#[test]
fn settings_survive_a_reboot_through_the_store() {
    let store = MemoryStorage::new();

    let mut first = boot_on(store.clone());
    open_settings(&mut first);
    first.press(Button::Right); // Font size
    first.press(Button::Right); // Text smoothing
    first.press(Button::Right); // Images
    first.press(Button::Right); // Clean screen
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
    let store = MemoryStorage::new();
    store.seed(SETTINGS_PATH, &[0xDE, 0xAD, 0xBE, 0xEF, 0x42]);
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

/// One activity navigation: into a child screen from Home (a Push), or back out
/// of it (a Pop). Both count toward the ghost-clearing streak now that cursor
/// moves are quiet, so navigations are what drive the escalation.
fn navigate_once(emu: &mut Emulator) {
    if emu.activity() == "home" {
        emu.press(Button::Confirm); // Home -> Library (Push)
    } else {
        emu.press(Button::Back); // child -> Home (Pop)
    }
}

/// Drive navigations until the refresh-frequency escalation fires, leaving the
/// counting streak freshly reset to 0 for the assertions that follow.
fn drain_to_full(emu: &mut Emulator) {
    for _ in 0..12 {
        if emu.last_refresh() == Some(RefreshMode::Full) {
            return;
        }
        navigate_once(emu);
    }
    panic!("never hit the every-N full refresh");
}

#[test]
fn nth_consecutive_navigation_escalates_to_full() {
    // Refresh frequency 5: every 5th consecutive *counting* refresh escalates
    // to a FULL flash, then the streak restarts. Navigations (activity changes,
    // and page turns / directory changes elsewhere) count; the escalation is
    // Full, not a Half scrub, because on the X3 only Full clears the residue
    // the FAST turbo waveform builds up (hardware-observed).
    let mut emu = boot_with(Settings {
        refresh_frequency: RefreshFrequency::Every5,
        ..Settings::default()
    });
    emu.finish_boot();
    drain_to_full(&mut emu);

    for round in 0..2 {
        for i in 0..4 {
            navigate_once(&mut emu);
            assert_eq!(
                emu.last_refresh(),
                Some(RefreshMode::Fast),
                "round {round}, navigation {i} should stay fast"
            );
        }
        navigate_once(&mut emu);
        assert_eq!(
            emu.last_refresh(),
            Some(RefreshMode::Full),
            "round {round}: 5th consecutive navigation must full-flash"
        );
    }
}

#[test]
fn cursor_moves_never_escalate() {
    // Highlight moves within a menu are quiet: however many you make, each
    // presents a Fast and none advances the ghost-clearing streak, so the
    // full flash never fires from scrolling alone. (This is the whole point of
    // the quiet tier — scrolling shouldn't burn the refresh budget.)
    let mut emu = boot_with(Settings {
        refresh_frequency: RefreshFrequency::Every5,
        ..Settings::default()
    });
    emu.finish_boot(); // on Home; Down wraps within the menu, always repainting
    for i in 0..20 {
        emu.press(Button::Down);
        assert_eq!(emu.activity(), "home", "still scrolling the home menu");
        assert_eq!(
            emu.last_refresh(),
            Some(RefreshMode::Fast),
            "cursor move {i} must stay fast and never escalate"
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
