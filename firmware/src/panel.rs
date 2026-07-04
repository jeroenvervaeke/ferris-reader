//! UC8253 e-ink driver for the Xteink X3 (792x528).
//!
//! Ported from the freeink-sdk production driver:
//! `libs/display/FreeInkDisplay/src/driver/Uc8253X3Driver.cpp` (init
//! sequence, LUT/CDI selection, DTM1/DTM2 plane bookkeeping) and
//! `src/bus/EpdBus.cpp` (4-wire protocol, reset timing, two-phase busy
//! wait, bottom-up plane transmission). Grayscale paths are not ported yet.
//!
//! Two deliberate differences from the C++ original:
//! - Busy/settle waits are `async` (Embassy timers), so the input task keeps
//!   polling during multi-second refreshes instead of losing presses.
//! - `ferris-core`'s framebuffer uses bit=1 for black ink; the UC8253 DTM
//!   planes use bit=1 for white (the SDK clears them 0xFF = white), so every
//!   plane byte is inverted on transmit.

use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{Input, Level, Output};
use esp_hal::spi::master::Spi;
use esp_hal::Blocking;
use esp_println::println;
use ferris_hal::{DeviceModel, RefreshMode};

use crate::luts::{self, LutBank};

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

pub struct Uc8253X3Panel<'d> {
    spi: Spi<'d, Blocking>,
    cs: Output<'d>,
    dc: Output<'d>,
    rst: Output<'d>,
    busy: Input<'d>,
    width: u32,
    height: u32,
    stride: usize,
    is_screen_on: bool,
    red_ram_synced: bool,
    initial_full_syncs_remaining: u8,
}

impl<'d> Uc8253X3Panel<'d> {
    pub fn new(
        spi: Spi<'d, Blocking>,
        cs: Output<'d>,
        dc: Output<'d>,
        rst: Output<'d>,
        busy: Input<'d>,
    ) -> Self {
        let geom = DeviceModel::X3.geometry();
        Self {
            spi,
            cs,
            dc,
            rst,
            busy,
            width: geom.width,
            height: geom.height,
            stride: geom.stride(),
            is_screen_on: false,
            red_ram_synced: false,
            initial_full_syncs_remaining: 2,
        }
    }

    // --- 4-wire SPI protocol (EpdBus.cpp) --------------------------------

    fn cmd(&mut self, c: u8) {
        self.dc.set_low();
        self.cs.set_low();
        let _ = self.spi.write(&[c]);
        self.cs.set_high();
    }

    fn data(&mut self, d: u8) {
        self.dc.set_high();
        self.cs.set_low();
        let _ = self.spi.write(&[d]);
        self.cs.set_high();
    }

    fn cmd_data(&mut self, c: u8, d: &[u8]) {
        self.cs.set_low();
        self.dc.set_low();
        let _ = self.spi.write(&[c]);
        if !d.is_empty() {
            self.dc.set_high();
            let _ = self.spi.write(d);
        }
        self.cs.set_high();
    }

    /// EpdBus::sendPlaneFlipped: rows transmitted bottom-first in one CS-low
    /// burst — plus our black/white inversion (see module docs).
    fn send_plane_flipped(&mut self, ram_cmd: u8, frame: &[u8]) {
        self.cmd(ram_cmd);
        self.cs.set_low();
        self.dc.set_high();
        let mut row_buf = [0u8; 128];
        for y in (0..self.height as usize).rev() {
            let row = &frame[y * self.stride..(y + 1) * self.stride];
            for (dst, src) in row_buf[..self.stride].iter_mut().zip(row) {
                *dst = !*src; // core bit=1 black -> UC8253 bit=1 white
            }
            let _ = self.spi.write(&row_buf[..self.stride]);
        }
        self.cs.set_high();
    }

    /// EpdBus::fillPlane. 0xFF = all white in UC8253 plane polarity.
    fn fill_plane(&mut self, ram_cmd: u8, fill: u8) {
        let row = [fill; 128];
        self.cmd(ram_cmd);
        self.cs.set_low();
        self.dc.set_high();
        for _ in 0..self.height {
            let _ = self.spi.write(&row[..self.stride]);
        }
        self.cs.set_high();
    }

