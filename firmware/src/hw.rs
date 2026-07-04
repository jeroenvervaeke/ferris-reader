//! Xteink X3/X4 hardware constants.
//!
//! Every value here is lifted verbatim from the CrossPoint C++ firmware,
//! `crosspoint-reader/lib/hal/HalGPIO.h` — do not invent pins. Values that
//! are NOT known yet (button GPIOs, panel controller init) live in the
//! freeink-sdk `InputManager` / `EInkDisplay` sources and are marked TODO at
//! their use sites.

// The pin numbers are reference documentation: esp-hal binds pins as typed
// peripheral singletons (`peripherals.GPIO8`), so these constants cannot be
// consumed in code — main.rs must stay in sync with this table.
#![allow(dead_code)]

/// Display SPI pins (custom pins, not hardware SPI defaults).
pub const EPD_SCLK: u8 = 8;
pub const EPD_MOSI: u8 = 10;
pub const EPD_CS: u8 = 21;
pub const EPD_DC: u8 = 4;
pub const EPD_RST: u8 = 5;
pub const EPD_BUSY: u8 = 6;
/// Shared between SD card and display.
pub const SPI_MISO: u8 = 7;

/// X3 I2C bus (fuel gauge + RTC + IMU).
pub const X3_I2C_SDA: u8 = 20;
pub const X3_I2C_SCL: u8 = 0;
pub const X3_I2C_FREQ_KHZ: u32 = 400;

/// TI BQ27220 fuel gauge.
pub const I2C_ADDR_BQ27220: u8 = 0x55;
pub const BQ27220_SOC_REG: u8 = 0x2C; // StateOfCharge (%)
pub const BQ27220_CUR_REG: u8 = 0x0C; // Current (signed mA)
pub const BQ27220_VOLT_REG: u8 = 0x08; // Voltage (mV)

/// Analog DS3231 RTC.
pub const I2C_ADDR_DS3231: u8 = 0x68;
pub const DS3231_SEC_REG: u8 = 0x00; // Seconds (BCD)

/// QST QMI8658 IMU.
pub const I2C_ADDR_QMI8658: u8 = 0x6B;
pub const I2C_ADDR_QMI8658_ALT: u8 = 0x6A;
pub const QMI8658_WHO_AM_I_REG: u8 = 0x00;
pub const QMI8658_WHO_AM_I_VALUE: u8 = 0x05;
