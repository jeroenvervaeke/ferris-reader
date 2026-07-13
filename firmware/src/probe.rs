//! X3 peripheral probe + battery readout over I2C.
//!
//! Direct port of the X3 fingerprint logic in
//! `crosspoint-reader/lib/hal/HalGPIO.cpp` (`X3GPIO` namespace): each chip is
//! identified not just by ACKing its address but by a signature check on a
//! real register read, so a floating bus can't produce false positives.

use esp_hal::i2c::master::I2c;
use esp_hal::Blocking;
use ferris_hal::BatteryReading;

use crate::hw;

#[derive(Debug, Default, Clone, Copy)]
pub struct ProbeResult {
    pub bq27220: bool,
    pub ds3231: bool,
    pub qmi8658: bool,
}

impl ProbeResult {
    pub fn score(&self) -> u8 {
        self.bq27220 as u8 + self.ds3231 as u8 + self.qmi8658 as u8
    }
}

fn read_reg8(i2c: &mut I2c<'_, Blocking>, addr: u8, reg: u8) -> Option<u8> {
    let mut buf = [0u8; 1];
    i2c.write_read(addr, &[reg], &mut buf).ok()?;
    Some(buf[0])
}

fn read_reg16_le(i2c: &mut I2c<'_, Blocking>, addr: u8, reg: u8) -> Option<u16> {
    let mut buf = [0u8; 2];
    i2c.write_read(addr, &[reg], &mut buf).ok()?;
    Some(u16::from_le_bytes(buf))
}

/// Fuel gauge: StateOfCharge must be a plausible percentage and the cell
/// voltage must be in a li-ion range (2.5–5.0V).
fn probe_bq27220(i2c: &mut I2c<'_, Blocking>) -> bool {
    let Some(soc) = read_reg16_le(i2c, hw::I2C_ADDR_BQ27220, hw::BQ27220_SOC_REG) else {
        return false;
    };
    if soc > 100 {
        return false;
    }
    match read_reg16_le(i2c, hw::I2C_ADDR_BQ27220, hw::BQ27220_VOLT_REG) {
        Some(mv) => (2500..=5000).contains(&mv),
        None => false,
    }
}

/// RTC: the seconds register must decode as valid BCD (0–59).
fn probe_ds3231(i2c: &mut I2c<'_, Blocking>) -> bool {
    let Some(sec) = read_reg8(i2c, hw::I2C_ADDR_DS3231, hw::DS3231_SEC_REG) else {
        return false;
    };
    let tens = (sec >> 4) & 0x07;
    let ones = sec & 0x0F;
    tens <= 5 && ones <= 9
}

/// IMU: WHO_AM_I must match, on either the primary or fallback address.
fn probe_qmi8658(i2c: &mut I2c<'_, Blocking>) -> bool {
    for addr in [hw::I2C_ADDR_QMI8658, hw::I2C_ADDR_QMI8658_ALT] {
        if read_reg8(i2c, addr, hw::QMI8658_WHO_AM_I_REG) == Some(hw::QMI8658_WHO_AM_I_VALUE) {
            return true;
        }
    }
    false
}

pub fn run_probe_pass(i2c: &mut I2c<'_, Blocking>) -> ProbeResult {
    ProbeResult {
        bq27220: probe_bq27220(i2c),
        ds3231: probe_ds3231(i2c),
        qmi8658: probe_qmi8658(i2c),
    }
}

/// Read a battery sample from the BQ27220 (X3 only). State of charge is
/// clamped to `0..=100` for the fixed-width `percent` the app renders.
pub fn read_battery(i2c: &mut I2c<'_, Blocking>) -> Option<BatteryReading> {
    let soc = read_reg16_le(i2c, hw::I2C_ADDR_BQ27220, hw::BQ27220_SOC_REG)?;
    let mv = read_reg16_le(i2c, hw::I2C_ADDR_BQ27220, hw::BQ27220_VOLT_REG)?;
    let ma = read_reg16_le(i2c, hw::I2C_ADDR_BQ27220, hw::BQ27220_CUR_REG)? as i16;
    Some(BatteryReading {
        percent: soc.min(100) as u8,
        millivolts: mv,
        milliamps: ma,
    })
}
