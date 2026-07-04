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

/// The supported device models. Both are ESP32-C3 boards with the same
/// pinout; they differ in panel controller/geometry and peripherals (see
/// [`DeviceCapabilities`] and [`PanelGeometry`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceModel {
    /// Xteink X3: UC8253 792x528 panel, IMU (tilt page turn), BQ27220 fuel
    /// gauge, external RTC.
    X3,
    /// Xteink X4: SSD1677 800x480 panel, the baseline device.
    X4,
}

impl DeviceModel {
    pub const fn name(self) -> &'static str {
        match self {
            DeviceModel::X3 => "Xteink X3",
            DeviceModel::X4 => "Xteink X4",
        }
    }

    /// Native panel geometry. Values from the freeink-sdk board profiles
    /// (`BoardConfig.h`: XTEINK_X3 = UC8253 792x528, XTEINK_X4 = SSD1677
    /// 800x480).
    pub const fn geometry(self) -> PanelGeometry {
        match self {
            DeviceModel::X3 => PanelGeometry {
                width: 792,
                height: 528,
            },
            DeviceModel::X4 => PanelGeometry {
                width: 800,
                height: 480,
            },
        }
    }
}

/// Native (landscape) panel dimensions in pixels. Width is always a multiple
/// of 8 on these panels, so rows pack evenly into bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelGeometry {
    pub width: u32,
    pub height: u32,
}

impl PanelGeometry {
    /// Bytes per packed 1bpp row.
    pub const fn stride(self) -> usize {
        (self.width as usize) / 8
    }

    /// Total packed 1bpp frame size (X4: 48,000 bytes; X3: 52,272 bytes).
    pub const fn frame_bytes(self) -> usize {
        self.stride() * self.height as usize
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

/// E-ink refresh strategies, using the freeink-sdk waveform names
/// (`PanelDriver.h`: Full / Half / Fast).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    /// Full quality flash: slow (hundreds of ms), clears ghosting.
    Full,
    /// Scrub bank: drives every pixel to target regardless of the previous
    /// frame; the X3's wake transition and grayscale-revert path.
    Half,
    /// Fast differential update against the previous frame; accumulates
    /// ghosting.
    Fast,
}

/// The e-ink panel as seen by the application core.
///
/// The core owns the framebuffer (as on hardware: one buffer, single-buffer
/// mode) and hands the packed native-orientation bits to the panel to
/// display. Implementations: SPI panel driver in firmware, frame recorder in
/// the emulator.
pub trait EinkPanel {
    /// Present a packed 1bpp frame (row-major, MSB-first, bit set = black
    /// ink) of exactly `geometry().frame_bytes()` bytes for the panel's
    /// device, using the given refresh mode.
    fn push_frame(&mut self, frame: &[u8], mode: RefreshMode);
}
