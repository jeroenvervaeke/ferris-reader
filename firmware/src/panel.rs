//! UC8253 e-ink driver for the Xteink X3 (792x528).
//!
//! Ported from the freeink-sdk production driver:
//! `libs/display/FreeInkDisplay/src/driver/Uc8253X3Driver.cpp` (init
//! sequence, LUT/CDI selection, DTM1/DTM2 plane bookkeeping) and
//! `src/bus/EpdBus.cpp` (4-wire protocol, reset timing, two-phase busy
//! wait, bottom-up plane transmission). Grayscale paths are not ported yet.
//!
//! The two C++ classes are kept as two types here too: [`EpdBus`] owns the
//! 4-wire transport (bus + control pins), [`Uc8253X3Panel`] owns the
//! controller's refresh state machine and drives the bus. They share no
//! state, so a bus-timing fix and a waveform/ghosting fix touch different
//! types.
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
//!   plane byte is inverted on transmit.

use core::cell::RefCell;

use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{Input, Level, Output};
use esp_hal::spi::master::Spi;
use esp_hal::Blocking;
use esp_println::println;
use ferris_hal::{DeviceModel, EinkPanel, PackedFrame, PanelGeometry, RefreshMode, SleepingPanel};

use crate::luts::{self, LutBank};

/// Everything that can go wrong talking to the panel. A `BusyTimeout` means
/// the controller stopped answering mid-refresh — continuing to stream
/// commands at it would silently corrupt the DTM plane state, so it is an
/// error, not a log line.
#[derive(Debug)]
pub enum PanelError {
    // The payload is read only through the Debug impl (shell logs `{e:?}`),
    // which the dead_code lint doesn't count as a use.
    Spi(#[allow(dead_code)] esp_hal::spi::Error),
    BusyTimeout,
}

impl From<esp_hal::spi::Error> for PanelError {
    fn from(e: esp_hal::spi::Error) -> Self {
        PanelError::Spi(e)
    }
}

type PanelResult = Result<(), PanelError>;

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

/// This driver is the X3's panel; its geometry is a compile-time fact.
const GEOMETRY: PanelGeometry = DeviceModel::X3.geometry();
const HEIGHT: usize = GEOMETRY.height as usize;
const STRIDE: usize = GEOMETRY.stride();

/// What to do with the panel's charge pump after a refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAfter {
    StayOn,
    PowerOff,
}

/// The X3's 4-wire SPI transport (freeink-sdk `EpdBus.cpp`): command/data
/// framing, reset timing, the two-phase busy wait, and bottom-up plane
/// transmission. Owns only the bus and control pins — no controller state —
/// so the UC8253 refresh state machine ([`Uc8253X3Panel`]) is the only place
/// that bookkeeping lives.
struct EpdBus<'d> {
    /// The SPI bus, shared with the SD card (same SCLK/MOSI/MISO, distinct
    /// CS — see `board.rs`). This driver asserts its own CS and only
    /// borrows the bus inside synchronous bursts, never across an `await`,
    /// so the borrow can't collide with the SD card's accesses.
    bus: &'d RefCell<Spi<'d, Blocking>>,
    cs: Output<'d>,
    dc: Output<'d>,
    rst: Output<'d>,
    busy: Input<'d>,
}

