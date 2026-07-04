//! Device profiles: what actually differs between the X3 and the X4.
//!
//! Facts sourced from the CrossPoint C++ firmware:
//! - Both are ESP32-C3 with the same 800x480 1bpp panel
//!   (`lib/GfxRenderer/GfxRenderer.h`).
//! - X3 detection fingerprints BQ27220 fuel gauge + RTC + IMU
//!   (`lib/hal/HalGPIO.cpp`, NVS-cached probe).
//! - X3 panel needs a dedicated mode and its initial full syncs cost ~770ms
//!   each (`lib/hal/HalDisplay.h/.cpp`).
//!
//! Timing values marked *approximate* are placeholders to be calibrated
//! against real hardware measurements; the emulator uses them for busy-time
//! accounting, not for wall-clock delays.

use ferris_hal::{DeviceCapabilities, DeviceModel, RefreshMode};

/// Per-mode refresh durations in milliseconds (approximate, see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshTimings {
    pub full_ms: u32,
    pub partial_ms: u32,
    pub half_ms: u32,
}

impl RefreshTimings {
    pub fn for_mode(&self, mode: RefreshMode) -> u32 {
        match mode {
            RefreshMode::Full => self.full_ms,
            RefreshMode::Partial => self.partial_ms,
            RefreshMode::Half => self.half_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceProfile {
    pub model: DeviceModel,
    pub caps: DeviceCapabilities,
    pub timings: RefreshTimings,
}

impl DeviceProfile {
    pub const fn x4() -> Self {
        Self {
            model: DeviceModel::X4,
            caps: DeviceCapabilities {
                imu: false,
                fuel_gauge: false,
                rtc: false,
            },
            timings: RefreshTimings {
                full_ms: 900,
                partial_ms: 250,
                half_ms: 500,
            },
        }
    }

    pub const fn x3() -> Self {
        Self {
            model: DeviceModel::X3,
            caps: DeviceCapabilities {
                imu: true,
                fuel_gauge: true,
                rtc: true,
            },
            // X3 full syncs measured at ~770ms in the C++ firmware
            // (HalDisplay.h); partial/half remain approximate.
            timings: RefreshTimings {
                full_ms: 770,
                partial_ms: 250,
                half_ms: 500,
            },
        }
    }

    pub fn by_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "x3" => Some(Self::x3()),
            "x4" => Some(Self::x4()),
            _ => None,
        }
    }
}
