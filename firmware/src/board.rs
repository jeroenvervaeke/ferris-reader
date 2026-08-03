//! Bring-up for the shared-SPI device cluster: the UC8253 display and the
//! SD card sit on one SPI bus (SCLK GPIO8, MOSI GPIO10, MISO GPIO7 —
//! freeink-sdk `BoardConfig.h`), distinguished only by chip-select
//! (display GPIO21, SD GPIO12). This module owns that sharing story so
//! `main.rs` stays a wiring list.
//!
//! The bus is the async, DMA-backed `Spi<Async>` behind an embassy mutex
//! (#41): the SD card takes an `embassy-embedded-hal` `SpiDeviceWithConfig`
//! over it (25 MHz default / 40 MHz high-speed, applied per transaction),
//! the panel locks it raw per burst and applies its own 16 MHz config (its DC framing needs
//! mid-transaction GPIO writes the `SpiDevice` model can't express).
//!
//! Order matters: the display initializes first and its CS ends
//! deselected (high), so the panel can't drive shared MISO during the SD
//! acquire (which runs at the SD spec's sub-400kHz init rate before the
//! card switches to full speed).

use esp_hal::gpio::{Input, Output};

use crate::panel::{PanelError, Uc8253X3Panel};
use crate::sdfs::{SdFs, SharedSpiBus};

/// The devices living on the shared SPI bus.
pub struct Board<'d> {
    pub panel: Uc8253X3Panel<'d>,
    pub storage: SdFs,
}

/// Bring up display then SD card on the shared bus. A missing/broken SD
/// card is not an error — the storage reports `NotAvailable` per
/// operation and the UI shows "No SD card" (a failed *panel* is fatal:
/// there is no UI without it).
pub async fn init(
    bus: &'static SharedSpiBus,
    display_cs: Output<'static>,
    display_dc: Output<'static>,
    display_rst: Output<'static>,
    display_busy: Input<'static>,
    sd_cs: Output<'static>,
) -> Result<Board<'static>, PanelError> {
    let panel = Uc8253X3Panel::new(bus, display_cs, display_dc, display_rst, display_busy).await?;
    let storage = SdFs::init(bus, sd_cs).await;
    Ok(Board { panel, storage })
}