    /// EpdBus::reset with the X3's extra 50ms settle (begin() passes 50).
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
    /// (≤1s), then wait back to HIGH (≤30s).
    async fn wait_busy(&mut self, tag: &str) {
        let start = Instant::now();
        while self.busy.level() == Level::High {
            Timer::after(Duration::from_millis(1)).await;
            if start.elapsed() > Duration::from_millis(1000) {
                break;
            }
        }
        if self.busy.level() == Level::Low {
            while self.busy.level() == Level::Low {
                Timer::after(Duration::from_millis(1)).await;
                if start.elapsed() > Duration::from_secs(30) {
                    break;
                }
            }
        } else {
            return; // never went busy — same early-out as the SDK
        }
        println!(
            "[PANEL] wait complete: {} ({}ms)",
            tag,
            start.elapsed().as_millis()
        );
    }

    // --- UC8253 driver (Uc8253X3Driver.cpp) ------------------------------

    fn load_bank(&mut self, bank: &LutBank) {
        self.cmd_data(CMD_LUT_VCOM, bank.vcom);
        self.cmd_data(CMD_LUT_WW, bank.ww);
        self.cmd_data(CMD_LUT_BW, bank.bw);
        self.cmd_data(CMD_LUT_WB, bank.wb);
        self.cmd_data(CMD_LUT_BB, bank.bb);
    }

    fn load_bank_cdi(&mut self, cdi0: u8, cdi1: u8, bank: &LutBank) {
        self.cmd_data(CMD_VCOM_DATA_INTERVAL, &[cdi0, cdi1]);
        self.load_bank(bank);
    }

    async fn trigger_refresh(&mut self, turn_off: bool) {
        if !self.is_screen_on {
            self.cmd(CMD_POWER_ON);
            self.wait_busy("X3_PON").await;
            self.is_screen_on = true;
        }
        self.cmd(CMD_DISPLAY_REFRESH);
        self.wait_busy("X3_DRF").await;
        if turn_off {
            self.cmd(CMD_POWER_OFF);
            self.wait_busy("X3_POF").await;
            self.is_screen_on = false;
        }
    }

    /// Verbatim OEM init (Uc8253X3Driver::initController). The resolution
    /// and gate/source bytes are the OEM values — do not recompute them.
    fn init_controller(&mut self) {
        self.cmd(CMD_PANEL_SETTING);
        self.data(0x3F);
        self.data(0x0A);
        self.cmd(CMD_RESOLUTION);
        self.data(0x03);
        self.data(0x18);
        self.data(0x02);
        self.data(0x58);
        self.cmd(CMD_GATE_SOURCE_START);
        self.data(0x00);
        self.data(0x00);
        self.data(0x00);
        self.data(0x00);
        self.cmd(CMD_POWER_OFF_SEQ);
        self.data(0x20);
        self.cmd(CMD_POWER_SETTING);
        self.data(0x07);
        self.data(0x17);
        self.data(0x3F);
        self.data(0x3F);
        self.data(0x17);
        self.cmd(CMD_VCOM_DC);
        self.data(0x24);
        self.cmd(CMD_BOOSTER_SOFT_START);
        self.data(0x25);
        self.data(0x25);
        self.data(0x3C);
        self.data(0x37);
        self.cmd(CMD_PLL_CONTROL);
        self.data(0x09);
        self.cmd(CMD_LV_SELECTION);
        self.data(0x02);

        // UC8253 has no auto-write RAM clear: fill both planes white so the
        // first differential refresh diffs against white, not stale content.
        self.fill_plane(CMD_DTM1, 0xFF);
        self.cmd(CMD_DATA_STOP);
        self.fill_plane(CMD_DTM2, 0xFF);
        self.cmd(CMD_DATA_STOP);

        self.is_screen_on = false;
    }

