//! Wall-clock time from the device real-time clock.
//!
//! A [`Clock`] is a plain reading the shell feeds into the app — the firmware
//! from the X3's DS3231 over I2C, the emulator from the host clock. Like
//! [`crate::BatteryReading`], the core never reads a clock; it only ever sees
//! this data type, so there is deliberately no `Rtc` trait here — nothing in
//! `ferris-core` would call it.

/// A wall-clock reading: the hour and minute, 24-hour. The producer decodes it
/// from the RTC's registers and validates the ranges at that boundary via
/// [`Clock::new`], so the rest of the app trusts the fields (parse, don't
/// re-validate). Seconds and the date are deliberately absent — the clock
/// indicator only renders `HH:MM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    hour: u8,
    minute: u8,
}

impl Clock {
    /// A reading, or `None` if either field is out of range (`hour` `0..=23`,
    /// `minute` `0..=59`) — so an illegal time is unrepresentable past this
    /// boundary.
    #[must_use]
    pub const fn new(hour: u8, minute: u8) -> Option<Self> {
        if hour < 24 && minute < 60 {
            Some(Self { hour, minute })
        } else {
            None
        }
    }

    /// Hour of day, `0..=23`.
    #[must_use]
    pub const fn hour(self) -> u8 {
        self.hour
    }

    /// Minute of hour, `0..=59`.
    #[must_use]
    pub const fn minute(self) -> u8 {
        self.minute
    }

    /// Decode a `Clock` from the raw minute and hour registers of a DS3231-class
    /// RTC. Both are BCD; the hour register is dual-format (bit 6 = 12-hour
    /// mode, in which bit 5 is PM and bit 4 is the tens digit; otherwise bits
    /// 5–4 are the tens digit for 24-hour mode). Both forms normalize to
    /// 24-hour. Returns `None` on any out-of-range nibble or hour — a garbage
    /// read from a missing/floating chip decodes to no time rather than a wrong
    /// one. The seconds register is not consumed; the clock is minute-resolution.
    ///
    /// Kept here (not in the firmware driver) so this fiddly conversion is
    /// host-testable, mirroring [`Orientation::from_gravity`](crate::Orientation::from_gravity).
    #[must_use]
    pub const fn from_ds3231_registers(minute_reg: u8, hour_reg: u8) -> Option<Self> {
        let Some(minute) = decode_bcd_0_59(minute_reg) else {
            return None;
        };
        let Some(hour) = decode_ds3231_hour(hour_reg) else {
            return None;
        };
        Self::new(hour, minute)
    }

    /// Encode this time into DS3231 minute and hour registers (BCD, 24-hour
    /// mode — bit 6 clear), for the set-clock write path. The inverse of
    /// [`from_ds3231_registers`](Self::from_ds3231_registers); the caller writes
    /// the seconds register to zero itself. Kept here with the decoder so the
    /// round-trip is host-testable.
    #[must_use]
    pub const fn to_ds3231_registers(self) -> (u8, u8) {
        let minute_reg = ((self.minute / 10) << 4) | (self.minute % 10);
        let hour_reg = ((self.hour / 10) << 4) | (self.hour % 10);
        (minute_reg, hour_reg)
    }
}

