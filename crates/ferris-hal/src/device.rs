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
    /// Select an Xteink model from the two-pass X3 peripheral fingerprint.
    /// Both passes must see at least two X3-only chips; an inconclusive probe
    /// conservatively selects the X4, matching the freeink-sdk detector.
    #[must_use]
    pub const fn from_x3_probe_scores(pass1: u8, pass2: u8) -> Self {
        if pass1 >= 2 && pass2 >= 2 {
            Self::X3
        } else {
            Self::X4
        }
    }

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
            DeviceModel::X3 => PanelGeometry::new(792, 528).unwrap(),
            DeviceModel::X4 => PanelGeometry::new(800, 480).unwrap(),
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
    width: u32,
    height: u32,
}

impl PanelGeometry {
    /// Checked native panel geometry. Packed 1bpp rows require a non-zero
    /// byte-aligned width, and the complete frame must fit 32-bit targets.
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0
            || height == 0
            || !width.is_multiple_of(8)
            || (width / 8).checked_mul(height).is_none()
        {
            None
        } else {
            Some(Self { width, height })
        }
    }

    #[must_use]
    pub const fn width(self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(self) -> u32 {
        self.height
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    const X3: PanelGeometry = DeviceModel::X3.geometry();
    const X4: PanelGeometry = DeviceModel::X4.geometry();

    #[test]
    fn geometry_construction_enforces_packed_frame_invariants() {
        assert_eq!(
            (X3.width(), X3.height(), X3.frame_bytes()),
            (792, 528, 52_272)
        );
        assert_eq!(
            (X4.width(), X4.height(), X4.frame_bytes()),
            (800, 480, 48_000)
        );
        assert_eq!(PanelGeometry::new(0, 8), None);
        assert_eq!(PanelGeometry::new(8, 0), None);
        assert_eq!(PanelGeometry::new(9, 8), None);
        assert_eq!(PanelGeometry::new(0x8000_0000, 16), None);
    }

    #[test]
    fn xteink_detection_requires_two_strong_x3_probe_passes() {
        assert_eq!(DeviceModel::from_x3_probe_scores(2, 2), DeviceModel::X3);
        assert_eq!(DeviceModel::from_x3_probe_scores(3, 3), DeviceModel::X3);
        assert_eq!(DeviceModel::from_x3_probe_scores(1, 3), DeviceModel::X4);
        assert_eq!(DeviceModel::from_x3_probe_scores(3, 1), DeviceModel::X4);
        assert_eq!(DeviceModel::from_x3_probe_scores(0, 0), DeviceModel::X4);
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
