//! SSD1677 e-ink driver for the Xteink X4 (800x480).
//!
//! Ported from freeink-sdk `Ssd1677Driver.cpp` at
//! f611d71d8e860bb4ae50246e2e18b7985e1719ea: stock X4 init/update sequences,
//! dual-RAM differential refresh, custom grayscale/revert LUTs, and active-HIGH
//! BUSY. Ferris keeps one framebuffer, so both controller RAM planes are
//! re-synced after each base refresh.

use esp_hal::gpio::{Input, Output};
use esp_println::println;
use ferris_hal::{
    BusyHook, DeviceModel, EinkPanel, GrayPlane, PackedFrame, PanelGeometry, RefreshMode,
    SleepingPanel,
};

use super::bus::{EpdBus, PanelError, PanelResult};

const GEOMETRY: PanelGeometry = DeviceModel::X4.geometry();

const CMD_DRIVER_OUTPUT_CONTROL: u8 = 0x01;
const CMD_GATE_VOLTAGE: u8 = 0x03;
const CMD_SOURCE_VOLTAGE: u8 = 0x04;
const CMD_BOOSTER_SOFT_START: u8 = 0x0C;
const CMD_DEEP_SLEEP: u8 = 0x10;
const CMD_DATA_ENTRY_MODE: u8 = 0x11;
const CMD_SOFT_RESET: u8 = 0x12;
const CMD_TEMP_SENSOR_CONTROL: u8 = 0x18;
const CMD_WRITE_TEMP: u8 = 0x1A;
const CMD_MASTER_ACTIVATION: u8 = 0x20;
const CMD_DISPLAY_UPDATE_CTRL1: u8 = 0x21;
const CMD_DISPLAY_UPDATE_CTRL2: u8 = 0x22;
const CMD_WRITE_RAM_BW: u8 = 0x24;
const CMD_WRITE_RAM_RED: u8 = 0x26;
const CMD_WRITE_VCOM: u8 = 0x2C;
const CMD_WRITE_LUT: u8 = 0x32;
const CMD_BORDER_WAVEFORM: u8 = 0x3C;
const CMD_SET_RAM_X_RANGE: u8 = 0x44;
const CMD_SET_RAM_Y_RANGE: u8 = 0x45;
const CMD_AUTO_WRITE_BW_RAM: u8 = 0x46;
const CMD_AUTO_WRITE_RED_RAM: u8 = 0x47;
const CMD_SET_RAM_X_COUNTER: u8 = 0x4E;
const CMD_SET_RAM_Y_COUNTER: u8 = 0x4F;

const CTRL1_NORMAL: u8 = 0x00;
const CTRL1_BYPASS_RED: u8 = 0x40;
const BORDER_INIT: u8 = 0x80;
const BORDER_REFRESH: u8 = 0xC0;
const HALF_TEMP: u8 = 0x5A;
const SEQ_FULL: u8 = 0xF7;
const SEQ_HALF: u8 = 0xD7;
const SEQ_FAST: u8 = 0xFC;

#[derive(Clone, Copy)]
enum GrayState {
    Bw,
    Lsb,
    Active,
    ActiveLsb,
}

impl GrayState {
    const fn needs_revert(self) -> bool {
        matches!(self, Self::Active | Self::ActiveLsb)
    }

    const fn has_lsb(self) -> bool {
        matches!(self, Self::Lsb | Self::ActiveLsb)
    }

    const fn write_lsb(self) -> Self {
        if self.needs_revert() {
            Self::ActiveLsb
        } else {
            Self::Lsb
        }
    }
}

pub struct Ssd1677X4Panel<'d> {
    bus: EpdBus<'d>,
    is_screen_on: bool,
    needs_initial_full: bool,
    gray: GrayState,
}

pub struct SleepingSsd1677X4Panel<'d> {
    bus: EpdBus<'d>,
}

