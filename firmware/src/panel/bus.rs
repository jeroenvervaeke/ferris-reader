//! The Xteink X3/X4 4-wire SPI transport (freeink-sdk `EpdBus.cpp`).
//!
//! [`EpdBus`] owns the control pins and nothing else: command/data framing,
//! reset timing, controller-specific busy waits, and plane transmission.
//! The panel refresh state machines are the only
//! place controller bookkeeping lives, so a bus-timing fix and a
//! waveform/ghosting fix touch different types.
//!
//! The SPI bus itself is the async, DMA-backed bus shared with the SD card
//! (#41), behind an embassy mutex. The panel locks it **raw** per burst —
//! its DC pin flips mid-transaction (command byte low, data bytes high),
//! which the `SpiDevice` transaction model can't express — applies its own
//! controller config (the SD side runs the bus through its own per-device
//! config), does its writes, and releases. Bursts never hold the lock across
//! a busy wait, so SD traffic interleaves with refreshes.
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

use core::future::Future;
use core::task::Poll;

use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use embedded_hal_async::spi::SpiBus;
use esp_hal::gpio::{Event, Input, Level, Output};
use esp_hal::spi::master::Config;
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_println::println;
use ferris_hal::DeviceModel;

use crate::sdfs::SharedSpiBus;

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

const MAX_STRIDE: usize = DeviceModel::X4.geometry().stride();

/// The shared 4-wire SPI transport. Owns only the control pins and immutable
/// model-specific bus facts — no controller state.
pub struct EpdBus<'d> {
    /// The shared async SPI bus (see module docs for the locking story).
    bus: &'d SharedSpiBus,
    cs: Output<'d>,
    dc: Output<'d>,
    rst: Output<'d>,
    busy: Input<'d>,
    model: DeviceModel,
}

/// Lock the shared bus for one CS burst, applying the panel's config (the
/// previous user may have left the bus at the SD card's rate). A free
/// function so the guard borrows only the bus reference, leaving `&mut self`
/// free for the CS/DC pin writes inside the burst.
async fn lock_for_panel(
    bus: &SharedSpiBus,
    model: DeviceModel,
) -> Result<
    embassy_sync::mutex::MutexGuard<
        '_,
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        esp_hal::spi::master::SpiDmaBus<'static, esp_hal::Async>,
    >,
    PanelError,
> {
    let mut spi = bus.lock().await;
    let frequency_mhz = match model {
        DeviceModel::X3 => 20,
        DeviceModel::X4 if cfg!(feature = "x4-panel-overclock") => 40,
        DeviceModel::X4 => 20,
    };
    embassy_embedded_hal::SetConfig::set_config(
        &mut *spi,
        &Config::default()
            .with_frequency(Rate::from_mhz(frequency_mhz))
            .with_mode(Mode::_0),
    )
    .map_err(|_| PanelError::Spi(esp_hal::spi::Error::Unsupported))?;
    Ok(spi)
}

impl<'d> EpdBus<'d> {
    pub fn new(
        bus: &'d SharedSpiBus,
        cs: Output<'d>,
        dc: Output<'d>,
        rst: Output<'d>,
        busy: Input<'d>,
        model: DeviceModel,
    ) -> Self {
        Self {
            bus,
            cs,
            dc,
            rst,
            busy,
            model,
        }
    }

    pub async fn cmd(&mut self, c: u8) -> PanelResult {
        let mut spi = lock_for_panel(self.bus, self.model).await?;
        self.dc.set_low();
        self.cs.set_low();
        let result = SpiBus::write(&mut *spi, &[c]).await;
        self.cs.set_high(); // release CS even on error
        result.map_err(PanelError::Spi)
    }

