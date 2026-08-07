//! E-ink panel drivers: UC8253 for Xteink X3 and SSD1677 for Xteink X4.
//!
//! The X3 driver is ported from the freeink-sdk production driver:
//! `libs/display/FreeInkDisplay/src/driver/Uc8253X3Driver.cpp` (init
//! sequence, LUT/CDI selection, DTM1/DTM2 plane bookkeeping) and
//! `src/bus/EpdBus.cpp` (4-wire protocol, reset timing, two-phase busy
//! wait, bottom-up plane transmission). The 4-level grayscale path (the
//! community `gc` nudge bank) is ported; the OEM `preBwMid` preconditioning
//! bank is deliberately not (see `luts.rs`).
//!
//! The two C++ classes are kept as two types here too: [`EpdBus`] (in
//! [`bus`]) owns the 4-wire transport (bus + control pins),
//! [`Uc8253X3Panel`] owns the controller's refresh state machine and drives
//! the bus. They share no state, so a bus-timing fix and a waveform/ghosting
//! fix touch different types.
//!
//! Deliberate differences from the C++ original:
//! - Busy/settle waits are `async` (Embassy timers), so the input task keeps
//!   polling during multi-second refreshes instead of losing presses.
//! - SPI errors and busy-wait timeouts propagate as [`PanelError`] instead
//!   of being dropped — either desynchronizes the controller from the
//!   driver's plane bookkeeping. The shell's bring-up policy on any panel
//!   error is log + panic with a backtrace (see `main.rs`); a production
//!   build would reset and re-run the init sequence instead.
//! - `ferris-core`'s framebuffer uses bit=1 for black ink; the UC8253 DTM
//!   planes use bit=1 for white (the SDK clears them 0xFF = white), so every
//!   plane byte is inverted on transmit. The SSD1677 has the same BW
//!   polarity; its controller-specific state machine lives in `ssd1677`.

mod bus;
mod ssd1677;

use embassy_time::{Duration, Timer};
use esp_hal::gpio::{Input, Output};
use esp_println::println;
use ferris_hal::{
    BusyHook, EinkPanel, GrayPlane, PackedFrame, PanelGeometry, RefreshMode, SleepingPanel,
};

use crate::luts::{self, LutBank};

pub use bus::PanelError;
use bus::{EpdBus, PanelResult};
pub use ssd1677::{SleepingSsd1677X4Panel, Ssd1677X4Panel};

const GEOMETRY: PanelGeometry = ferris_hal::DeviceModel::X3.geometry();

// UC8253 command set (Uc8253X3Driver.cpp).
const CMD_PANEL_SETTING: u8 = 0x00;
const CMD_POWER_SETTING: u8 = 0x01;
const CMD_POWER_OFF: u8 = 0x02;
const CMD_POWER_OFF_SEQ: u8 = 0x03;
const CMD_POWER_ON: u8 = 0x04;
const CMD_BOOSTER_SOFT_START: u8 = 0x06;
const CMD_DEEP_SLEEP: u8 = 0x07;
const CMD_DTM1: u8 = 0x10;
const CMD_DATA_STOP: u8 = 0x11;
const CMD_DISPLAY_REFRESH: u8 = 0x12;
const CMD_DTM2: u8 = 0x13;
const CMD_LUT_VCOM: u8 = 0x20;
const CMD_LUT_WW: u8 = 0x21;
const CMD_LUT_BW: u8 = 0x22;
const CMD_LUT_WB: u8 = 0x23;
const CMD_LUT_BB: u8 = 0x24;
const CMD_PLL_CONTROL: u8 = 0x30;
const CMD_VCOM_DATA_INTERVAL: u8 = 0x50;
const CMD_RESOLUTION: u8 = 0x61;
const CMD_GATE_SOURCE_START: u8 = 0x65;
const CMD_VCOM_DC: u8 = 0x82;
const CMD_LV_SELECTION: u8 = 0xE1;
const CMD_PARTIAL_WINDOW: u8 = 0x90;
const CMD_PARTIAL_IN: u8 = 0x91;
const CMD_PARTIAL_OUT: u8 = 0x92;

