//! Bring-up for the shared-SPI device cluster: the e-ink display and the
//! SD card sit on one SPI bus (SCLK GPIO8, MOSI GPIO10, MISO GPIO7 —
//! freeink-sdk `BoardConfig.h`), distinguished only by chip-select
//! (display GPIO21, SD GPIO12). This module owns that sharing story so
//! `main.rs` stays a wiring list.
//!
//! The bus is the async, DMA-backed `Spi<Async>` behind an embassy mutex
//! (#41): the SD card takes an `embassy-embedded-hal` `SpiDeviceWithConfig`
//! over it (25 MHz default / 40 MHz high-speed, applied per transaction),
//! the panel locks it raw per burst and applies its controller's SPI config
//! (its DC framing needs mid-transaction GPIO writes the `SpiDevice` model
//! can't express).
//!
//! Order matters: the display initializes first and its CS ends
//! deselected (high), so the panel can't drive shared MISO during the SD
//! acquire (which runs at the SD spec's sub-400kHz init rate before the
//! card switches to full speed).

use esp_hal::gpio::{Input, Output};

use ferris_hal::{
    BusyHook, DeviceModel, EinkPanel, GrayPlane, PackedFrame, PanelGeometry, RefreshMode,
    SleepingPanel,
};

use crate::panel::{
    PanelError, SleepingSsd1677X4Panel, SleepingUc8253X3Panel, Ssd1677X4Panel, Uc8253X3Panel,
};
use crate::sdfs::{SdFs, SharedSpiBus};

/// The devices living on the shared SPI bus.
pub struct Board<'d> {
    pub panel: DevicePanel<'d>,
    pub storage: SdFs,
}

pub enum DevicePanel<'d> {
    X3(Uc8253X3Panel<'d>),
    X4(Ssd1677X4Panel<'d>),
}

pub enum SleepingDevicePanel<'d> {
    X3(SleepingUc8253X3Panel<'d>),
    X4(SleepingSsd1677X4Panel<'d>),
}

impl<'d> EinkPanel for DevicePanel<'d> {
    type Error = PanelError;
    type Sleeping = SleepingDevicePanel<'d>;

    fn geometry(&self) -> PanelGeometry {
        match self {
            Self::X3(panel) => panel.geometry(),
            Self::X4(panel) => panel.geometry(),
        }
    }

    async fn push_frame(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
    ) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.push_frame(frame, mode).await,
            Self::X4(panel) => panel.push_frame(frame, mode).await,
        }
    }

    async fn trigger_frame(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
    ) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.trigger_frame(frame, mode).await,
            Self::X4(panel) => panel.trigger_frame(frame, mode).await,
        }
    }

    async fn finish_frame(&mut self) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.finish_frame().await,
            Self::X4(panel) => panel.finish_frame().await,
        }
    }

    async fn push_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        overlap: BusyHook<'_>,
    ) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.push_frame_overlapping(frame, mode, overlap).await,
            Self::X4(panel) => panel.push_frame_overlapping(frame, mode, overlap).await,
        }
    }

    async fn clean_frame(&mut self, frame: PackedFrame<'_>) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.clean_frame(frame).await,
            Self::X4(panel) => panel.clean_frame(frame).await,
        }
    }

    async fn clean_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        overlap: BusyHook<'_>,
    ) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.clean_frame_overlapping(frame, overlap).await,
            Self::X4(panel) => panel.clean_frame_overlapping(frame, overlap).await,
        }
    }

    async fn push_gray_plane(
        &mut self,
        plane: GrayPlane,
        frame: PackedFrame<'_>,
    ) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.push_gray_plane(plane, frame).await,
            Self::X4(panel) => panel.push_gray_plane(plane, frame).await,
        }
    }

    async fn refresh_gray(&mut self) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.refresh_gray().await,
            Self::X4(panel) => panel.refresh_gray().await,
        }
    }

    async fn rebase_gray(&mut self, frame: PackedFrame<'_>) -> Result<(), Self::Error> {
        match self {
            Self::X3(panel) => panel.rebase_gray(frame).await,
            Self::X4(panel) => panel.rebase_gray(frame).await,
        }
    }

    async fn deep_sleep(self) -> Result<Self::Sleeping, Self::Error> {
        match self {
            Self::X3(panel) => panel.deep_sleep().await.map(SleepingDevicePanel::X3),
            Self::X4(panel) => panel.deep_sleep().await.map(SleepingDevicePanel::X4),
        }
    }
}

impl<'d> SleepingPanel for SleepingDevicePanel<'d> {
    type Error = PanelError;
    type Awake = DevicePanel<'d>;

    async fn wake(self) -> Result<Self::Awake, Self::Error> {
        match self {
            Self::X3(panel) => panel.wake().await.map(DevicePanel::X3),
            Self::X4(panel) => panel.wake().await.map(DevicePanel::X4),
        }
    }
}

/// Bring up display then SD card on the shared bus. A missing/broken SD
/// card is not an error — the storage reports `NotAvailable` per
/// operation and the UI shows "No SD card" (a failed *panel* is fatal:
/// there is no UI without it).
pub async fn init(
    model: DeviceModel,
    bus: &'static SharedSpiBus,
    display_cs: Output<'static>,
    display_dc: Output<'static>,
    display_rst: Output<'static>,
    display_busy: Input<'static>,
    sd_cs: Output<'static>,
) -> Result<Board<'static>, PanelError> {
    let panel = match model {
        DeviceModel::X3 => DevicePanel::X3(
            Uc8253X3Panel::new(bus, display_cs, display_dc, display_rst, display_busy).await?,
        ),
        DeviceModel::X4 => DevicePanel::X4(
            Ssd1677X4Panel::new(bus, display_cs, display_dc, display_rst, display_busy).await?,
        ),
    };
    let storage = SdFs::init(bus, sd_cs).await;
    Ok(Board { panel, storage })
}
