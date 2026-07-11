//! Settings persistence: the blob lives in raw flash at a fixed offset.
//!
//! The C++ firmware keeps settings in NVS; here the blob is small and
//! self-validating (magic + version + CRC, see `ferris-core::settings`), so
//! a whole NVS key-value layer would buy nothing. The blob sits at the
//! start of the `nvs` partition of espflash's default partition table
//! (0x9000..0xF000 — this firmware is flashed with plain `espflash flash`,
//! and nothing else uses that region: no Wi-Fi, no IDF NVS). The app image
//! starts at 0x10000, safely clear of it.
//!
//! Torn-write behaviour: a save is a 4KB sector erase + write, so a power
//! cut mid-save invalidates the CRC and the next boot falls back to
//! defaults. Acceptable for two user preferences; revisit (A/B slots)
//! if the blob ever carries anything painful to lose.

use embedded_storage::{ReadStorage, Storage};
use esp_println::println;
use ferris_hal::SettingsStore;

/// Start of espflash's default `nvs` partition.
const SETTINGS_FLASH_OFFSET: u32 = 0x9000;

pub struct FlashSettingsStore {
    flash: esp_storage::FlashStorage<'static>,
}

impl FlashSettingsStore {
    pub fn new(flash: esp_storage::FlashStorage<'static>) -> Self {
        Self { flash }
    }
}

impl SettingsStore for FlashSettingsStore {
    fn load(&mut self, buf: &mut [u8]) -> Option<usize> {
        match self.flash.read(SETTINGS_FLASH_OFFSET, buf) {
            // Erased flash (0xFF) fails the schema's magic check downstream,
            // so a fresh device cleanly boots with defaults.
            Ok(()) => Some(buf.len()),
            Err(e) => {
                println!("[SETTINGS] flash read failed: {e:?}");
                None
            }
        }
    }

    fn save(&mut self, bytes: &[u8]) {
        // Storage::write read-modify-writes the containing 4KB sector and
        // briefly suspends the flash cache; esp-storage guards it with a
        // critical section. Only runs on an actual settings change.
        match self.flash.write(SETTINGS_FLASH_OFFSET, bytes) {
            Ok(()) => println!("[SETTINGS] saved {} bytes", bytes.len()),
            Err(e) => println!("[SETTINGS] flash write failed: {e:?}"),
        }
    }
}
