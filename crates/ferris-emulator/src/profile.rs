//! Device profiles: what actually differs between the X3 and the X4.
//!
//! Facts sourced from the stock (freeink-sdk) board profiles
//! (`BoardConfig.h`) and the panel datasheets:
//! - X4: SSD1677 controller, 800x480 panel. X3: UC8253 controller, 792x528
//!   panel. Same ESP32-C3 board and pinout otherwise.
//! - X3 peripherals: BQ27220 fuel gauge + DS3231 RTC + QMI8658 IMU
//!   (`BoardConfig.h` XTEINK_X3; confirmed by the on-device I2C probe).
//! - X3 full syncs cost ~770ms (measured on hardware).
//! - X4 grayscale nudge refreshes cost 61ms (five identical hardware samples).
//!
//! Timing values marked *approximate* are placeholders to be calibrated
//! against real hardware measurements; the emulator uses them for busy-time
//! accounting, not for wall-clock delays.

use ferris_hal::{DeviceModel, PanelGeometry, RefreshMode};

/// Per-mode refresh durations in milliseconds (approximate, see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshTimings {
    pub full_ms: u32,
    pub half_ms: u32,
    pub fast_ms: u32,
    /// The grayscale nudge refresh (the `gc` waveform bank) — a short, gentle
    /// drive fired on top of an already-displayed BW frame.
    pub gray_ms: u32,
}

impl RefreshTimings {
    pub fn for_mode(&self, mode: RefreshMode) -> u32 {
        match mode {
            RefreshMode::Full => self.full_ms,
            RefreshMode::Half => self.half_ms,
            RefreshMode::Fast => self.fast_ms,
        }
    }
}

/// A device to emulate: the model (which determines geometry and
/// capabilities via `ferris-hal`) plus emulation-only parameters (refresh
/// timings used for busy-time accounting).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceProfile {
    pub model: DeviceModel,
    pub timings: RefreshTimings,
}

impl DeviceProfile {
    pub const fn x4() -> Self {
        Self {
            model: DeviceModel::X4,
            timings: RefreshTimings {
                full_ms: 900,
                half_ms: 500,
                fast_ms: 250,
                gray_ms: 61,
            },
        }
    }

    pub const fn x3() -> Self {
        Self {
            model: DeviceModel::X3,
            // X3 full syncs measured at ~770ms and the gc gray refresh at
            // ~230ms on hardware (X3_DRF busy waits); half/fast remain
            // approximate.
            timings: RefreshTimings {
                full_ms: 770,
                half_ms: 500,
                fast_ms: 250,
                gray_ms: 230,
            },
        }
    }

    pub const fn geometry(&self) -> PanelGeometry {
        self.model.geometry()
    }

    pub fn by_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "x3" => Some(Self::x3()),
            "x4" => Some(Self::x4()),
            _ => None,
        }
    }
}
