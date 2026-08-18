//! Hardware abstraction layer for ferris-reader.
//!
//! Everything the application core knows about hardware lives here, as plain
//! types and traits. The firmware crate implements these against real
//! ESP32-C3 peripherals (via esp-hal + Embassy); the emulator implements them
//! in pure Rust on the host. `ferris-core` only ever sees this boundary,
//! which is what makes headless UI-flow testing possible.
//!
//! Split by hardware boundary — device, input, display, and storage — as
//! traits rather than singletons, one module per boundary, re-exported flat
//! so callers write `ferris_hal::DeviceModel`.

#![no_std]

extern crate alloc;

mod clock;
mod device;
mod display;
mod input;
mod orientation;
mod power;
mod storage;

pub use clock::Clock;
pub use device::{DeviceCapabilities, DeviceModel, PanelGeometry};
pub use display::{
    resolve_initial_refresh_mode, resolve_ssd1677_refresh_mode, ssd1677_sequence, BusyHook,
    EinkPanel, GrayPlane, PackedFrame, PanelSlot, RefreshMode, SleepingPanel, Ssd1677Profile,
};
pub use input::{Button, InputEvent};
pub use orientation::Orientation;
pub use power::{
    counter_words, mcu_light_sleep_allowed, resume_counter_without_skipping_alarm, uart_tx_idle,
    x4_battery_percent, BatteryReading,
};
pub use storage::{AsyncStorage, DirEntry, Storage, StorageError, SETTINGS_MAX_BYTES};
