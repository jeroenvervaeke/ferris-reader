//! Device profiles: what actually differs between the X3 and the X4.
//!
//! Facts sourced from the freeink-sdk board profiles (`BoardConfig.h`) and
//! the CrossPoint C++ firmware:
//! - X4: SSD1677 controller, 800x480 panel. X3: UC8253 controller, 792x528
//!   panel. Same ESP32-C3 board and pinout otherwise.
//! - X3 peripherals: BQ27220 fuel gauge + DS3231 RTC + QMI8658 IMU
//!   (`BoardConfig.h` XTEINK_X3; probed in CrossPoint `HalGPIO.cpp`).
//! - X3 full syncs cost ~770ms (`HalDisplay.h`).
//!
//! Timing values marked *approximate* are placeholders to be calibrated
//! against real hardware measurements; the emulator uses them for busy-time
//! accounting, not for wall-clock delays.

use ferris_hal::{DeviceCapabilities, DeviceModel, PanelGeometry, RefreshMode};

/// Per-mode refresh durations in milliseconds (approximate, see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshTimings {
    pub full_ms: u32,
    pub half_ms: u32,
    pub fast_ms: u32,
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
                half_ms: 500,
                fast_ms: 250,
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
            // (HalDisplay.h); half/fast remain approximate.
            timings: RefreshTimings {
                full_ms: 770,
                half_ms: 500,
                fast_ms: 250,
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
