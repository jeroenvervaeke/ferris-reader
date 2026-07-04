//! ferris-core: the platform-independent heart of the e-reader.
//!
//! Design rule: everything in this crate is a deterministic state machine.
//! Input events go in, framebuffer updates and panel refreshes come out.
//! No clocks, no threads, no hardware — those live behind `ferris-hal`
//! traits and in the async shell ([`runner`]) that the firmware (Embassy)
//! and the emulator both wrap around [`app::App`].
//!
//! This is what makes full UI-flow tests possible: the emulator drives the
//! exact same `App` the device runs, synchronously and reproducibly.

#![no_std]

extern crate alloc;

pub mod activity;
pub mod app;
pub mod framebuffer;
pub mod runner;

mod activities;

pub use activity::{Ctx, Event};
pub use app::App;
pub use framebuffer::{FrameBuffer, Rotation};

/// Firmware name/version shown in the UI.
pub const FIRMWARE_NAME: &str = "ferris-reader";
pub const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");
