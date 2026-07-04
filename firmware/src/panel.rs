//! E-ink panel transport for the Xteink X3/X4.
//!
//! What's real today: the SPI bus on the exact CrossPoint pins, the 4-wire
//! command/data protocol (DC low = command, high = data), hardware reset,
//! and BUSY-pin observation — all verifiable over serial on a device.
//!
//! What's missing: the controller init sequence, waveform/refresh-mode
//! selection, and the frame-transmit commands. Those are implemented by
//! `EInkDisplay` in the freeink-sdk (including the X3 panel mode that
//! CrossPoint's `HalDisplay.cpp` selects via `setDisplayX3()`), which is not
//! available in this workspace yet. `push_frame` therefore logs instead of
//! transmitting — the last gap between this firmware and pixels on glass.

use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{Input, Level, Output};
use esp_hal::spi::master::Spi;
use esp_hal::Blocking;
use esp_println::println;
use ferris_hal::{EinkPanel, RefreshMode, FRAME_BYTES};

pub struct X3Panel<'d> {
    spi: Spi<'d, Blocking>,
    cs: Output<'d>,
    dc: Output<'d>,
    rst: Output<'d>,
    busy: Input<'d>,
    frames_pushed: u32,
}

impl<'d> X3Panel<'d> {
    pub fn new(
        spi: Spi<'d, Blocking>,
        cs: Output<'d>,
        dc: Output<'d>,
        rst: Output<'d>,
        busy: Input<'d>,
    ) -> Self {
        Self {
            spi,
            cs,
            dc,
            rst,
            busy,
            frames_pushed: 0,
        }
    }

    /// Pulse the reset line and report what the BUSY pin does — the first
    /// thing to check on real hardware (it proves wiring + panel power).
    pub async fn hardware_reset(&mut self) {
        self.rst.set_low();
        Timer::after(Duration::from_millis(20)).await;
        self.rst.set_high();
        Timer::after(Duration::from_millis(20)).await;
        println!(
            "[PANEL] reset pulsed, BUSY={:?} (record this: polarity confirms the controller)",
            self.busy.level()
        );
    }

    /// Wait until BUSY reaches `idle` level or `timeout` elapses. Returns
    /// true if the panel became idle. Polarity differs per controller
    /// family, so the caller passes the expected idle level.
    #[allow(dead_code)] // used once the init sequence lands
    pub async fn wait_busy(&mut self, idle: Level, timeout: Duration) -> bool {
        let start = Instant::now();
        while self.busy.level() != idle {
            if start.elapsed() > timeout {
                return false;
            }
            Timer::after(Duration::from_millis(2)).await;
        }
        true
    }

    /// 4-wire SPI: DC low, one command byte, optional data bytes with DC
    /// high, CS asserted around the whole transaction.
    #[allow(dead_code)] // used once the init sequence lands
    pub fn command(&mut self, cmd: u8, data: &[u8]) {
        self.cs.set_low();
        self.dc.set_low();
        let _ = self.spi.write(&[cmd]);
        if !data.is_empty() {
            self.dc.set_high();
            let _ = self.spi.write(data);
        }
        self.cs.set_high();
    }
}

impl EinkPanel for X3Panel<'_> {
    fn push_frame(&mut self, frame: &[u8], mode: RefreshMode) {
        debug_assert_eq!(frame.len(), FRAME_BYTES);
        self.frames_pushed += 1;
        let ink: u32 = frame.iter().map(|b| b.count_ones()).sum();
        // TODO(freeink-sdk): controller init + waveform selection + frame
        // transmit. Until then, prove the render pipeline over serial.
        println!(
            "[PANEL] frame #{} ready: mode={:?}, {} ink px of {} (transmit pending driver port)",
            self.frames_pushed,
            mode,
            ink,
            FRAME_BYTES * 8
        );
    }
}
