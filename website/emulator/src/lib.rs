//! The website's live emulator: the headless [`Emulator`] behind a
//! `wasm-bindgen` facade, so the page runs the same `ferris_core::App` the
//! firmware does, entirely in the visitor's browser.
//!
//! The core owns no clock (see `ferris-core`), so the page's JavaScript is
//! the shell: it completes the boot splash, sends the dwell heartbeat, feeds
//! the wall clock, applies the inactivity timeout, and pumps background
//! decoding between frames — the same roles `crates/ferris-emulator/src/main.rs`
//! plays with host threads.

use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{BatteryReading, Button, Clock, RefreshMode};
use wasm_bindgen::prelude::*;

mod library;

/// The emulated SD card: files the page fetched, seeded before boot so the
/// library lists them and settings persist for the session.
#[wasm_bindgen]
#[derive(Default)]
pub struct SdCard {
    store: MemoryStorage,
}

#[wasm_bindgen]
impl SdCard {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store `bytes` at the absolute card `path` (for example `/Book.epub`).
    pub fn put(&self, path: &str, bytes: &[u8]) {
        self.store.seed(path, bytes);
    }
}

/// One emulated Xteink X3, booted to its splash screen.
#[wasm_bindgen]
pub struct WebEmulator {
    emulator: Emulator,
}

#[wasm_bindgen]
impl WebEmulator {
    /// Boot an X3 against `card`. The boot splash is on screen until
    /// [`Self::finish_boot`]; the page waits the splash delay first, like the
    /// firmware shell does.
    #[wasm_bindgen(constructor)]
    pub fn new(card: SdCard) -> Self {
        let mut emulator = Emulator::with_storage(DeviceProfile::x3(), Box::new(card.store));
        // A plausible charge so the indicator matches a real device; the X3
        // gauge is the only source of readings, and the page has none.
        // Infallible: the X3 profile accepts battery readings.
        let _ = emulator.set_battery(BatteryReading {
            percent: 76,
            millivolts: 3900,
            milliamps: -120,
        });
        Self { emulator }
    }

    /// Complete the boot splash (the firmware's splash timeout).
    pub fn finish_boot(&mut self) {
        self.emulator.finish_boot();
    }

    /// One shell heartbeat — the periodic ticker the reader's autosave listens for.
    pub fn tick(&mut self) {
        self.emulator.tick();
    }

    /// Enter sleep because the configured inactivity timeout elapsed.
    pub fn sleep_for_inactivity(&mut self) {
        self.emulator.sleep_for_inactivity();
    }

    /// Press and release the named physical button (`back`, `confirm`,
    /// `left`, `right`, `up`, `down`, `power`). Returns false for an unknown
    /// name, which leaves the device untouched.
    pub fn press(&mut self, button: &str) -> bool {
        let Ok(button) = button.parse::<Button>() else {
            return false;
        };
        self.emulator.press(button);
        true
    }

    /// Long-press the named physical button; see [`Self::press`].
    pub fn long_press(&mut self, button: &str) -> bool {
        let Ok(button) = button.parse::<Button>() else {
            return false;
        };
        self.emulator.long_press(button);
        true
    }

    /// From the home screen, open the library and confirm its `index`-th
    /// entry (the library lists names case-insensitively), so the demo can
    /// start on a book page instead of a menu.
    pub fn open_library_entry(&mut self, index: u32) {
        self.emulator.press(Button::Confirm);
        for _ in 0..index {
            self.emulator.press(Button::Down);
        }
        self.emulator.press(Button::Confirm);
    }

    /// Write a visitor's own book onto the running card's root, where the
    /// library lists it; nothing leaves the browser. Returns whether the card
    /// accepted it.
    pub fn add_book(&mut self, path: &str, bytes: &[u8]) -> bool {
        self.emulator.storage().write_file(path, bytes).is_ok()
    }

