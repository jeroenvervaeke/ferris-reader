//! Battery readings.
//!
//! A [`BatteryReading`] is a plain sample the shell feeds into the app — the
//! firmware from the X3's BQ27220 over I2C or the X4's divided ADC rail, the
//! emulator from a set value. The core never polls a gauge; it only ever sees
//! [`crate::InputEvent`], not an input driver), so there is deliberately no
//! `BatteryGauge` trait here — nothing in `ferris-core` would call it.

/// A single battery sample. The producer clamps `percent` to `0..=100`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryReading {
    /// State of charge, `0..=100` percent.
    pub percent: u8,
    /// Terminal voltage, in millivolts.
    pub millivolts: u16,
    /// Instantaneous current, in milliamps. Positive = charging, negative =
    /// discharging (BQ27220 sign convention).
    pub milliamps: i16,
}

impl BatteryReading {
    /// Current above which the pack counts as charging. A small positive
    /// deadband, not zero: a topped-off pack on the charger reads a few mA
    /// either side of zero (a real X3 measured `-19mA` at 100% on USB), while
    /// real charge current is hundreds of mA — so the deadband stops a full
    /// battery from flickering the charging indicator. ponytail: a calibration
    /// knob; widen it if a specific pack still flickers.
    const CHARGE_DEADBAND_MA: i16 = 16;

    /// True when the pack is actively taking charge (current flowing in, past
    /// the deadband). A full pack maintaining on the charger reads as *not*
    /// charging, which is what the indicator should show.
    #[must_use]
    pub const fn charging(self) -> bool {
        self.milliamps > Self::CHARGE_DEADBAND_MA
    }
}

/// Estimate X4 state of charge from its divided LiPo voltage.
///
/// The anchors are the integer form of freeink-sdk's sampled LiPo curve. Linear
/// interpolation keeps this cheap and deterministic on the ESP32-C3.
#[must_use]
pub fn x4_battery_percent(millivolts: u16) -> u8 {
    const CURVE: [(u16, u8); 10] = [
        (3_300, 0),
        (3_400, 6),
        (3_500, 15),
        (3_600, 27),
        (3_700, 41),
        (3_800, 55),
        (3_900, 70),
        (4_000, 84),
        (4_100, 96),
        (4_150, 100),
    ];

    for pair in CURVE.windows(2) {
        let [(lo_mv, lo_percent), (hi_mv, hi_percent)] = pair else {
            unreachable!()
        };
        if millivolts <= *hi_mv {
            if millivolts <= *lo_mv {
                return *lo_percent;
            }
            return lo_percent
                + (((millivolts - lo_mv) as u32 * u32::from(hi_percent - lo_percent)
                    + u32::from(hi_mv - lo_mv) / 2)
                    / u32::from(hi_mv - lo_mv)) as u8;
        }
    }
    100
}

#[cfg(test)]
mod tests {
    use super::x4_battery_percent;

    #[test]
    fn x4_adc_curve_clamps_and_interpolates() {
        assert_eq!(x4_battery_percent(3_200), 0);
        assert_eq!(x4_battery_percent(3_750), 48);
        assert_eq!(x4_battery_percent(4_200), 100);
    }
}