impl<'d> Ssd1677X4Panel<'d> {
    pub async fn new(
        bus: &'d crate::sdfs::SharedSpiBus,
        cs: Output<'d>,
        dc: Output<'d>,
        rst: Output<'d>,
        busy: Input<'d>,
    ) -> Result<Self, PanelError> {
        let panel = Self::bring_up(EpdBus::new(bus, cs, dc, rst, busy, DeviceModel::X4)).await?;
        println!(
            "[PANEL] SSD1677 initialized ({}x{})",
            GEOMETRY.width(),
            GEOMETRY.height()
        );
        Ok(panel)
    }

    async fn bring_up(bus: EpdBus<'d>) -> Result<Self, PanelError> {
        let mut panel = Self {
            bus,
            is_screen_on: false,
            needs_initial_full: true,
            gray: GrayState::Bw,
        };
        panel.bus.reset().await;
        panel.init_controller().await?;
        Ok(panel)
    }

    async fn init_controller(&mut self) -> PanelResult {
        self.bus.cmd(CMD_SOFT_RESET).await?;
        self.bus.wait_busy("X4_RESET").await?;
        self.bus.cmd_data(CMD_TEMP_SENSOR_CONTROL, &[0x80]).await?;
        self.bus
            .cmd_data(CMD_BOOSTER_SOFT_START, &[0xAE, 0xC7, 0xC3, 0xC0, 0x80])
            .await?;

        let height = (GEOMETRY.height() - 1) as u16;
        self.bus
            .cmd_data(
                CMD_DRIVER_OUTPUT_CONTROL,
                &[(height & 0xFF) as u8, (height >> 8) as u8, 0x02],
            )
            .await?;
        self.bus
            .cmd_data(CMD_BORDER_WAVEFORM, &[BORDER_INIT])
            .await?;
        self.set_ram_area().await?;
        self.bus.cmd_data(CMD_AUTO_WRITE_BW_RAM, &[0xF7]).await?;
        self.bus.wait_busy("X4_AUTO_BW").await?;
        self.bus.cmd_data(CMD_AUTO_WRITE_RED_RAM, &[0xF7]).await?;
        self.bus.wait_busy("X4_AUTO_RED").await
    }

    async fn set_ram_area(&mut self) -> PanelResult {
        let x_end = (GEOMETRY.width() - 1) as u16;
        let y_end = (GEOMETRY.height() - 1) as u16;
        self.bus.cmd_data(CMD_DATA_ENTRY_MODE, &[0x01]).await?;
        self.bus
            .cmd_data(
                CMD_SET_RAM_X_RANGE,
                &[0, 0, (x_end & 0xFF) as u8, (x_end >> 8) as u8],
            )
            .await?;
        self.bus
            .cmd_data(
                CMD_SET_RAM_Y_RANGE,
                &[(y_end & 0xFF) as u8, (y_end >> 8) as u8, 0, 0],
            )
            .await?;
        self.bus.cmd_data(CMD_SET_RAM_X_COUNTER, &[0, 0]).await?;
        self.bus
            .cmd_data(
                CMD_SET_RAM_Y_COUNTER,
                &[(y_end & 0xFF) as u8, (y_end >> 8) as u8],
            )
            .await
    }

    fn start_overlap(overlap: &mut Option<BusyHook<'_>>) {
        if let Some(hook) = overlap.take() {
            hook();
        }
    }

    async fn trigger_update(
        &mut self,
        sequence: u8,
        tag: &str,
        overlap: &mut Option<BusyHook<'_>>,
    ) -> PanelResult {
        self.bus
            .cmd_data(CMD_DISPLAY_UPDATE_CTRL2, &[sequence])
            .await?;
        self.bus.cmd(CMD_MASTER_ACTIVATION).await?;
        Self::start_overlap(overlap);
        self.bus.wait_busy(tag).await?;
        self.is_screen_on = sequence & 0x03 == 0;
        Ok(())
    }

