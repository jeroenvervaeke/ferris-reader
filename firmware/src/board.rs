//! Bring-up for the shared-SPI device cluster: the UC8253 display and the
//! SD card sit on one SPI bus (SCLK GPIO8, MOSI GPIO10, MISO GPIO7 —
//! freeink-sdk `BoardConfig.h`), distinguished only by chip-select
//! (display GPIO21, SD GPIO12). This module owns that sharing story so
//! `main.rs` stays a wiring list.
//!
//! Order matters: the display initializes first and its CS ends
//! deselected (high), so the panel can't drive shared MISO during the SD
//! probe — the same trick as the C++ `SDCardManager::begin()`. The SD
//! acquire runs with the bus dropped to 400kHz (SD spec init range), then
//! the bus returns to 16MHz for both devices (SD SPI mode allows 25MHz;
//! the display driver's default is 16).

use core::cell::RefCell;

use embedded_hal_bus::spi::RefCellDevice;
use embedded_sdmmc::SdCard;
use esp_hal::delay::Delay;
use esp_hal::gpio::{Input, Output};
use esp_hal::spi::master::{Config, Spi};
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_hal::Blocking;
use esp_println::println;

use crate::panel::{PanelError, Uc8253X3Panel};
use crate::sd::SdStorage;

/// The shared bus rate both devices run at after bring-up.
const BUS_MHZ: u32 = 16;
/// SD cards must be acquired below 400kHz (SD physical spec).
const SD_INIT_KHZ: u32 = 400;

/// The devices living on the shared SPI bus.
pub struct Board<'d> {
    pub panel: Uc8253X3Panel<'d>,
    pub storage: SdStorage<'d>,
}

/// Bring up display then SD card on the shared bus. A missing/broken SD
/// card is not an error — the storage reports `NotAvailable` per
/// operation and the UI shows "No SD card" (a failed *panel* is fatal:
/// there is no UI without it).
pub async fn init<'d>(
    bus: &'d RefCell<Spi<'d, Blocking>>,
    display_cs: Output<'d>,
    display_dc: Output<'d>,
    display_rst: Output<'d>,
    display_busy: Input<'d>,
    sd_cs: Output<'d>,
) -> Result<Board<'d>, PanelError> {
    let panel = Uc8253X3Panel::new(bus, display_cs, display_dc, display_rst, display_busy).await?;

    let delay = Delay::new();
    // Infallible: esp-hal `Output::set_high` cannot fail (Error = Infallible).
    let sd_device = RefCellDevice::new(bus, sd_cs, delay).expect("CS set_high is infallible");
    let card = SdCard::new(sd_device, delay);

    apply_bus_rate(bus, Rate::from_khz(SD_INIT_KHZ));
    // Forces the acquire handshake now, at the legal init speed; the
    // outcome is informational (embedded-sdmmc re-tries on first use, and
    // every storage op maps a dead card to NotAvailable).
    match card.num_bytes() {
        Ok(bytes) => println!("[SD] card acquired: {} MiB", bytes / (1024 * 1024)),
        Err(e) => println!("[SD] no card: {e:?}"),
    }
    apply_bus_rate(bus, Rate::from_mhz(BUS_MHZ));

    Ok(Board {
        panel,
        storage: SdStorage::new(card),
    })
}

fn apply_bus_rate(bus: &RefCell<Spi<'_, Blocking>>, rate: Rate) {
    let config = Config::default().with_frequency(rate).with_mode(Mode::_0);
    // Infallible in practice: both rates are fixed, supported constants.
    bus.borrow_mut()
        .apply_config(&config)
        .expect("supported SPI config");
}