    /// Open a root book by path from any screen: back out to Home, enter the
    /// library, and confirm its row. False (with the device left where it
    /// was) if the library would not list that path.
    pub fn open_book(&mut self, path: &str) -> bool {
        let Some(row) = library::root_row(self.emulator.storage(), path) else {
            return false;
        };
        // Back pops one screen per press; the stack is shallow (reader →
        // library → home), so a bounded run always reaches Home.
        for _ in 0..8 {
            if self.emulator.activity() == "home" {
                break;
            }
            self.emulator.press(Button::Back);
        }
        self.open_library_entry(row);
        true
    }

    /// Whether the visible screen carries `text` — the page's way to confirm
    /// the reader landed on the book it asked for.
    pub fn screen_shows(&self, text: &str) -> bool {
        self.emulator.scene().iter().any(|element| {
            matches!(element, ferris_core::render::Element::Text { text: shown, .. } if shown.contains(text))
        })
    }

    /// Feed the wall clock (the X3's RTC), unless the user set the clock in
    /// Settings this session — that value sticks, as on a device whose chip
    /// was written. Returns whether the reading was applied.
    pub fn set_clock(&mut self, hour: u8, minute: u8) -> bool {
        if self.emulator.clock_overridden() {
            return false;
        }
        let Some(clock) = Clock::new(hour, minute) else {
            return false;
        };
        self.emulator.set_clock(clock).is_ok()
    }

    /// Run one bounded slice of background work (decoding an open EPUB).
    /// Returns whether more remains, so the page can yield between slices.
    pub fn step_background(&mut self) -> bool {
        self.emulator.step_background()
    }

    pub fn has_background_work(&self) -> bool {
        self.emulator.has_background_work()
    }

    /// Configured auto-sleep delay in milliseconds; `None` when off. Read on
    /// every check so a change in Settings applies immediately.
    pub fn inactivity_timeout_ms(&self) -> Option<f64> {
        self.emulator
            .settings()
            .inactivity_timeout
            .milliseconds()
            .map(|ms| ms as f64)
    }

    pub fn is_sleeping(&self) -> bool {
        self.emulator.is_sleeping()
    }

    /// Name of the screen currently showing (`home`, `library`, `reader`, ...).
    pub fn activity(&self) -> String {
        self.emulator.activity().to_owned()
    }

    /// Refresh mode of the most recent panel update, lowercase; empty before
    /// the first frame.
    pub fn last_refresh(&self) -> String {
        match self.emulator.last_refresh() {
            Some(RefreshMode::Full) => "full",
            Some(RefreshMode::Half) => "half",
            Some(RefreshMode::Fast) => "fast",
            None => "",
        }
        .to_owned()
    }

    /// Number of frames presented so far — a cheap change detector, so the
    /// page only re-reads pixels after the panel actually updated.
    pub fn frame_count(&self) -> u32 {
        // Frames are bounded by the session's presses; u32 is not reachable.
        self.emulator.frames().len() as u32
    }

    pub fn width(&self) -> u32 {
        self.emulator.screen_size().0
    }

    pub fn height(&self) -> u32 {
        self.emulator.screen_size().1
    }

    /// The panel as the reader sees it, as opaque RGBA rows ready for an
    /// `ImageData`: black ink, the two gray tones a grayscale refresh leaves
    /// on glass, and white paper.
    pub fn frame_rgba(&self) -> Vec<u8> {
        let frame = self.emulator.gray_frame();
        let mut rgba = Vec::with_capacity(frame.pixels.len() * 4);
        for tone in frame.pixels {
            rgba.extend_from_slice(&[tone, tone, tone, 255]);
        }
        rgba
    }