    async fn refresh_base(
        &mut self,
        mode: RefreshMode,
        overlap: &mut Option<BusyHook<'_>>,
    ) -> PanelResult {
        self.bus
            .cmd_data(
                CMD_DISPLAY_UPDATE_CTRL1,
                &[if mode == RefreshMode::Fast {
                    CTRL1_NORMAL
                } else {
                    CTRL1_BYPASS_RED
                }],
            )
            .await?;
        self.bus
            .cmd_data(CMD_BORDER_WAVEFORM, &[BORDER_REFRESH])
            .await?;
        if mode == RefreshMode::Half {
            self.bus.cmd_data(CMD_WRITE_TEMP, &[HALF_TEMP]).await?;
        }
        let sequence = match mode {
            RefreshMode::Full => SEQ_FULL,
            RefreshMode::Half => SEQ_HALF,
            RefreshMode::Fast => SEQ_FAST,
        };
        self.trigger_update(sequence, "X4_DRF", overlap).await
    }

    async fn load_lut(&mut self, lut: &[u8]) -> PanelResult {
        self.bus.cmd_data(CMD_WRITE_LUT, &lut[..105]).await?;
        self.bus.cmd_data(CMD_GATE_VOLTAGE, &lut[105..106]).await?;
        self.bus
            .cmd_data(CMD_SOURCE_VOLTAGE, &lut[106..109])
            .await?;
        self.bus.cmd_data(CMD_WRITE_VCOM, &lut[109..110]).await
    }

    async fn refresh_custom_lut(
        &mut self,
        lut: &[u8],
        tag: &str,
        overlap: &mut Option<BusyHook<'_>>,
    ) -> PanelResult {
        self.load_lut(lut).await?;
        self.bus
            .cmd_data(CMD_DISPLAY_UPDATE_CTRL1, &[CTRL1_NORMAL])
            .await?;
        let sequence = if self.is_screen_on { 0x0C } else { 0xCC };
        self.trigger_update(sequence, tag, overlap).await
    }

    async fn revert_gray(&mut self, overlap: &mut Option<BusyHook<'_>>) -> PanelResult {
        if self.gray.needs_revert() {
            self.refresh_custom_lut(GRAY_REVERT_LUT, "X4_GRAY_REVERT", overlap)
                .await?;
            self.gray = GrayState::Bw;
        }
        Ok(())
    }

    async fn display_inner(
        &mut self,
        frame: PackedFrame<'_>,
        mut mode: RefreshMode,
        overlap: &mut Option<BusyHook<'_>>,
    ) -> PanelResult {
        assert_eq!(
            frame.geometry(),
            GEOMETRY,
            "frame rendered for a different panel geometry"
        );
        if self.needs_initial_full {
            mode = RefreshMode::Full;
            self.needs_initial_full = false;
        }
        self.revert_gray(overlap).await?;
        self.set_ram_area().await?;
        self.bus
            .send_plane_x4(CMD_WRITE_RAM_BW, frame.bits())
            .await?;
        if mode != RefreshMode::Fast {
            self.bus
                .send_plane_x4(CMD_WRITE_RAM_RED, frame.bits())
                .await?;
        }
        self.refresh_base(mode, overlap).await?;

        // Single-buffer parity with the stock driver: seed both RAM planes for
        // the next differential refresh after activation.
        self.set_ram_area().await?;
        self.bus
            .send_plane_x4(CMD_WRITE_RAM_BW, frame.bits())
            .await?;
        self.bus
            .send_plane_x4(CMD_WRITE_RAM_RED, frame.bits())
            .await?;
        self.gray = GrayState::Bw;
        Ok(())
    }

    async fn display_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        overlap: BusyHook<'_>,
    ) -> PanelResult {
        let mut overlap = Some(overlap);
        let result = self.display_inner(frame, mode, &mut overlap).await;
        Self::start_overlap(&mut overlap);
        result
    }
}

impl<'d> EinkPanel for Ssd1677X4Panel<'d> {
    type Error = PanelError;
    type Sleeping = SleepingSsd1677X4Panel<'d>;

    fn geometry(&self) -> PanelGeometry {
        GEOMETRY
    }

    async fn push_frame(&mut self, frame: PackedFrame<'_>, mode: RefreshMode) -> PanelResult {
        self.display_inner(frame, mode, &mut None).await
    }

