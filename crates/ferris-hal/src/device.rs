//! Device identity and geometry: which board this is, its panel dimensions,
//! and the peripherals that differ between models.

/// The supported device models. Both are ESP32-C3 boards with the same
/// pinout; they differ in panel controller/geometry and peripherals (see
/// [`DeviceCapabilities`] and [`PanelGeometry`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceModel {
    /// Xteink X3: UC8253 792x528 panel, IMU (accelerometer), BQ27220 fuel
    /// gauge, external RTC.
    X3,
    /// Xteink X4: SSD1677 800x480 panel, the baseline device.
    X4,
}

impl DeviceModel {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            DeviceModel::X3 => "Xteink X3",
            DeviceModel::X4 => "Xteink X4",
        }
    }

    /// Native panel geometry. Values from the freeink-sdk board profiles
    /// (`BoardConfig.h`: XTEINK_X3 = UC8253 792x528, XTEINK_X4 = SSD1677
    /// 800x480).
    #[must_use]
    pub const fn geometry(self) -> PanelGeometry {
        match self {
            DeviceModel::X3 => PanelGeometry {
                width: 792,
                height: 528,
            },
            DeviceModel::X4 => PanelGeometry {
                width: 800,
                height: 480,
            },
        }
    }

    /// Peripheral capabilities are facts about the model, derived here so a
    /// contradictory pairing (an X4 with an IMU) is unrepresentable and
    /// exactly one place changes when a device is added. Facts from the
    /// freeink-sdk `BoardConfig.h` XTEINK_X3/X4 profiles, cross-checked by
    /// the firmware's boot-time I2C probe.
    #[must_use]
    pub const fn caps(self) -> DeviceCapabilities {
        match self {
            DeviceModel::X3 => DeviceCapabilities {
                imu: true,
                fuel_gauge: true,
                rtc: true,
            },
            DeviceModel::X4 => DeviceCapabilities {
                imu: false,
                fuel_gauge: false,
                rtc: false,
            },
        }
    }
}

/// Native (landscape) panel dimensions in pixels. Width is always a multiple
/// of 8 on these panels, so rows pack evenly into bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelGeometry {
    pub width: u32,
    pub height: u32,
}

impl PanelGeometry {
    /// Bytes per packed 1bpp row.
    #[must_use]
    pub const fn stride(self) -> usize {
        (self.width as usize) / 8
    }

    /// Total packed 1bpp frame size (X4: 48,000 bytes; X3: 52,272 bytes).
    #[must_use]
    pub const fn frame_bytes(self) -> usize {
        self.stride() * self.height as usize
    }
}

/// Peripheral capabilities that differ between device models.
///
/// Determined by the X3 device fingerprint probe, which scores the BQ27220
/// fuel gauge, DS3231 RTC, and QMI8658 IMU on the I2C bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceCapabilities {
    /// Accelerometer present (X3 tilt page-turn).
    pub imu: bool,
    /// BQ27220 battery fuel gauge (X3); X4 estimates from an ADC rail.
    pub fuel_gauge: bool,
    /// External RTC chip (X3).
    pub rtc: bool,
}
