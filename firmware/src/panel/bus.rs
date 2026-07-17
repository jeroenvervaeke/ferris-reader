//! The X3's 4-wire SPI transport (freeink-sdk `EpdBus.cpp`).
//!
//! [`EpdBus`] owns the bus and control pins and nothing else: command/data
//! framing, reset timing, the two-phase busy wait, and bottom-up plane
//! transmission. The UC8253 refresh state machine ([`super::Uc8253X3Panel`])
//! is the only place controller bookkeeping lives, so a bus-timing fix and a
//! waveform/ghosting fix touch different types.
//!
//! Deliberate differences from the C++ original:
//! - Busy/settle waits are `async` (Embassy timers), so the input task keeps
//!   polling during multi-second refreshes instead of losing presses.
//! - SPI errors and busy-wait timeouts propagate as [`PanelError`] instead
//!   of being dropped — either desynchronizes the controller from the
//!   driver's plane bookkeeping.
//! - `ferris-core`'s framebuffer uses bit=1 for black ink; the UC8253 DTM
//!   planes use bit=1 for white (the SDK clears them 0xFF = white), so every
//!   plane byte is inverted on transmit.

use core::cell::RefCell;

use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{Input, Level, Output};
use esp_hal::spi::master::Spi;
use esp_hal::Blocking;
use esp_println::println;
use ferris_hal::{DeviceModel, PanelGeometry};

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

pub type PanelResult = Result<(), PanelError>;

/// This driver is the X3's panel; its geometry is a compile-time fact.
pub const GEOMETRY: PanelGeometry = DeviceModel::X3.geometry();
const HEIGHT: usize = GEOMETRY.height as usize;
const STRIDE: usize = GEOMETRY.stride();

/// The X3's 4-wire SPI transport (freeink-sdk `EpdBus.cpp`): command/data
/// framing, reset timing, the two-phase busy wait, and bottom-up plane
/// transmission. Owns only the bus and control pins — no controller state —
/// so the UC8253 refresh state machine ([`super::Uc8253X3Panel`]) is the only
/// place that bookkeeping lives.
pub struct EpdBus<'d> {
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

impl<'d> EpdBus<'d> {
    pub fn new(
        bus: &'d RefCell<Spi<'d, Blocking>>,
        cs: Output<'d>,
        dc: Output<'d>,
        rst: Output<'d>,
        busy: Input<'d>,
    ) -> Self {
        Self {
            bus,
            cs,
            dc,
            rst,
            busy,
        }
    }

    pub fn cmd(&mut self, c: u8) -> PanelResult {
        self.dc.set_low();
        self.cs.set_low();
        let result = self.bus.borrow_mut().write(&[c]);
        self.cs.set_high(); // release CS even on error
        result.map_err(PanelError::Spi)
    }

    pub fn data(&mut self, d: u8) -> PanelResult {
        self.dc.set_high();
        self.cs.set_low();
        let result = self.bus.borrow_mut().write(&[d]);
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    pub fn cmd_data(&mut self, c: u8, d: &[u8]) -> PanelResult {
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
    pub fn send_plane_flipped(&mut self, ram_cmd: u8, frame: &[u8]) -> PanelResult {
        self.send_plane_bottom_up(ram_cmd, frame, true)
    }

    /// Bottom-first plane transmission *without* the black/white inversion —
    /// for the grayscale nudge planes, whose bits mean "pixel participates in
    /// the gray drive" (wire bit 1 = update), not ink. Inverting them like a
    /// BW frame would drive exactly the wrong pixels.
    pub fn send_plane_raw(&mut self, ram_cmd: u8, frame: &[u8]) -> PanelResult {
        self.send_plane_bottom_up(ram_cmd, frame, false)
    }

    fn send_plane_bottom_up(&mut self, ram_cmd: u8, frame: &[u8], invert: bool) -> PanelResult {
        self.cmd(ram_cmd)?;
        self.cs.set_low();
        self.dc.set_high();
        let mut spi = self.bus.borrow_mut();
        let mut row_buf = [0u8; STRIDE];
        let mut result = Ok(());
        for row in frame.chunks_exact(STRIDE).rev() {
            for (dst, src) in row_buf.iter_mut().zip(row) {
                // BW frames: core bit=1 black -> UC8253 bit=1 white.
                *dst = if invert { !*src } else { *src };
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
    pub fn fill_plane(&mut self, ram_cmd: u8, fill: u8) -> PanelResult {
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
    pub async fn reset(&mut self) {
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
    pub async fn wait_busy(&mut self, tag: &str) -> PanelResult {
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