    async fn push_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        overlap: BusyHook<'_>,
    ) -> PanelResult {
        self.display_overlapping(frame, mode, overlap).await
    }

    async fn clean_frame(&mut self, frame: PackedFrame<'_>) -> PanelResult {
        self.display_inner(frame, RefreshMode::Full, &mut None)
            .await
    }

    async fn clean_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        overlap: BusyHook<'_>,
    ) -> PanelResult {
        self.display_overlapping(frame, RefreshMode::Full, overlap)
            .await
    }

    async fn push_gray_plane(&mut self, plane: GrayPlane, frame: PackedFrame<'_>) -> PanelResult {
        assert_eq!(
            frame.geometry(),
            GEOMETRY,
            "gray plane rendered for a different panel geometry"
        );
        self.set_ram_area().await?;
        let command = match plane {
            GrayPlane::Lsb => CMD_WRITE_RAM_BW,
            GrayPlane::Msb => CMD_WRITE_RAM_RED,
        };
        self.bus.send_plane_x4_raw(command, frame.bits()).await?;
        if plane == GrayPlane::Lsb {
            self.gray = self.gray.write_lsb();
        }
        Ok(())
    }

    async fn refresh_gray(&mut self) -> PanelResult {
        if !self.gray.has_lsb() {
            println!("[PANEL] refresh_gray skipped: no LSB plane written");
            return Ok(());
        }
        self.refresh_custom_lut(GRAY_LUT, "X4_GRAY", &mut None)
            .await?;
        self.gray = GrayState::Active;
        Ok(())
    }

    async fn rebase_gray(&mut self, frame: PackedFrame<'_>) -> PanelResult {
        assert_eq!(
            frame.geometry(),
            GEOMETRY,
            "rebase frame rendered for a different panel geometry"
        );
        self.set_ram_area().await?;
        // RED is the SSD1677's old-frame plane. Restoring it is sufficient:
        // the next base present overwrites BW before the differential update.
        self.bus
            .send_plane_x4(CMD_WRITE_RAM_RED, frame.bits())
            .await?;
        self.gray = GrayState::Bw;
        Ok(())
    }

    async fn deep_sleep(mut self) -> Result<Self::Sleeping, Self::Error> {
        if self.is_screen_on {
            self.bus
                .cmd_data(CMD_DISPLAY_UPDATE_CTRL1, &[CTRL1_BYPASS_RED])
                .await?;
            self.bus.cmd_data(CMD_DISPLAY_UPDATE_CTRL2, &[0x03]).await?;
            self.bus.cmd(CMD_MASTER_ACTIVATION).await?;
            self.bus.wait_busy("X4_POF").await?;
        }
        self.bus.cmd_data(CMD_DEEP_SLEEP, &[0x01]).await?;
        Ok(SleepingSsd1677X4Panel { bus: self.bus })
    }
}

impl<'d> SleepingPanel for SleepingSsd1677X4Panel<'d> {
    type Error = PanelError;
    type Awake = Ssd1677X4Panel<'d>;

    async fn wake(self) -> Result<Self::Awake, Self::Error> {
        let panel = Ssd1677X4Panel::bring_up(self.bus).await?;
        println!("[PANEL] SSD1677 woke from deep sleep");
        Ok(panel)
    }
}

// 105 waveform bytes followed by VGH, VSH1, VSH2, VSL and VCOM. Values are
// copied from freeink-sdk `Ssd1677Luts.h`; do not tune them in the driver.
const GRAY_LUT: &[u8; 110] = &[
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x54, 0x54, 0x40, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xAA, 0xA0, 0xA8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xA2, 0x22,
    0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x01, 0x01, 0x01, 0x01, 0x00, 0x01, 0x01, 0x01, 0x01, 0x00, 0x01, 0x01, 0x01, 0x01,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x8F, 0x8F, 0x8F, 0x8F, 0x8F, 0x17, 0x41, 0xA8, 0x32, 0x30,
];

const GRAY_REVERT_LUT: &[u8; 110] = &[
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x54, 0x54, 0x54, 0x54, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xA8, 0xA8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFC, 0xFC,
    0xFC, 0xFC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x00, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x8F, 0x8F, 0x8F, 0x8F, 0x8F, 0x17, 0x41, 0xA8, 0x32, 0x30,
];