    pub async fn data(&mut self, d: u8) -> PanelResult {
        let mut spi = lock_for_panel(self.bus, self.model).await?;
        self.dc.set_high();
        self.cs.set_low();
        let result = SpiBus::write(&mut *spi, &[d]).await;
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    pub async fn cmd_data(&mut self, c: u8, d: &[u8]) -> PanelResult {
        let mut spi = lock_for_panel(self.bus, self.model).await?;
        self.cs.set_low();
        self.dc.set_low();
        let mut result = SpiBus::write(&mut *spi, &[c]).await;
        if result.is_ok() && !d.is_empty() {
            self.dc.set_high();
            result = SpiBus::write(&mut *spi, d).await;
        }
        drop(spi);
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    /// EpdBus::sendPlaneFlipped: rows transmitted bottom-first in one CS-low
    /// burst — plus our black/white inversion (see module docs).
    pub async fn send_plane_flipped(&mut self, ram_cmd: u8, frame: &[u8]) -> PanelResult {
        self.send_plane_bottom_up(ram_cmd, frame, true).await
    }

    /// Bottom-first plane transmission *without* the black/white inversion —
    /// for the grayscale nudge planes, whose bits mean "pixel participates in
    /// the gray drive" (wire bit 1 = update), not ink. Inverting them like a
    /// BW frame would drive exactly the wrong pixels.
    pub async fn send_plane_raw(&mut self, ram_cmd: u8, frame: &[u8]) -> PanelResult {
        self.send_plane_bottom_up(ram_cmd, frame, false).await
    }

    /// SSD1677 RAM write: rows in framebuffer order, with BW polarity inverted
    /// from ferris-core's bit=black convention to the controller's bit=white.
    pub async fn send_plane_x4(&mut self, ram_cmd: u8, frame: &[u8]) -> PanelResult {
        self.send_plane_rows(ram_cmd, frame, false, true).await
    }

    /// SSD1677 grayscale plane write: rows in framebuffer order, raw flag bits.
    pub async fn send_plane_x4_raw(&mut self, ram_cmd: u8, frame: &[u8]) -> PanelResult {
        self.send_plane_rows(ram_cmd, frame, false, false).await
    }

    async fn send_plane_bottom_up(
        &mut self,
        ram_cmd: u8,
        frame: &[u8],
        invert: bool,
    ) -> PanelResult {
        self.send_plane_rows(ram_cmd, frame, true, invert).await
    }

    async fn send_plane_rows(
        &mut self,
        ram_cmd: u8,
        frame: &[u8],
        bottom_up: bool,
        invert: bool,
    ) -> PanelResult {
        let geometry = self.model.geometry();
        assert_eq!(frame.len(), geometry.frame_bytes());
        let stride = geometry.stride();
        let height = geometry.height() as usize;
        self.cmd(ram_cmd).await?;
        let mut spi = lock_for_panel(self.bus, self.model).await?;
        self.cs.set_low();
        self.dc.set_high();
        // Rows batched so each DMA transfer carries several; a per-row
        // 66-byte transfer would pay the DMA setup cost ~800 times a frame.
        const BATCH_ROWS: usize = 16;
        let mut batch = [0u8; MAX_STRIDE * BATCH_ROWS];
        let mut in_batch = 0;
        let mut result = Ok(());
        for output_row in 0..height {
            let source_row = if bottom_up {
                height - 1 - output_row
            } else {
                output_row
            };
            let row = &frame[source_row * stride..(source_row + 1) * stride];
            let start = in_batch * stride;
            if let Some(dst) = batch.get_mut(start..start + stride) {
                for (dst, src) in dst.iter_mut().zip(row) {
                    // BW frames: core bit=1 black -> controller bit=1 white.
                    *dst = if invert { !*src } else { *src };
                }
            }
            in_batch += 1;
            if in_batch == BATCH_ROWS {
                result = SpiBus::write(&mut *spi, &batch[..stride * BATCH_ROWS]).await;
                in_batch = 0;
                if result.is_err() {
                    break;
                }
            }
        }
        if result.is_ok() && in_batch > 0 {
            if let Some(tail) = batch.get(..in_batch * stride) {
                result = SpiBus::write(&mut *spi, tail).await;
            }
        }
        if result.is_ok() {
            result = SpiBus::flush(&mut *spi).await;
        }
        drop(spi);
        self.cs.set_high();
        result.map_err(PanelError::Spi)
    }

    /// EpdBus::fillPlane. 0xFF = all white in UC8253 plane polarity.
    pub async fn fill_plane(&mut self, ram_cmd: u8, fill: u8) -> PanelResult {
        self.cmd(ram_cmd).await?;
        let geometry = self.model.geometry();
        let stride = geometry.stride();
        let mut spi = lock_for_panel(self.bus, self.model).await?;
        self.cs.set_low();
        self.dc.set_high();
        // Same batching as plane sends: fewer, larger DMA transfers.
        const BATCH_ROWS: usize = 16;
        let batch = [fill; MAX_STRIDE * BATCH_ROWS];
        let mut result = Ok(());
        let mut remaining = geometry.height() as usize;
        while remaining > 0 {
            let rows = remaining.min(BATCH_ROWS);
            match batch.get(..rows * stride) {
                Some(chunk) => result = SpiBus::write(&mut *spi, chunk).await,
                None => break,
            }
            if result.is_err() {
                break;
            }
            remaining -= rows;
        }
        if result.is_ok() {
            result = SpiBus::flush(&mut *spi).await;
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
        if self.model == DeviceModel::X3 {
            Timer::after(Duration::from_millis(50)).await;
        }
    }

    /// Wait using the controller's BUSY polarity: X3 is a LOW pulse with a
    /// bounded edge wait; X4 stays HIGH while busy.
    pub async fn wait_busy(&mut self, tag: &str) -> PanelResult {
        let start = Instant::now();
        if self.model == DeviceModel::X4 {
            while self.busy.level() == Level::High {
                Timer::after(Duration::from_millis(1)).await;
                if start.elapsed() > Duration::from_secs(30) {
                    println!("[PANEL] BUSY TIMEOUT: {tag} — panel hung");
                    return Err(PanelError::BusyTimeout);
                }
            }
            println!(
                "[PANEL] wait complete (poll): {} ({}ms)",
                tag,
                start.elapsed().as_millis()
            );
            return Ok(());
        }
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
            "[PANEL] wait complete (poll): {} ({}ms)",
            tag,
            start.elapsed().as_millis()
        );
        Ok(())
    }

    /// Wait for a refresh completion edge without waking once per millisecond.
    ///
    /// The refresh must first be observed at its active level; otherwise the
    /// idle level is indistinguishable from a completed refresh and the legacy
    /// poller is safer. The edge future is polled once before the level is
    /// checked again, so a completion in that narrow gap remains latched by
    /// the GPIO interrupt.
    pub async fn wait_refresh_complete(&mut self, tag: &str) -> PanelResult {
        let (active, completed) = match self.model {
            DeviceModel::X3 => (Level::Low, Level::High),
            DeviceModel::X4 => (Level::High, Level::Low),
        };
        let start = Instant::now();
        let active_seen = if self.busy.level() == active {
            true
        } else {
            while self.busy.level() != active && start.elapsed() < Duration::from_millis(20) {
                Timer::after(Duration::from_millis(1)).await;
            }
            self.busy.level() == active
        };
        if !active_seen {
            return self.wait_busy(tag).await;
        }

        let edge_event = match self.model {
            DeviceModel::X3 => Event::RisingEdge,
            DeviceModel::X4 => Event::FallingEdge,
        };
        let busy: *mut Input<'d> = &mut self.busy;
        let mut edge = core::pin::pin!(self.busy.wait_for(edge_event));
        // `Input` exposes the GPIO level through a shared borrow, while the
        // edge future owns a mutable borrow until it completes. The future is
        // only polled here and in `select`; this pointer is the one immediate
        // level recheck required after its interrupt is armed.
        let already_completed = core::future::poll_fn(|cx| {
            if edge.as_mut().poll(cx).is_ready() {
                Poll::Ready(true)
            } else {
                // SAFETY: `edge` and this read run on the same executor; the
                // GPIO future does not access the Rust `Input` value after its
                // poll returns pending.
                let level = unsafe { (*busy).level() };
                Poll::Ready(level == completed)
            }
        })
        .await;
        if already_completed {
            println!(
                "[PANEL] wait complete (edge): {} ({}ms)",
                tag,
                start.elapsed().as_millis()
            );
            return Ok(());
        }

        match select(edge, Timer::after(Duration::from_secs(30))).await {
            Either::First(()) => {
                println!(
                    "[PANEL] wait complete (edge): {} ({}ms)",
                    tag,
                    start.elapsed().as_millis()
                );
                Ok(())
            }
            Either::Second(()) => {
                println!("[PANEL] BUSY TIMEOUT: {tag} — panel hung");
                Err(PanelError::BusyTimeout)
            }
        }
    }
}
