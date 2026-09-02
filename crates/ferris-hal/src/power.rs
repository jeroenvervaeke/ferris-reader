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

/// Advance a wrapping counter for elapsed sleep without jumping past its next
/// equality-triggered alarm. Hardware fires normally on the following tick.
#[must_use]
pub const fn resume_counter_without_skipping_alarm(
    after: u64,
    missing: u64,
    alarm: u64,
    mask: u64,
) -> u64 {
    let until_alarm = alarm.wrapping_sub(after) & mask;
    if until_alarm <= missing {
        alarm.wrapping_sub(1) & mask
    } else {
        after.wrapping_add(missing) & mask
    }
}

/// Split a timer value into the high and low register words used to reload it.
#[must_use]
pub const fn counter_words(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, value as u32)
}

/// Whether UART transmission is fully drained and safe to carry through sleep.
#[must_use]
pub const fn uart_tx_idle(fifo_count: u16, state: u8) -> bool {
    fifo_count == 0 && state == 0
}

/// Whether the MCU may enter transparent light sleep while the panel keeps
/// displaying its current frame. Panel power changes belong only to explicit
/// app sleep; this policy deliberately controls the MCU alone.
#[must_use]
pub const fn mcu_light_sleep_allowed(
    delay_elapsed: bool,
    has_background_work: bool,
    benchmark_running: bool,
) -> bool {
    delay_elapsed && !has_background_work && !benchmark_running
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
pub const fn x4_battery_percent(millivolts: u16) -> u8 {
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

    // An index walk instead of `windows(2)`: `const fn`-compatible, and every
    // segment destructure is total — no panic path in the binary.
    let mut i = 0;
    while i + 1 < CURVE.len() {
        let (lo_mv, lo_percent) = CURVE[i];
        let (hi_mv, hi_percent) = CURVE[i + 1];
        if millivolts <= hi_mv {
            if millivolts <= lo_mv {
                return lo_percent;
            }
            return lo_percent
                + (((millivolts - lo_mv) as u32 * ((hi_percent - lo_percent) as u32)
                    + ((hi_mv - lo_mv) as u32) / 2)
                    / ((hi_mv - lo_mv) as u32)) as u8;
        }
        i += 1;
    }
    100
}

#[cfg(test)]
mod tests {
    use super::{
        counter_words, mcu_light_sleep_allowed, resume_counter_without_skipping_alarm,
        uart_tx_idle, x4_battery_percent,
    };

    #[test]
    fn sleeping_counter_never_skips_a_pending_alarm() {
        const MASK: u64 = (1 << 52) - 1;
        assert_eq!(
            resume_counter_without_skipping_alarm(100, 20, 110, MASK),
            109
        );
        assert_eq!(
            resume_counter_without_skipping_alarm(100, 5, 110, MASK),
            105
        );
        assert_eq!(
            resume_counter_without_skipping_alarm(100, 20, 100, MASK),
            99
        );
        assert_eq!(
            resume_counter_without_skipping_alarm(MASK - 3, 5, 1, MASK),
            0
        );
    }

    #[test]
    fn timer_reload_preserves_the_high_word() {
        assert_eq!(
            counter_words(0x000a_bcde_1234_5678),
            (0x000a_bcde, 0x1234_5678)
        );
    }

    #[test]
    fn uart_must_drain_before_light_sleep() {
        assert!(!uart_tx_idle(128, 0), "captured hung FIFO is not idle");
        assert!(!uart_tx_idle(0, 1), "active transmitter is not idle");
        assert!(uart_tx_idle(0, 0));
    }

    #[test]
    fn idle_power_saving_keeps_mcu_light_sleep() {
        assert!(mcu_light_sleep_allowed(true, false, false));
        assert!(!mcu_light_sleep_allowed(false, false, false));
        assert!(!mcu_light_sleep_allowed(true, true, false));
        assert!(!mcu_light_sleep_allowed(true, false, true));
    }

    #[test]
    fn x4_adc_curve_clamps_and_interpolates() {
        assert_eq!(x4_battery_percent(3_200), 0);
        assert_eq!(x4_battery_percent(3_750), 48);
        assert_eq!(x4_battery_percent(4_200), 100);
    }
}