    /// Whether the reader shows restored book content — text, or a decoded
    /// figure on an image-only page such as a cover — rather than the sliced
    /// open's empty page behind its progress banner.
    pub fn page_has_content(&self) -> bool {
        self.emulator.reader_page_state().is_some_and(|page| {
            page.restored && (page.text_present || page.images > page.missing_images)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The books the page seeds from the shared corpus (`testdata/books`), in
    /// the order the library lists their card names (case-insensitive);
    /// `emulator.js` maps the same files to the same names.
    const LIBRARY: &[(&str, &[u8])] = &[
        (
            "/Bottone - Induction Coils.epub",
            include_bytes!("../../../testdata/books/pg54221.epub"),
        ),
        (
            "/Collins - Radio Hand Book.epub",
            include_bytes!("../../../testdata/books/pg6934.epub"),
        ),
        (
            "/Einstein - Relativity.epub",
            include_bytes!("../../../testdata/books/pg30155-images.epub"),
        ),
        (
            "/McPherson - Chemistry.epub",
            include_bytes!("../../../testdata/books/pg20848.epub"),
        ),
    ];

    fn booted() -> WebEmulator {
        let card = SdCard::new();
        for (path, bytes) in LIBRARY {
            card.put(path, bytes);
        }
        let mut emulator = WebEmulator::new(card);
        emulator.finish_boot();
        emulator
    }

    /// Pump background decoding until content lands, collecting every refresh
    /// mode presented on the way.
    fn settle(emulator: &mut WebEmulator, modes: &mut Vec<String>) {
        while !emulator.page_has_content() && emulator.step_background() {
            modes.push(emulator.last_refresh());
        }
        modes.push(emulator.last_refresh());
    }

    #[test]
    fn every_bundled_book_opens_to_content() {
        let mut emulator = booted();
        assert_eq!(emulator.activity(), "home");
        assert!(emulator.press("confirm"));
        assert_eq!(emulator.activity(), "library");
        let mut modes = Vec::new();

        for (index, (path, _)) in LIBRARY.iter().enumerate() {
            let before = emulator.frame_count();
            assert!(emulator.press("confirm"));
            assert_eq!(emulator.activity(), "reader", "{path}");
            settle(&mut emulator, &mut modes);
            assert!(emulator.page_has_content(), "{path} never showed content");
            assert!(emulator.frame_count() > before, "{path} presented no frame");
            assert!(emulator.press("back"));
            assert_eq!(emulator.activity(), "library", "{path}");
            if index + 1 < LIBRARY.len() {
                assert!(emulator.press("down"));
            }
        }
        // Sliced opens land their first content on quiet Fast updates (the
        // Full flash belongs to wake, see `inactivity_sleep_wakes_on_power`).
        assert!(modes.iter().all(|mode| mode == "fast"), "{modes:?}");
    }

    #[test]
    fn open_library_entry_lands_in_the_reader_from_home() {
        let mut emulator = booted();
        let mut modes = Vec::new();
        // The page opens the physics book: third entry in library order.
        emulator.open_library_entry(2);
        assert_eq!(emulator.activity(), "reader");
        settle(&mut emulator, &mut modes);
        assert!(emulator.page_has_content());
    }

    const TORTURE: &[u8] = include_bytes!("../../../testdata/books/test_tables_torture.epub");

    #[test]
    fn a_book_added_at_runtime_opens_from_the_reader_by_path() {
        let mut emulator = booted();
        let mut modes = Vec::new();
        emulator.open_library_entry(2);
        assert_eq!(emulator.activity(), "reader");
        // Two copies bracketing the bundled names: the row lookup must pick
        // the one asked for, not merely some torture fixture.
        assert!(emulator.add_book("/Aaa torture.epub", TORTURE));
        assert!(emulator.add_book("/Zzz torture.epub", TORTURE));
        assert!(emulator.open_book("/Zzz torture.epub"));
        assert_eq!(emulator.activity(), "reader");
        settle(&mut emulator, &mut modes);
        assert!(emulator.screen_shows("Table Layout Torture Test"));
        assert!(emulator.open_book("/Einstein - Relativity.epub"));
        settle(&mut emulator, &mut modes);
        assert!(emulator.screen_shows("Relativity"));
        assert!(!emulator.screen_shows("Torture"));
    }

    #[test]
    fn opening_an_unlisted_path_leaves_the_screen_alone() {
        let mut emulator = booted();
        assert!(!emulator.open_book("/photo.jpg"));
        assert!(!emulator.open_book("/missing.epub"));
        assert_eq!(emulator.activity(), "home");
    }

    #[test]
    fn frame_is_opaque_rgba_of_the_x3_panel() {
        let emulator = booted();
        let rgba = emulator.frame_rgba();
        assert_eq!((emulator.width(), emulator.height()), (528, 792));
        assert_eq!(rgba.len(), 528 * 792 * 4);
        assert!(rgba
            .chunks(4)
            .all(|px| px[3] == 255 && px[0] == px[1] && px[1] == px[2]));
        assert!(
            rgba.chunks(4).any(|px| px[0] == 0),
            "no ink on the home screen"
        );
        assert_eq!(emulator.last_refresh(), "fast", "home after the splash");
    }

    #[test]
    fn heartbeat_tick_presents_nothing_on_an_idle_screen() {
        let mut emulator = booted();
        let frames = emulator.frame_count();
        emulator.tick();
        assert_eq!(emulator.frame_count(), frames);
        assert_eq!(emulator.activity(), "home");
    }

    #[test]
    fn long_press_on_a_valid_button_is_delivered() {
        let mut emulator = booted();
        assert!(emulator.long_press("power"));
        assert!(emulator.is_sleeping(), "long Power powers the device off");
    }

    #[test]
    fn inactivity_timeout_follows_the_saved_settings() {
        let card = SdCard::new();
        card.put(
            ferris_core::state_paths::SETTINGS_PATH,
            &ferris_core::Settings {
                inactivity_timeout: ferris_core::settings::InactivityTimeout::Minutes5,
                ..ferris_core::Settings::default()
            }
            .encode(),
        );
        let emulator = WebEmulator::new(card);
        assert_eq!(emulator.inactivity_timeout_ms(), Some(300_000.0));
    }

    #[test]
    fn host_clock_stops_once_the_user_sets_the_time() {
        let mut emulator = booted();
        assert!(emulator.set_clock(13, 37));
        // Home → Settings (third row) → "Set clock" (last row) → commit hour, then minute.
        for button in ["down", "down", "confirm"] {
            assert!(emulator.press(button));
        }
        assert_eq!(emulator.activity(), "settings");
        for _ in 0..9 {
            assert!(emulator.press("right"));
        }
        for _ in 0..3 {
            assert!(emulator.press("confirm"));
        }
        assert_eq!(
            emulator.activity(),
            "settings",
            "commit returns to settings"
        );
        assert!(
            !emulator.set_clock(1, 2),
            "a set time is not overwritten by the host"
        );
    }

    #[test]
    fn unknown_button_names_are_rejected_without_input() {
        let mut emulator = booted();
        let frames = emulator.frame_count();
        assert!(!emulator.press("middle"));
        assert!(!emulator.long_press(""));
        assert_eq!(emulator.frame_count(), frames);
        assert_eq!(emulator.activity(), "home");
    }

    #[test]
    fn inactivity_sleep_wakes_on_power() {
        let mut emulator = booted();
        assert_eq!(emulator.inactivity_timeout_ms(), None);
        emulator.sleep_for_inactivity();
        assert!(emulator.is_sleeping());
        assert!(emulator.press("power"));
        assert!(!emulator.is_sleeping());
        assert_eq!(
            emulator.last_refresh(),
            "full",
            "waking repaints with a flash"
        );
    }

    #[test]
    fn wall_clock_readings_apply_only_when_valid() {
        let mut emulator = booted();
        assert!(emulator.set_clock(13, 37));
        assert!(!emulator.set_clock(24, 0), "invalid hour");
        assert!(!emulator.set_clock(0, 60), "invalid minute");
    }
}
