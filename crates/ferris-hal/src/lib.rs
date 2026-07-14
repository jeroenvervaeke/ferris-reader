//! Hardware abstraction layer for ferris-reader.
//!
//! Everything the application core knows about hardware lives here, as plain
//! types and traits. The firmware crate implements these against real
//! ESP32-C3 peripherals (via esp-hal + Embassy); the emulator implements them
//! in pure Rust on the host. `ferris-core` only ever sees this boundary,
//! which is what makes headless UI-flow testing possible.
//!
//! Mirrors the C++ CrossPoint HAL layering (`lib/hal/HalGPIO.h`,
//! `lib/hal/HalDisplay.h`, `lib/hal/HalStorage.h`) but as traits instead of
//! singletons. One module per boundary — device, input, display, and storage
//! — re-exported flat so callers write `ferris_hal::DeviceModel`.

#![no_std]

mod clock;
mod device;
mod display;
mod input;
mod orientation;
mod power;
mod storage;

pub use clock::Clock;
pub use device::{DeviceCapabilities, DeviceModel, PanelGeometry};
pub use display::{EinkPanel, PackedFrame, RefreshMode, SleepingPanel};
pub use input::{Button, InputEvent};
pub use orientation::Orientation;
pub use power::BatteryReading;
pub use storage::{DirEntry, Storage, StorageError, SETTINGS_MAX_BYTES};