impl EpdBus<'_> {
    fn cmd(&mut self, c: u8) -> PanelResult {
        self.dc.set_low();
        self.cs.set_low();
        let result = self.bus.borrow_mut().write(&[c]);
        self.cs.set_high(); // release CS even on error
        result.map_err(PanelError::Spi)
    }

    fn data(&mut self, d: u8) -> PanelResult {
        self.dc.set_high();
        self.cs.set_low();
        let result = self.bus.borrow_mut().write(&[d]);
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    fn cmd_data(&mut self, c: u8, d: &[u8]) -> PanelResult {
        self.cs.set_low();
        self.dc.set_low();
        let mut spi = self.bus.borrow_mut();
        let mut result = spi.write(&[c]);
        if result.is_ok() && !d.is_empty() {
            self.dc.set_high();
            result = spi.write(d);
        }
        drop(spi);
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    /// EpdBus::sendPlaneFlipped: rows transmitted bottom-first in one CS-low
    /// burst — plus our black/white inversion (see module docs).
    fn send_plane_flipped(&mut self, ram_cmd: u8, frame: &[u8]) -> PanelResult {
        self.cmd(ram_cmd)?;
        self.cs.set_low();
        self.dc.set_high();
        let mut spi = self.bus.borrow_mut();
        let mut row_buf = [0u8; STRIDE];
        let mut result = Ok(());
        for row in frame.chunks_exact(STRIDE).rev() {
            for (dst, src) in row_buf.iter_mut().zip(row) {
                *dst = !*src; // core bit=1 black -> UC8253 bit=1 white
            }
            result = spi.write(&row_buf);
            if result.is_err() {
                break;
            }
        }
        drop(spi);
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    /// EpdBus::fillPlane. 0xFF = all white in UC8253 plane polarity.
    fn fill_plane(&mut self, ram_cmd: u8, fill: u8) -> PanelResult {
        let row = [fill; STRIDE];
        self.cmd(ram_cmd)?;
        self.cs.set_low();
        self.dc.set_high();
        let mut spi = self.bus.borrow_mut();
        let mut result = Ok(());
        for _ in 0..HEIGHT {
            result = spi.write(&row);
            if result.is_err() {
                break;
            }
        }
        drop(spi);
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    /// EpdBus::reset with the X3's extra 50ms settle (the C++
    /// `Uc8253X3Driver::begin()` passes 50 to `EpdBus::reset`).
    async fn reset(&mut self) {
        self.rst.set_high();
        Timer::after(Duration::from_millis(20)).await;
        self.rst.set_low();
        Timer::after(Duration::from_millis(2)).await;
        self.rst.set_high();
        Timer::after(Duration::from_millis(20)).await;
        Timer::after(Duration::from_millis(50)).await;
    }

    /// EpdBus::waitBusy, BusyPolarity::X3TwoPhase: wait for the LOW edge
    /// (≤1s), then wait back to HIGH (≤30s). "Never went busy" is a success
    /// (the SDK's deliberate early-out); BUSY stuck low past the cap is a
    /// hung panel and comes back as [`PanelError::BusyTimeout`].
    async fn wait_busy(&mut self, tag: &str) -> PanelResult {
        let start = Instant::now();
        while self.busy.level() == Level::High {
            Timer::after(Duration::from_millis(1)).await;
            if start.elapsed() > Duration::from_millis(1000) {
                break;
            }
        }
        if self.busy.level() != Level::Low {
            return Ok(()); // never went busy
        }
        while self.busy.level() == Level::Low {
            Timer::after(Duration::from_millis(1)).await;
            if start.elapsed() > Duration::from_secs(30) {
                println!("[PANEL] BUSY TIMEOUT: {tag} — panel hung");
                return Err(PanelError::BusyTimeout);
            }
        }
        println!(
            "[PANEL] wait complete: {} ({}ms)",
            tag,
            start.elapsed().as_millis()
        );
        Ok(())
    }
}

pub struct Uc8253X3Panel<'d> {
    /// The 4-wire SPI transport. All pin/bus access goes through this; the
    /// fields below are the controller's own state.
    bus: EpdBus<'d>,
    /// Charge pump state. Off after init/deep-sleep/PowerOff; a refresh
    /// powers it on first, and a full sync re-powers even if already on
    /// (higher current draw).
    is_screen_on: bool,
    /// True when DTM1 ("old" plane RAM) mirrors the currently displayed
    /// frame, which is what makes a Fast differential valid. Cleared by
    /// init and deep sleep; every successful `display` re-establishes it.
    red_ram_synced: bool,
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
        bus: &'d RefCell<Spi<'d, Blocking>>,
        cs: Output<'d>,
        dc: Output<'d>,
        rst: Output<'d>,
        busy: Input<'d>,
    ) -> Result<Uc8253X3Panel<'d>, PanelError> {
        let panel = Self::bring_up(EpdBus {
            bus,
            cs,
            dc,
            rst,
            busy,
        })
        .await?;
        println!(
            "[PANEL] UC8253 initialized ({}x{})",
            GEOMETRY.width, GEOMETRY.height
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
            red_ram_synced: false,
            initial_full_syncs_remaining: 2,
        };
        panel.bus.reset().await;
        panel.init_controller()?;
        Ok(panel)
    }

    // --- UC8253 driver (Uc8253X3Driver.cpp) ------------------------------

    fn load_bank(&mut self, bank: &LutBank) -> PanelResult {
        self.bus.cmd_data(CMD_LUT_VCOM, &bank.vcom)?;
        self.bus.cmd_data(CMD_LUT_WW, &bank.ww)?;
        self.bus.cmd_data(CMD_LUT_BW, &bank.bw)?;
        self.bus.cmd_data(CMD_LUT_WB, &bank.wb)?;
        self.bus.cmd_data(CMD_LUT_BB, &bank.bb)
    }

    fn load_bank_cdi(&mut self, cdi: [u8; 2], bank: &LutBank) -> PanelResult {
        self.bus.cmd_data(CMD_VCOM_DATA_INTERVAL, &cdi)?;
        self.load_bank(bank)
    }

    async fn trigger_refresh(&mut self, power: PowerAfter) -> PanelResult {
        if !self.is_screen_on {
            self.bus.cmd(CMD_POWER_ON)?;
            self.bus.wait_busy("X3_PON").await?;
            self.is_screen_on = true;
        }
        self.bus.cmd(CMD_DISPLAY_REFRESH)?;
        self.bus.wait_busy("X3_DRF").await?;
        if power == PowerAfter::PowerOff {
            self.bus.cmd(CMD_POWER_OFF)?;
            self.bus.wait_busy("X3_POF").await?;
            self.is_screen_on = false;
        }
        Ok(())
    }

    /// Verbatim OEM init (Uc8253X3Driver::initController). The resolution
    /// and gate/source bytes are the OEM values — do not recompute them.
    fn init_controller(&mut self) -> PanelResult {
        self.bus.cmd(CMD_PANEL_SETTING)?;
        self.bus.data(0x3F)?;
        self.bus.data(0x0A)?;
        self.bus.cmd(CMD_RESOLUTION)?;
        self.bus.data(0x03)?;
        self.bus.data(0x18)?;
        self.bus.data(0x02)?;
        self.bus.data(0x58)?;
        self.bus.cmd(CMD_GATE_SOURCE_START)?;
        self.bus.data(0x00)?;
        self.bus.data(0x00)?;
        self.bus.data(0x00)?;
        self.bus.data(0x00)?;
        self.bus.cmd(CMD_POWER_OFF_SEQ)?;
        self.bus.data(0x20)?;
        self.bus.cmd(CMD_POWER_SETTING)?;
        self.bus.data(0x07)?;
        self.bus.data(0x17)?;
        self.bus.data(0x3F)?;
        self.bus.data(0x3F)?;
        self.bus.data(0x17)?;
        self.bus.cmd(CMD_VCOM_DC)?;
        self.bus.data(0x24)?;
        self.bus.cmd(CMD_BOOSTER_SOFT_START)?;
        self.bus.data(0x25)?;
        self.bus.data(0x25)?;
        self.bus.data(0x3C)?;
        self.bus.data(0x37)?;
        self.bus.cmd(CMD_PLL_CONTROL)?;
        self.bus.data(0x09)?;
        self.bus.cmd(CMD_LV_SELECTION)?;
        self.bus.data(0x02)?;

        // UC8253 has no auto-write RAM clear: fill both planes white so the
        // first differential refresh diffs against white, not stale content.
        self.bus.fill_plane(CMD_DTM1, 0xFF)?;
        self.bus.cmd(CMD_DATA_STOP)?;
        self.bus.fill_plane(CMD_DTM2, 0xFF)?;
        self.bus.cmd(CMD_DATA_STOP)?;

        self.is_screen_on = false;
        Ok(())
    }

    /// Boot conditioning (SDK: postConditionPasses): the last of the two
    /// initial full syncs gets one full-screen windowed NORMAL-bank settle
    /// pass.
    async fn boot_conditioning_pass(&mut self, frame: &[u8]) -> PanelResult {
        let x_end = (GEOMETRY.width - 1) as u16;
        let y_end = (GEOMETRY.height - 1) as u16;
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
        self.load_bank_cdi(CDI_SCRUB, &luts::NORMAL)?;
        self.bus.cmd(CMD_PARTIAL_IN)?;
        self.bus.cmd_data(CMD_PARTIAL_WINDOW, &win)?;
        self.bus.send_plane_flipped(CMD_DTM2, frame)?;
        self.bus.cmd(CMD_PARTIAL_OUT)?;
        self.trigger_refresh(PowerAfter::StayOn).await
    }

    /// First differential after a full garbles on X3; spend a no-op fast
    /// settle of the just-displayed frame so the next diff is clean.
    async fn post_full_settle_refresh(&mut self, frame: &[u8], power: PowerAfter) -> PanelResult {
        self.load_bank_cdi(CDI_DIFFERENTIAL, &luts::FAST)?;
        self.bus.send_plane_flipped(CMD_DTM2, frame)?;
        self.trigger_refresh(power).await?;
        self.bus.send_plane_flipped(CMD_DTM1, frame)?;
        self.bus.cmd(CMD_DATA_STOP)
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
        // Real (non-debug) check: a frame built for another device panics
        // loudly instead of desyncing the DTM write pointer. Two compares
        // per multi-hundred-ms refresh.
        assert!(
            frame.geometry() == GEOMETRY,
            "frame rendered for a different panel geometry"
        );
        let frame = frame.bits();
        let mode = if !self.is_screen_on && power == PowerAfter::StayOn {
            RefreshMode::Half // wake transition gets a stronger waveform
        } else {
            mode
        };

        let fast_mode = mode == RefreshMode::Fast;
        let half_mode = mode == RefreshMode::Half;
        let do_full_sync = (!fast_mode && !half_mode)
            || !self.red_ram_synced
            || self.initial_full_syncs_remaining > 0;
        let do_half_sync = half_mode && !do_full_sync;

        if do_full_sync {
            // FULL OEM bank from a white DTM1 baseline.
            self.load_bank_cdi(CDI_DIFFERENTIAL, &luts::FULL)?;
            self.bus.fill_plane(CMD_DTM1, 0xFF)?;
            self.bus.cmd(CMD_DATA_STOP)?;
            self.bus.send_plane_flipped(CMD_DTM2, frame)?;
        } else if do_half_sync {
            // HALF scrub: drive every pixel to target ignoring DTM1.
            self.load_bank_cdi(CDI_SCRUB, &luts::HALF)?;
            self.bus.send_plane_flipped(CMD_DTM2, frame)?;
        } else {
            // FAST turbo differential; DTM1 retains the previous frame.
            self.load_bank_cdi(CDI_DIFFERENTIAL, &luts::FAST)?;
            self.bus.send_plane_flipped(CMD_DTM2, frame)?;
        }

        // A full sync re-powers the charge pump even if already on.
        if !self.is_screen_on || do_full_sync {
            self.bus.cmd(CMD_POWER_ON)?;
            self.bus.wait_busy("X3_PON").await?;
            self.is_screen_on = true;
        }
        self.bus.cmd(CMD_DISPLAY_REFRESH)?;
        self.bus.wait_busy("X3_DRF").await?;
        if power == PowerAfter::PowerOff {
            self.bus.cmd(CMD_POWER_OFF)?;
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
        self.bus.send_plane_flipped(CMD_DTM1, frame)?;
        self.bus.cmd(CMD_DATA_STOP)?;
        self.red_ram_synced = true;

        if do_full_sync {
            self.post_full_settle_refresh(frame, power).await?;
        }

        if do_full_sync && self.initial_full_syncs_remaining > 0 {
            self.initial_full_syncs_remaining -= 1;
        }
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

    /// Uc8253X3Driver::deepSleep — power the charge pump down, then put the
    /// controller into deep sleep (the 0xA5 check byte is the datasheet's
    /// enter-deep-sleep key). Consumes the panel: its refresh bookkeeping
    /// (DTM plane sync, boot conditioning) would be lies after the
    /// controller's RAM powers off, so the type drops it rather than
    /// trusting flags.
    async fn deep_sleep(mut self) -> Result<SleepingUc8253X3Panel<'d>, PanelError> {
        if self.is_screen_on {
            self.bus.cmd(CMD_POWER_OFF)?;
            self.bus.wait_busy("X3_POF").await?;
        }
        self.bus.cmd(CMD_DEEP_SLEEP)?;
        self.bus.data(0xA5)?;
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