/// VCOM-and-data-interval settings paired with the LUT banks
/// (Uc8253X3Driver.cpp `loadBankCdi` call sites).
const CDI_DIFFERENTIAL: [u8; 2] = [0x29, 0x07];
const CDI_SCRUB: [u8; 2] = [0xA9, 0x07];

/// What to do with the panel's charge pump after a refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAfter {
    StayOn,
    PowerOff,
}

/// What the controller's two display RAM planes currently contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RamState {
    BwUnsynced,
    BwSynced,
    GrayLsb,
    GrayActive,
    GrayActiveLsb,
}

impl RamState {
    const fn bw_synced(self) -> bool {
        matches!(self, Self::BwSynced)
    }

    const fn needs_gray_scrub(self) -> bool {
        matches!(self, Self::GrayActive | Self::GrayActiveLsb)
    }

    const fn has_gray_lsb(self) -> bool {
        matches!(self, Self::GrayLsb | Self::GrayActiveLsb)
    }

    const fn write_gray_lsb(self) -> Self {
        if self.needs_gray_scrub() {
            Self::GrayActiveLsb
        } else {
            Self::GrayLsb
        }
    }
}

const _: () = {
    assert!(core::mem::size_of::<RamState>() <= core::mem::size_of::<(bool, bool, bool)>());
    assert!(RamState::BwSynced.bw_synced());
    assert!(RamState::GrayLsb.has_gray_lsb());
    assert!(RamState::GrayActive.write_gray_lsb().needs_gray_scrub());
    assert!(RamState::GrayActive.write_gray_lsb().has_gray_lsb());
};

pub struct Uc8253X3Panel<'d> {
    /// The 4-wire SPI transport. All pin/bus access goes through this; the
    /// fields below are the controller's own state.
    bus: EpdBus<'d>,
    /// Charge pump state. Off after init/deep-sleep/PowerOff; a refresh
    /// powers it on first, and a full sync re-powers even if already on
    /// (higher current draw).
    is_screen_on: bool,
    /// DTM1/DTM2 contents: whether a Fast BW differential is valid, a gray
    /// refresh needs scrubbing, or its required LSB plane has been written.
    ram_state: RamState,
    /// The first two refreshes after init must be full syncs (OEM boot
    /// conditioning); the last one runs an extra windowed settle pass.
    /// Range 0..=2.
    initial_full_syncs_remaining: u8,
}

/// A deep-slept [`Uc8253X3Panel`]. Holds only the transport: the controller's
/// refresh state died with the deep sleep (DTM RAM and LUTs are gone), so no
/// display operation exists here — [`wake`](SleepingPanel::wake) (hardware
/// reset + full re-init, i.e. the `new()` bring-up again) is the only exit.
pub struct SleepingUc8253X3Panel<'d> {
    bus: EpdBus<'d>,
}

