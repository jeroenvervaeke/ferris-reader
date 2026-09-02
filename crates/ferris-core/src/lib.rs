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
//!   `ferris_hal::Storage` moves the bytes; shells persist when
//!   [`app::App::pending_settings`] reports a change).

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

/// One compile-time-selected profiling scope, named by a [`profile::Stage`]
/// variant — a misspelled or removed stage is a build error, not a span the
/// firmware's collector silently drops. With `bench-profile` absent this
/// expands to nothing and pulls no profiling code into production firmware.
#[cfg(feature = "bench-profile")]
macro_rules! profile_scope {
    ($stage:ident) => {
        let _profile_span = crate::profile::Scope::new(crate::profile::Stage::$stage);
    };
}

#[cfg(not(feature = "bench-profile"))]
macro_rules! profile_scope {
    ($stage:ident) => {};
}

pub(crate) use profile_scope;

/// Minimal profiling hook used by benchmark firmware. This deliberately has
/// tracing-style RAII spans without tracing-core's allocator and atomic
/// dispatcher, neither of which is appropriate for the ESP32-C3 target.
///
/// The [`profile::Stage`] vocabulary is compiled unconditionally (it is pure
/// data the shells' no-op facades can still name); the hook machinery exists
/// only under `bench-profile`.
pub mod profile {
    macro_rules! stages {
        ($($variant:ident => $name:literal,)+) => {
            /// One profiled stage. A closed, compile-time set: collectors size
            /// their aggregate tables by [`Stage::COUNT`] and index them by
            /// discriminant — no name matching at runtime, and the span
            /// vocabulary cannot drift from the collector's table (renames
            /// and removals fail the build at the call site).
            ///
            /// Report *names* (the wire/JSON strings in profile records) stay
            /// stable through [`Stage::name`], independent of variant order.
            #[derive(Debug, Clone, Copy, PartialEq, Eq)]
            #[repr(u8)]
            pub enum Stage {
                $($variant),+
            }

            impl Stage {
                /// Every stage, in discriminant order (declaration order).
                pub const ALL: &'static [Stage] = &[$(Stage::$variant),+];

                /// How many stages exist — the collector's table size.
                pub const COUNT: usize = Stage::ALL.len();

                /// This stage's dense table index.
                #[must_use]
                pub const fn index(self) -> usize {
                    self as usize
                }

                /// The stable report label for this stage.
                #[must_use]
                pub const fn name(self) -> &'static str {
                    match self {
                        $(Stage::$variant => $name),+
                    }
                }
            }
        };
    }

    stages! {
        AppOpenBook => "app.open_book",
        ReaderOpen => "reader.open",
        BookOpenEpub => "book.open_epub",
        ProgressLoad => "progress.load",
        PagemapLoad => "pagemap.load",
        PagemapPoll => "pagemap.poll",
        PagerOpen => "pager.open",
        PagerResume => "pager.resume",
        PagerSeek => "pager.seek",
        BuildPoll => "build.poll",
        DecodeApply => "decode.apply",
        XhtmlPush => "xhtml.push",
        ImageInit => "image.init",
        ImageStep => "image.step",
        ImageLoad => "image.load",
        PageImagesSync => "page_images.sync",
        AppScene => "app.scene",
        RenderExecute => "render.execute",
        SdReadFile => "sd.read_file",
        SdReadAt => "sd.read_at",
        SdWriteFile => "sd.write_file",
        SdWriteAt => "sd.write_at",
        SdAppendFile => "sd.append_file",
        SdMetadata => "sd.metadata",
    }

    #[cfg(feature = "bench-profile")]
    pub use hooks::{set_hooks, Hooks, Scope};

    #[cfg(feature = "bench-profile")]
    mod hooks {
        use core::cell::Cell;

        use critical_section::Mutex;

        use super::Stage;

        /// Firmware callbacks installed once, before the executor starts
        /// polling application futures.
        #[derive(Clone, Copy)]
        pub struct Hooks {
            pub enter: fn(Stage),
            pub exit: fn(Stage),
        }

        static HOOKS: Mutex<Cell<Option<Hooks>>> = Mutex::new(Cell::new(None));

        /// Install the platform clock and aggregate collector callbacks.
        pub fn set_hooks(hooks: Hooks) {
            critical_section::with(|cs| HOOKS.borrow(cs).set(Some(hooks)));
        }

        fn hooks() -> Option<Hooks> {
            critical_section::with(|cs| HOOKS.borrow(cs).get())
        }

        /// A stage that reports its elapsed and self time when dropped.
        pub struct Scope {
            stage: Stage,
            entered: bool,
        }

        impl Scope {
            pub fn new(stage: Stage) -> Self {
                let entered = if let Some(hooks) = hooks() {
                    (hooks.enter)(stage);
                    true
                } else {
                    false
                };
                Self { stage, entered }
            }
        }

        impl Drop for Scope {
            fn drop(&mut self) {
                if self.entered {
                    if let Some(hooks) = hooks() {
                        (hooks.exit)(self.stage);
                    }
                }
            }
        }
    }
}

pub mod activity;
pub mod app;
pub mod debug;
pub mod decoder;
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
pub use app::{App, ReaderContentsState, ReaderPageState};
pub use framebuffer::{FrameBuffer, Rotation};
pub use settings::Settings;

/// A choice between the next and previous value or item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

const _: () = assert!(core::mem::size_of::<Direction>() == core::mem::size_of::<bool>());

/// Firmware name/version shown in the UI.
pub const FIRMWARE_NAME: &str = "ferris-reader";
pub const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");

// The version string is rendered into a fixed-capacity heapless::String<32>
// (with a "v" prefix) on the boot screen; a long version must fail the
// build, not silently truncate on screen.
const _: () = assert!(FIRMWARE_VERSION.len() <= 30);
