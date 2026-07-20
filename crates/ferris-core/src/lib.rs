//! ferris-core: the platform-independent heart of the e-reader.
//!
//! Design rule: everything in this crate is a deterministic state machine.
//! Input events go in, framebuffer updates and panel refreshes come out.
//! No clocks, no threads, no hardware, no executors — those live behind
//! `ferris-hal` traits and in the shells (the Embassy firmware and the
//! emulator) that drive [`app::App`].
//!
//! This is what makes full UI-flow tests possible: the emulator drives the
//! exact same `App` the device runs, synchronously and reproducibly.
//!
//! # Module map (suggested reading order)
//!
//! - [`activity`] — the model: the [`activity::Activity`] trait, plus
//!   [`activity::Outcome`] / [`activity::RenderRequest`] (what handling an
//!   event may produce). Glossary: `ActivityKind` is the navigation token,
//!   `Activity` is the behavior trait, `ActivityState` (in `activities/`)
//!   is the live instance on the stack.
//! - `activities/` — the screens (boot, home, about) and the closed
//!   `ActivityState` dispatch enum.
//! - [`app`] — the activity stack and the refresh policy (navigation
//!   flashes full; within a screen, activities request fast/full).
//! - [`framebuffer`] — the single per-device 1bpp buffer, rotation-aware
//!   logical drawing, `embedded-graphics` integration.
//! - [`settings`] — the user settings schema, the physical→logical front
//!   button remap, and the self-validating persistence blob (a
//!   `ferris-hal::SettingsStore` moves the bytes; shells persist when
//!   [`app::App::take_dirty_settings`] reports a change).

#![no_std]
// This crate is deterministic logic over untrusted input (EPUB bytes, persisted
// state) — a panic here crashes the device. Forbid the panic-prone escape
// hatches: `unwrap`/`expect` (use `?`/`let-else`/fallbacks) and raw
// indexing/slicing (use `.get(..)`/iterators, so out-of-bounds is impossible by
// construction, not by hand-checked reasoning). `forbid` bans even a local
// `#[allow]`. Hardware crates (`ferris-hal`) and the shells keep them for real
// invariants; tests are exempt (`not(test)`), where `unwrap` reads clearly.
#![cfg_attr(
    not(test),
    forbid(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::string_slice,
    )
)]

extern crate alloc;

pub mod activity;
pub mod app;
pub mod debug;
pub mod framebuffer;
pub mod layout;
pub mod present;
pub mod progress;
pub mod recents;
pub mod render;
pub mod settings;
pub mod state_paths;
pub mod typography;

mod activities;
pub mod book;
mod refresh;
mod ui;

/// The document model the reader pages over — the content IR, the [`doc::Document`]
/// streaming trait, and the [`doc::paginate::Pager`] layout engine.
pub mod doc;

#[cfg(test)]
mod test_support;

pub use activity::{Ctx, Event};
pub use app::App;
pub use framebuffer::{FrameBuffer, Rotation};
pub use settings::Settings;

/// Firmware name/version shown in the UI.
pub const FIRMWARE_NAME: &str = "ferris-reader";
pub const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");

// The version string is rendered into a fixed-capacity heapless::String<32>
// (with a "v" prefix) on the boot screen; a long version must fail the
// build, not silently truncate on screen.
const _: () = assert!(FIRMWARE_VERSION.len() <= 30);
