//! Battery fuel-gauge readings.
//!
//! A [`BatteryReading`] is a plain sample the shell feeds into the app — the
//! firmware from the X3's BQ27220 over I2C, the emulator from a set value. The
//! core never polls a gauge; it only ever sees this data type (like it sees
//! [`crate::InputEvent`], not an input driver), so there is deliberately no
//! `BatteryGauge` trait here — nothing in `ferris-core` would call it.

/// A single fuel-gauge sample. The producer clamps `percent` to `0..=100`.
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