    pub async fn begin(&mut self) {
        self.reset().await;
        self.red_ram_synced = false;
        self.initial_full_syncs_remaining = 2;
        self.init_controller();
        println!(
            "[PANEL] UC8253 initialized ({}x{})",
            self.width, self.height
        );
    }

    /// Present a frame. Port of Uc8253X3Driver::display() minus the
    /// grayscale branches (later phase). `frame` is ferris-core packed
    /// native-orientation bits (bit=1 black).
    pub async fn display(&mut self, frame: &[u8], mode: RefreshMode, turn_off: bool) {
        debug_assert_eq!(frame.len(), self.stride * self.height as usize);
        let mode = if !self.is_screen_on && !turn_off {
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
            self.load_bank_cdi(0x29, 0x07, &luts::FULL);
            self.fill_plane(CMD_DTM1, 0xFF);
            self.cmd(CMD_DATA_STOP);
            self.send_plane_flipped(CMD_DTM2, frame);
        } else if do_half_sync {
            // HALF scrub: drive every pixel to target ignoring DTM1.
            self.load_bank_cdi(0xA9, 0x07, &luts::HALF);
            self.send_plane_flipped(CMD_DTM2, frame);
        } else {
            // FAST turbo differential; DTM1 retains the previous frame.
            self.load_bank_cdi(0x29, 0x07, &luts::FAST);
            self.send_plane_flipped(CMD_DTM2, frame);
        }

        // A full sync re-powers the charge pump even if already on.
        if !self.is_screen_on || do_full_sync {
            self.cmd(CMD_POWER_ON);
            self.wait_busy("X3_PON").await;
            self.is_screen_on = true;
        }
        self.cmd(CMD_DISPLAY_REFRESH);
        self.wait_busy("X3_DRF").await;
        if turn_off {
            self.cmd(CMD_POWER_OFF);
            self.wait_busy("X3_POF").await;
            self.is_screen_on = false;
        }

        if !fast_mode {
            Timer::after(Duration::from_millis(200)).await;
        }

        // Boot conditioning: the last of the two initial full syncs gets one
        // windowed NORMAL-bank settle pass (SDK: postConditionPasses).
        let post_condition_passes: u8 = if do_full_sync && self.initial_full_syncs_remaining == 1 {
            1
        } else {
            0
        };
        if post_condition_passes > 0 {
            let x_end = (self.width - 1) as u16;
            let y_end = (self.height - 1) as u16;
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
            self.load_bank_cdi(0xA9, 0x07, &luts::NORMAL);
            for _ in 0..post_condition_passes {
                self.cmd(CMD_PARTIAL_IN);
                self.cmd_data(CMD_PARTIAL_WINDOW, &win);
                self.send_plane_flipped(CMD_DTM2, frame);
                self.cmd(CMD_PARTIAL_OUT);
                self.trigger_refresh(false).await;
            }
        }

        // Sync DTM1 ("old" RAM) with the current frame for the next fast diff.
        self.send_plane_flipped(CMD_DTM1, frame);
        self.cmd(CMD_DATA_STOP);
        self.red_ram_synced = true;

        // First differential after a full garbles on X3; spend a no-op fast
        // settle of the just-displayed frame so the next diff is clean.
        if do_full_sync {
            self.load_bank_cdi(0x29, 0x07, &luts::FAST);
            self.send_plane_flipped(CMD_DTM2, frame);
            self.trigger_refresh(turn_off).await;
            self.send_plane_flipped(CMD_DTM1, frame);
            self.cmd(CMD_DATA_STOP);
        }

        if do_full_sync && self.initial_full_syncs_remaining > 0 {
            self.initial_full_syncs_remaining -= 1;
        }
    }

    /// Uc8253X3Driver::deepSleep — call before device deep sleep.
    #[allow(dead_code)] // wired up when the sleep activity lands
    pub async fn deep_sleep(&mut self) {
        if self.is_screen_on {
            self.cmd(CMD_POWER_OFF);
            self.wait_busy("X3_POF").await;
            self.is_screen_on = false;
        }
        self.cmd(CMD_DEEP_SLEEP);
        self.data(0xA5);
    }
}
