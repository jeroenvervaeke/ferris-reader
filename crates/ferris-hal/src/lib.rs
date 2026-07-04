//! Hardware abstraction layer for ferris-reader.
//!
//! Everything the application core knows about hardware lives here, as plain
//! types and traits. The firmware crate implements these against real
//! ESP32-C3 peripherals (via esp-hal + Embassy); the emulator implements them
//! in pure Rust on the host. `ferris-core` only ever sees this boundary,
//! which is what makes headless UI-flow testing possible.
//!
//! Mirrors the C++ CrossPoint HAL layering (`lib/hal/HalGPIO.h`,
//! `lib/hal/HalDisplay.h`) but as traits instead of singletons.

#![no_std]

/// The supported device models. Both are ESP32-C3 with an 800x480 1bpp
/// e-ink panel; they differ in panel timing and peripherals (see
/// [`DeviceCapabilities`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceModel {
    /// Xteink X3: IMU (tilt page turn), BQ27220 fuel gauge, external RTC,
    /// slower full-refresh panel behaviour.
    X3,
    /// Xteink X4: the baseline device.
    X4,
}

impl DeviceModel {
    pub const fn name(self) -> &'static str {
        match self {
            DeviceModel::X3 => "Xteink X3",
            DeviceModel::X4 => "Xteink X4",
        }
    }
}

/// Peripheral capabilities that differ between device models.
///
/// Derived from the C++ device fingerprint probe
/// (`crosspoint-reader/lib/hal/HalGPIO.cpp`, X3 probe scores bq/rtc/imu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceCapabilities {
    /// Accelerometer present (X3 tilt page-turn).
    pub imu: bool,
    /// BQ27220 battery fuel gauge (X3); X4 estimates from an ADC rail.
    pub fuel_gauge: bool,
    /// External RTC chip (X3).
    pub rtc: bool,
}

/// Physical buttons, mirroring `HalGPIO::BTN_*` in the C++ firmware.
/// Logical remapping (Back/Confirm swap, page-turn side swap) is an
/// application-core concern layered on top, exactly like C++
/// `MappedInputManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Back,
    Confirm,
    Left,
    Right,
    /// Side button (upper).
    Up,
    /// Side button (lower).
    Down,
    Power,
}

/// Tilt gesture direction reported by the IMU (X3 only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TiltDirection {
    Forward,
    Backward,
}

/// A single input event delivered to the application core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Press(Button),
    LongPress(Button),
    /// IMU tilt gesture. Only ever produced on devices where
    /// [`DeviceCapabilities::imu`] is true.
    Tilt(TiltDirection),
}

/// E-ink refresh strategies, mirroring the C++ `RefreshMode` handled by
/// `HalDisplay` (FULL / partial / HALF fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    /// Full inversion flash: slow (hundreds of ms), clears ghosting.
    Full,
    /// Differential update: fast, accumulates ghosting.
    Partial,
    /// Half refresh: middle ground, X3 needs special preconditioning here
    /// (see `HalDisplay.cpp` X3 grayscale settle pass).
    Half,
}

/// Native panel geometry shared by both supported devices.
pub const PANEL_WIDTH: u32 = 800;
pub const PANEL_HEIGHT: u32 = 480;
/// 800 * 480 / 8 — one bit per pixel, matching the single 48KB framebuffer
/// budget on the real hardware.
pub const FRAME_BYTES: usize = (PANEL_WIDTH as usize * PANEL_HEIGHT as usize) / 8;

/// The e-ink panel as seen by the application core.
///
/// The core owns the framebuffer (as on hardware: one 48KB buffer, single
/// buffer mode) and hands the packed native-orientation bits to the panel to
/// display. Implementations: SPI panel driver in firmware, frame recorder in
/// the emulator.
pub trait EinkPanel {
    /// Present a packed 1bpp frame (row-major, MSB-first, bit set = black
    /// ink) of exactly [`FRAME_BYTES`] bytes, using the given refresh mode.
    fn push_frame(&mut self, frame: &[u8], mode: RefreshMode);
}
