//! QST QMI8658 accelerometer driver.
//!
//! Register facts are from the QMI8658A/C datasheet (QST Document #13-52-25 /
//! 13-52-27), accelerometer-only: CTRL1 turns on I2C register auto-increment
//! (little-endian) so the 6 accel bytes read in one burst, CTRL2 selects ±2g
//! at 125Hz, CTRL7 powers the accelerometer on (the gyro stays off). Output
//! is a little-endian block starting at 0x35.
//!
//! The QMI8658's native axes are, on the X3, already the canonical device
//! frame that [`ferris_hal::Orientation`] expects — **+X toward the top edge,
//! +Y toward the left edge, +Z out of the screen** (calibrated on hardware by
//! holding the device in each pose and reading the dominant ±1g axis), so a
//! raw [`Accel`] feeds `Orientation::from_gravity` with no remap.
//!
//! There is no runtime consumer yet — the accelerometer is read once at boot
//! to confirm the sensor works. This is the hardware half of a future
//! orientation feature (e.g. auto-rotate); the X3 has the IMU
//! ([`ferris_hal::DeviceCapabilities::imu`]).

use esp_hal::i2c::master::I2c;
use esp_hal::Blocking;

use crate::hw;

const REG_CTRL1: u8 = 0x02;
const REG_CTRL2: u8 = 0x03;
const REG_CTRL7: u8 = 0x08;
/// First of the 6-byte little-endian accel block (AX_L..AZ_H).
const REG_ACC_XOUT_L: u8 = 0x35;

/// CTRL1: bit6 ADDR_AI (register auto-increment for the burst read); BE=0
/// keeps output little-endian, matching the reads below.
const CTRL1_ADDR_AI: u8 = 0x40;
/// CTRL2: aFS ±2g (0x00) | aODR 125Hz (0x06). 125Hz stays ahead of the poll
/// cadence so every read sees a fresh sample, at a fraction of full-rate
/// power.
const CTRL2_ACC_2G_125HZ: u8 = 0x06;
/// CTRL7: aEN — accelerometer on, gyro off.
const CTRL7_ACC_ENABLE: u8 = 0x01;

/// A raw accelerometer sample, in signed LSB counts on each axis. At the ±2g
/// full scale selected above, 16384 LSB = 1g (datasheet).
#[derive(Debug, Clone, Copy)]
pub struct Accel {
    pub x: i16,
    pub y: i16,
    pub z: i16,
}

/// The X3's QMI8658, configured for accelerometer reads and bound to the
/// address it answered on (0x6B or the 0x6A fallback).
pub struct Qmi8658 {
    addr: u8,
}

impl Qmi8658 {
    /// Probe both known addresses, verify WHO_AM_I, and configure the
    /// accelerometer. Returns `None` if the chip does not answer (an X4, or a
    /// wiring fault): the caller then simply produces no tilt input.
    pub fn init(i2c: &mut I2c<'_, Blocking>) -> Option<Self> {
        let addr = [hw::I2C_ADDR_QMI8658, hw::I2C_ADDR_QMI8658_ALT]
            .into_iter()
            .find(|&a| {
                read_reg(i2c, a, hw::QMI8658_WHO_AM_I_REG) == Some(hw::QMI8658_WHO_AM_I_VALUE)
            })?;
        write_reg(i2c, addr, REG_CTRL1, CTRL1_ADDR_AI)?;
        write_reg(i2c, addr, REG_CTRL2, CTRL2_ACC_2G_125HZ)?;
        write_reg(i2c, addr, REG_CTRL7, CTRL7_ACC_ENABLE)?;
        Some(Self { addr })
    }

    /// Read the current raw accelerometer sample. `None` on an I2C error — a
    /// dropped sample, the caller just polls again.
    pub fn read(&self, i2c: &mut I2c<'_, Blocking>) -> Option<Accel> {
        let mut buf = [0u8; 6];
        i2c.write_read(self.addr, &[REG_ACC_XOUT_L], &mut buf)
            .ok()?;
        Some(Accel {
            x: i16::from_le_bytes([buf[0], buf[1]]),
            y: i16::from_le_bytes([buf[2], buf[3]]),
            z: i16::from_le_bytes([buf[4], buf[5]]),
        })
    }
}

fn read_reg(i2c: &mut I2c<'_, Blocking>, addr: u8, reg: u8) -> Option<u8> {
    let mut buf = [0u8; 1];
    i2c.write_read(addr, &[reg], &mut buf).ok()?;
    Some(buf[0])
}

fn write_reg(i2c: &mut I2c<'_, Blocking>, addr: u8, reg: u8, value: u8) -> Option<()> {
    i2c.write(addr, &[reg, value]).ok()
}