impl core::fmt::Display for Clock {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

/// Decode a BCD register into `0..=59` (a DS3231 seconds or minutes register):
/// high nibble tens (`0..=5`), low nibble units (`0..=9`). `None` for an
/// invalid nibble.
const fn decode_bcd_0_59(reg: u8) -> Option<u8> {
    let tens = (reg >> 4) & 0x07;
    let units = reg & 0x0F;
    if tens <= 5 && units <= 9 {
        Some(tens * 10 + units)
    } else {
        None
    }
}

/// Decode a DS3231 hour register into `0..=23`, normalizing both the 12- and
/// 24-hour encodings (see [`Clock::from_ds3231_registers`]). `None` for an
/// out-of-range value.
const fn decode_ds3231_hour(reg: u8) -> Option<u8> {
    let units = reg & 0x0F;
    if units > 9 {
        return None;
    }
    if reg & 0x40 != 0 {
        // 12-hour mode: 1–12 with an AM/PM flag; normalize to 0–23.
        let pm = reg & 0x20 != 0;
        let hour12 = ((reg >> 4) & 0x01) * 10 + units;
        match (hour12, pm) {
            (12, false) => Some(0),                         // 12 AM = 00:00
            (12, true) => Some(12),                         // 12 PM = 12:00
            (h, false) if h >= 1 && h <= 11 => Some(h),     // 1–11 AM
            (h, true) if h >= 1 && h <= 11 => Some(h + 12), // 1–11 PM = 13–23
            _ => None,
        }
    } else {
        // 24-hour mode: high nibble is tens (0–2).
        let hour = ((reg >> 4) & 0x03) * 10 + units;
        if hour <= 23 {
            Some(hour)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_is_zero_padded_24_hour_time() {
        assert_eq!(
            alloc::format!("{}", Clock::new(0, 5).expect("valid")),
            "00:05"
        );
        assert_eq!(
            alloc::format!("{}", Clock::new(23, 59).expect("valid")),
            "23:59"
        );
    }

    #[test]
    fn new_accepts_the_range_bounds() {
        assert_eq!(
            Clock::new(0, 0).map(|c| (c.hour(), c.minute())),
            Some((0, 0))
        );
        assert_eq!(
            Clock::new(23, 59).map(|c| (c.hour(), c.minute())),
            Some((23, 59))
        );
    }

    #[test]
    fn new_rejects_an_out_of_range_hour() {
        assert_eq!(Clock::new(24, 0), None);
    }

    #[test]
    fn new_rejects_an_out_of_range_minute() {
        assert_eq!(Clock::new(12, 60), None);
    }

    /// Encode `value` (0–99) as a BCD byte, the RTC's on-wire format.
    fn bcd(value: u8) -> u8 {
        ((value / 10) << 4) | (value % 10)
    }

    #[test]
    fn from_registers_decodes_24h_mode() {
        // 14:37 in 24-hour mode (bit 6 clear): plain BCD.
        let clock = Clock::from_ds3231_registers(bcd(37), bcd(14)).expect("valid");
        assert_eq!((clock.hour(), clock.minute()), (14, 37));
    }

    #[test]
    fn from_registers_decodes_midnight_and_end_of_day() {
        let midnight = Clock::from_ds3231_registers(bcd(0), bcd(0)).expect("valid");
        assert_eq!((midnight.hour(), midnight.minute()), (0, 0));
        let end = Clock::from_ds3231_registers(bcd(59), bcd(23)).expect("valid");
        assert_eq!((end.hour(), end.minute()), (23, 59));
    }

    #[test]
    fn from_registers_normalizes_12h_pm_to_24h() {
        // 12-hour mode (bit 6 set) | PM (bit 5 set) | hour 3 -> 15:00.
        let hour_reg = 0x40 | 0x20 | bcd(3);
        let clock = Clock::from_ds3231_registers(bcd(0), hour_reg).expect("valid");
        assert_eq!(clock.hour(), 15, "3 PM normalizes to 15:00");
    }

    #[test]
    fn from_registers_maps_12h_noon_and_midnight() {
        // 12 AM (12-hour, no PM flag) is 00:00; 12 PM is 12:00.
        let twelve_am = 0x40 | bcd(12);
        assert_eq!(
            Clock::from_ds3231_registers(bcd(0), twelve_am).map(Clock::hour),
            Some(0),
            "12 AM is midnight, not 12:00"
        );
        let twelve_pm = 0x40 | 0x20 | bcd(12);
        assert_eq!(
            Clock::from_ds3231_registers(bcd(0), twelve_pm).map(Clock::hour),
            Some(12),
            "12 PM is noon"
        );
    }

    #[test]
    fn from_registers_rejects_a_garbage_read() {
        // 0xFF on a floating/absent bus must not decode to a plausible time.
        assert_eq!(Clock::from_ds3231_registers(0xFF, 0xFF), None);
        // A minute whose units nibble is 0xA is invalid BCD.
        assert_eq!(Clock::from_ds3231_registers(0x0A, bcd(10)), None);
    }

    #[test]
    fn to_registers_round_trips_through_from_registers() {
        // Every valid time must survive encode -> decode unchanged, and the
        // hour register must stay in 24-hour mode (bit 6 clear).
        for hour in 0..24 {
            for minute in [0u8, 1, 9, 10, 37, 59] {
                let clock = Clock::new(hour, minute).unwrap();
                let (min_reg, hour_reg) = clock.to_ds3231_registers();
                assert_eq!(hour_reg & 0x40, 0, "encodes 24-hour mode");
                assert_eq!(
                    Clock::from_ds3231_registers(min_reg, hour_reg),
                    Some(clock),
                    "round-trip {hour:02}:{minute:02}"
                );
            }
        }
    }
}
