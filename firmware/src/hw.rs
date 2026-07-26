//! Xteink X3/X4 hardware constants.
//!
//! Every value here matches the Xteink X3/X4 hardware and the stock
//! (freeink-sdk) board profiles (`BoardConfig.h`) — do not invent pins.

/// X3 I2C bus clock frequency (kHz).
pub const X3_I2C_FREQ_KHZ: u32 = 400;

/// TI BQ27220 fuel gauge.
pub const I2C_ADDR_BQ27220: u8 = 0x55;
pub const BQ27220_SOC_REG: u8 = 0x2C; // StateOfCharge (%)
pub const BQ27220_CUR_REG: u8 = 0x0C; // Current (signed mA)
pub const BQ27220_VOLT_REG: u8 = 0x08; // Voltage (mV)

/// Analog DS3231 RTC. Time registers are BCD; the hour register also carries a
/// 12/24-hour mode bit (see `probe::read_clock`).
pub const I2C_ADDR_DS3231: u8 = 0x68;
pub const DS3231_SEC_REG: u8 = 0x00; // Seconds (BCD)
pub const DS3231_MIN_REG: u8 = 0x01; // Minutes (BCD)
pub const DS3231_HOUR_REG: u8 = 0x02; // Hours (BCD + 12/24h mode bit)
pub const DS3231_CONTROL_REG: u8 = 0x0E; // Control (bit7 EOSC: 0 = oscillator on)
pub const DS3231_STATUS_REG: u8 = 0x0F; // Status (bit7 OSF: oscillator-stop flag)

/// QST QMI8658 IMU.
pub const I2C_ADDR_QMI8658: u8 = 0x6B;
pub const I2C_ADDR_QMI8658_ALT: u8 = 0x6A;
pub const QMI8658_WHO_AM_I_REG: u8 = 0x00;
pub const QMI8658_WHO_AM_I_VALUE: u8 = 0x05;