impl<'d> Uc8253X3Panel<'d> {
    /// Take the control pins and bring the controller up (reset + verbatim
    /// OEM init). The un-initialized driver state is never observable.
    pub async fn new(
        bus: &'d crate::sdfs::SharedSpiBus,
        cs: Output<'d>,
        dc: Output<'d>,
        rst: Output<'d>,
        busy: Input<'d>,
    ) -> Result<Uc8253X3Panel<'d>, PanelError> {
        let panel = Self::bring_up(EpdBus::new(
            bus,
            cs,
            dc,
            rst,
            busy,
            ferris_hal::DeviceModel::X3,
        ))
        .await?;
        println!(
            "[PANEL] UC8253 initialized ({}x{})",
            GEOMETRY.width(),
            GEOMETRY.height()
        );
        Ok(panel)
    }

    /// Reset + OEM init over an owned transport — shared by cold boot
    /// ([`new`](Self::new)) and wake-from-deep-sleep, which are the same
    /// operation to the controller (deep sleep only exits through a hardware
    /// reset, per the UC8253 datasheet and `Uc8253X3Driver::deepSleep`).
    async fn bring_up(bus: EpdBus<'d>) -> Result<Uc8253X3Panel<'d>, PanelError> {
        let mut panel = Self {
            bus,
            is_screen_on: false,
            ram_state: RamState::BwUnsynced,
            initial_full_syncs_remaining: 2,
        };
        panel.bus.reset().await;
        panel.init_controller().await?;
        Ok(panel)
    }

    async fn load_bank(&mut self, bank: &LutBank) -> PanelResult {
        self.bus.cmd_data(CMD_LUT_VCOM, &bank.vcom).await?;
        self.bus.cmd_data(CMD_LUT_WW, &bank.ww).await?;
        self.bus.cmd_data(CMD_LUT_BW, &bank.bw).await?;
        self.bus.cmd_data(CMD_LUT_WB, &bank.wb).await?;
        self.bus.cmd_data(CMD_LUT_BB, &bank.bb).await
    }

    async fn load_bank_cdi(&mut self, cdi: [u8; 2], bank: &LutBank) -> PanelResult {
        self.bus.cmd_data(CMD_VCOM_DATA_INTERVAL, &cdi).await?;
        self.load_bank(bank).await
    }

    async fn trigger_refresh(&mut self, power: PowerAfter) -> PanelResult {
        if !self.is_screen_on {
            self.bus.cmd(CMD_POWER_ON).await?;
            self.bus.wait_busy("X3_PON").await?;
            self.is_screen_on = true;
        }
        self.bus.cmd(CMD_DISPLAY_REFRESH).await?;
        self.bus.wait_busy("X3_DRF").await?;
        if power == PowerAfter::PowerOff {
            self.bus.cmd(CMD_POWER_OFF).await?;
            self.bus.wait_busy("X3_POF").await?;
            self.is_screen_on = false;
        }
        Ok(())
    }

    /// Start one bounded decode slice at the first controller-BUSY boundary.
    fn start_overlap(overlap: &mut Option<BusyHook<'_>>) {
        if let Some(hook) = overlap.take() {
            hook();
        }
    }

    /// Verbatim OEM init (Uc8253X3Driver::initController). The resolution
    /// and gate/source bytes are the OEM values — do not recompute them.
    async fn init_controller(&mut self) -> PanelResult {
        self.bus.cmd(CMD_PANEL_SETTING).await?;
        self.bus.data(0x3F).await?;
        self.bus.data(0x0A).await?;
        self.bus.cmd(CMD_RESOLUTION).await?;
        self.bus.data(0x03).await?;
        self.bus.data(0x18).await?;
        self.bus.data(0x02).await?;
        self.bus.data(0x58).await?;
        self.bus.cmd(CMD_GATE_SOURCE_START).await?;
        self.bus.data(0x00).await?;
        self.bus.data(0x00).await?;
        self.bus.data(0x00).await?;
        self.bus.data(0x00).await?;
        self.bus.cmd(CMD_POWER_OFF_SEQ).await?;
        self.bus.data(0x20).await?;
        self.bus.cmd(CMD_POWER_SETTING).await?;
        self.bus.data(0x07).await?;
        self.bus.data(0x17).await?;
        self.bus.data(0x3F).await?;
        self.bus.data(0x3F).await?;
        self.bus.data(0x17).await?;
        self.bus.cmd(CMD_VCOM_DC).await?;
        self.bus.data(0x24).await?;
        self.bus.cmd(CMD_BOOSTER_SOFT_START).await?;
        self.bus.data(0x25).await?;
        self.bus.data(0x25).await?;
        self.bus.data(0x3C).await?;
        self.bus.data(0x37).await?;
        self.bus.cmd(CMD_PLL_CONTROL).await?;
        self.bus.data(0x09).await?;
        self.bus.cmd(CMD_LV_SELECTION).await?;
        self.bus.data(0x02).await?;

        // UC8253 has no auto-write RAM clear: fill both planes white so the
        // first differential refresh diffs against white, not stale content.
        self.bus.fill_plane(CMD_DTM1, 0xFF).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;
        self.bus.fill_plane(CMD_DTM2, 0xFF).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;

        self.is_screen_on = false;
        Ok(())
    }

    /// Boot conditioning (SDK: postConditionPasses): the last of the two
    /// initial full syncs gets one full-screen windowed NORMAL-bank settle
    /// pass.
    async fn boot_conditioning_pass(&mut self, frame: &[u8]) -> PanelResult {
        let x_end = (GEOMETRY.width() - 1) as u16;
        let y_end = (GEOMETRY.height() - 1) as u16;
        let win = [
            0x00,
            0x00,
            (x_end >> 8) as u8,
            (x_end & 0xFF) as u8,
            0x00,
            0x00,
            (y_end >> 8) as u8,
            (y_end & 0xFF) as u8,
            0x01,
        ];
        self.load_bank_cdi(CDI_SCRUB, &luts::NORMAL).await?;
        self.bus.cmd(CMD_PARTIAL_IN).await?;
        self.bus.cmd_data(CMD_PARTIAL_WINDOW, &win).await?;
        self.bus.send_plane_flipped(CMD_DTM2, frame).await?;
        self.bus.cmd(CMD_PARTIAL_OUT).await?;
        self.trigger_refresh(PowerAfter::StayOn).await
    }

    /// First differential after a full garbles on X3; spend a no-op fast
    /// settle of the just-displayed frame so the next diff is clean.
    async fn post_full_settle_refresh(&mut self, frame: &[u8], power: PowerAfter) -> PanelResult {
        self.load_bank_cdi(CDI_DIFFERENTIAL, &luts::FAST).await?;
        self.bus.send_plane_flipped(CMD_DTM2, frame).await?;
        self.trigger_refresh(power).await?;
        self.bus.send_plane_flipped(CMD_DTM1, frame).await?;
        self.bus.cmd(CMD_DATA_STOP).await
    }

    /// Present a frame: one refresh transaction. Port of
    /// Uc8253X3Driver::display() minus the grayscale branches (later
    /// phase). The spine: escalate mode -> pick bank + send plane ->
    /// power/refresh -> (boot conditioning) -> sync DTM1 -> (post-full
    /// settle).
    pub async fn display(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        power: PowerAfter,
    ) -> PanelResult {
        self.display_inner(frame, mode, power, &mut None).await
    }

    /// [`display`](Self::display) with one unit of work constrained to its
    /// first controller-BUSY interval.
    async fn display_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        power: PowerAfter,
        overlap: BusyHook<'_>,
    ) -> PanelResult {
        let mut overlap = Some(overlap);
        let result = self.display_inner(frame, mode, power, &mut overlap).await;
        // A transport failure can happen before the first BUSY interval. Start
        // the overlap exactly once even then; its caller owns the completion
        // barrier.
        if let Some(hook) = overlap {
            hook();
        }
        result
    }

    async fn display_inner(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        power: PowerAfter,
        overlap: &mut Option<BusyHook<'_>>,
    ) -> PanelResult {
        // Real (non-debug) check: a frame built for another device panics
        // loudly instead of desyncing the DTM write pointer. Two compares
        // per multi-hundred-ms refresh.
        assert!(
            frame.geometry() == GEOMETRY,
            "frame rendered for a different panel geometry"
        );
        let frame = frame.bits();
        // Stale gray waveform state (an interrupted gray sequence that never
        // rebased) must be scrubbed before a BW refresh can trust the planes
        // — Uc8253X3Driver::display's grayscaleRevert entry.
        if self.ram_state.needs_gray_scrub() {
            self.scrub_white().await?;
        }
        // CMD_POWER_OFF stops only the high-voltage drive; controller RAM is
        // retained, so a requested Fast differential remains valid on re-power.
        let fast_mode = mode == RefreshMode::Fast;
        let half_mode = mode == RefreshMode::Half;
        let do_full_sync = (!fast_mode && !half_mode)
            || !self.ram_state.bw_synced()
            || self.initial_full_syncs_remaining > 0;
        let do_half_sync = half_mode && !do_full_sync;

        if do_full_sync {
            // FULL OEM bank from a white DTM1 baseline.
            self.load_bank_cdi(CDI_DIFFERENTIAL, &luts::FULL).await?;
            self.bus.fill_plane(CMD_DTM1, 0xFF).await?;
            self.bus.cmd(CMD_DATA_STOP).await?;
            self.bus.send_plane_flipped(CMD_DTM2, frame).await?;
        } else if do_half_sync {
            // HALF scrub: drive every pixel to target ignoring DTM1.
            self.load_bank_cdi(CDI_SCRUB, &luts::HALF).await?;
            self.bus.send_plane_flipped(CMD_DTM2, frame).await?;
        } else {
            // FAST turbo differential; DTM1 retains the previous frame.
            self.load_bank_cdi(CDI_DIFFERENTIAL, &luts::FAST).await?;
            self.bus.send_plane_flipped(CMD_DTM2, frame).await?;
        }

        // A full sync re-powers the charge pump even if already on.
        if !self.is_screen_on || do_full_sync {
            self.bus.cmd(CMD_POWER_ON).await?;
            Self::start_overlap(overlap);
            self.bus.wait_busy("X3_PON").await?;
            self.is_screen_on = true;
        }
        self.bus.cmd(CMD_DISPLAY_REFRESH).await?;
        Self::start_overlap(overlap);
        self.bus.wait_busy("X3_DRF").await?;
        if power == PowerAfter::PowerOff {
            self.bus.cmd(CMD_POWER_OFF).await?;
            self.bus.wait_busy("X3_POF").await?;
            self.is_screen_on = false;
        }

        if !fast_mode {
            Timer::after(Duration::from_millis(200)).await;
        }

        if do_full_sync && self.initial_full_syncs_remaining == 1 {
            self.boot_conditioning_pass(frame).await?;
        }

        // Sync DTM1 ("old" RAM) with the current frame for the next fast diff.
        self.bus.send_plane_flipped(CMD_DTM1, frame).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;
        // Both DTM planes now hold a BW frame, not nudge planes (SDK: clears
        // lsbValid here so an aborted gray sequence can't pin state forever).
        self.ram_state = RamState::BwSynced;

        if do_full_sync {
            self.post_full_settle_refresh(frame, power).await?;
        }

        if do_full_sync && self.initial_full_syncs_remaining > 0 {
            self.initial_full_syncs_remaining -= 1;
        }
        Ok(())
    }

    /// Scrub the panel to clean white with both planes white and the HALF bank,
    /// leaving DTM1 in sync for either grayscale recovery or a clean repaint.
    async fn scrub_white(&mut self) -> PanelResult {
        self.bus.fill_plane(CMD_DTM1, 0xFF).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;
        self.bus.fill_plane(CMD_DTM2, 0xFF).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;
        self.load_bank_cdi(CDI_SCRUB, &luts::HALF).await?;
        self.trigger_refresh(PowerAfter::StayOn).await?;
        self.ram_state = RamState::BwSynced;
        Ok(())
    }
}

impl<'d> EinkPanel for Uc8253X3Panel<'d> {
    type Error = PanelError;
    type Sleeping = SleepingUc8253X3Panel<'d>;

    fn geometry(&self) -> PanelGeometry {
        GEOMETRY
    }

    async fn push_frame(&mut self, frame: PackedFrame<'_>, mode: RefreshMode) -> PanelResult {
        self.display(frame, mode, PowerAfter::StayOn).await
    }

    async fn push_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        overlap: BusyHook<'_>,
    ) -> PanelResult {
        self.display_overlapping(frame, mode, PowerAfter::StayOn, overlap)
            .await
    }

    async fn clean_frame(&mut self, frame: PackedFrame<'_>) -> PanelResult {
        assert!(
            frame.geometry() == GEOMETRY,
            "frame rendered for a different panel geometry"
        );
        self.scrub_white().await?;
        self.display(frame, RefreshMode::Half, PowerAfter::StayOn)
            .await
    }

    async fn clean_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        overlap: BusyHook<'_>,
    ) -> PanelResult {
        assert!(
            frame.geometry() == GEOMETRY,
            "frame rendered for a different panel geometry"
        );
        if let Err(error) = self.scrub_white().await {
            overlap();
            return Err(error);
        }
        self.display_overlapping(frame, RefreshMode::Half, PowerAfter::StayOn, overlap)
            .await
    }

    /// Uc8253X3Driver::copyGrayscaleLsb / copyGrayscaleMsb — one nudge plane
    /// into its DTM RAM, **without** the BW bit inversion (plane bits are
    /// "update this pixel" flags, wire bit 1 = update).
    async fn push_gray_plane(&mut self, plane: GrayPlane, frame: PackedFrame<'_>) -> PanelResult {
        assert!(
            frame.geometry() == GEOMETRY,
            "gray plane rendered for a different panel geometry"
        );
        let ram_cmd = match plane {
            GrayPlane::Lsb => CMD_DTM1,
            GrayPlane::Msb => CMD_DTM2,
        };
        self.bus.send_plane_raw(ram_cmd, frame.bits()).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;
        if plane == GrayPlane::Lsb {
            // DTM1 no longer mirrors the displayed frame: if the sequence is
            // abandoned here, the next display must take the full-sync path
            // rather than diff against a nudge plane.
            self.ram_state = self.ram_state.write_gray_lsb();
        }
        Ok(())
    }

    /// Uc8253X3Driver::displayGray (community 4-level, non-factory): fire the
    /// GC bank over the written planes. Defensively skipped when the LSB
    /// plane was never written, like the SDK.
    async fn refresh_gray(&mut self) -> PanelResult {
        if !self.ram_state.has_gray_lsb() {
            println!("[PANEL] refresh_gray skipped: no LSB plane written");
            return Ok(());
        }
        self.load_bank_cdi(CDI_DIFFERENTIAL, &luts::GC).await?;
        self.trigger_refresh(PowerAfter::StayOn).await?;
        self.ram_state = RamState::GrayActive;
        Ok(())
    }

    /// Uc8253X3Driver::cleanupGrayscaleBuffers — rebase both DTM planes from
    /// the displayed BW frame (RAM only, no refresh), so the next fast diff
    /// is valid and no scrub revert is needed.
    async fn rebase_gray(&mut self, frame: PackedFrame<'_>) -> PanelResult {
        assert!(
            frame.geometry() == GEOMETRY,
            "rebase frame rendered for a different panel geometry"
        );
        let frame = frame.bits();
        self.bus.send_plane_flipped(CMD_DTM2, frame).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;
        self.bus.send_plane_flipped(CMD_DTM1, frame).await?;
        self.bus.cmd(CMD_DATA_STOP).await?;
        self.ram_state = RamState::BwSynced;
        Ok(())
    }

    async fn quiesce(&mut self) -> PanelResult {
        if self.is_screen_on {
            self.bus.cmd(CMD_POWER_OFF).await?;
            self.bus.wait_busy("X3_POF").await?;
            self.is_screen_on = false;
        }
        Ok(())
    }

    /// Uc8253X3Driver::deepSleep — power the charge pump down, then put the
    /// controller into deep sleep (the 0xA5 check byte is the datasheet's
    /// enter-deep-sleep key). Consumes the panel: its refresh bookkeeping
    /// (DTM plane sync, boot conditioning) would be lies after the
    /// controller's RAM powers off, so the type drops it rather than
    /// trusting flags.
    async fn deep_sleep(mut self) -> Result<SleepingUc8253X3Panel<'d>, PanelError> {
        if self.is_screen_on {
            self.bus.cmd(CMD_POWER_OFF).await?;
            self.bus.wait_busy("X3_POF").await?;
        }
        self.bus.cmd(CMD_DEEP_SLEEP).await?;
        self.bus.data(0xA5).await?;
        Ok(SleepingUc8253X3Panel { bus: self.bus })
    }
}

impl<'d> SleepingPanel for SleepingUc8253X3Panel<'d> {
    type Error = PanelError;
    type Awake = Uc8253X3Panel<'d>;

    async fn wake(self) -> Result<Uc8253X3Panel<'d>, PanelError> {
        let panel = Uc8253X3Panel::bring_up(self.bus).await?;
        println!("[PANEL] UC8253 woke from deep sleep");
        Ok(panel)
    }
}
