//! Xteink X3/X4 emulator.
//!
//! Runs the real `ferris-core` application against emulated peripherals:
//! an [`EmulatedPanel`] that records every frame and refresh, and a device
//! profile that models what actually differs between the X3 and the X4.
//!
//! Two modes:
//! - **Headless** ([`Emulator`]): synchronous, deterministic; drives `App`
//!   directly for UI-flow tests. No window, no clock, no flakiness.
//! - **Interactive** (`ferris-emulator` binary): serves the screen and
//!   buttons to a browser so a human can click through the UI.

mod panel;
mod profile;
mod snapshot;

use ferris_core::activity::{Ctx, Event};
use ferris_core::{App, FrameBuffer, Rotation};
use ferris_hal::{Button, InputEvent, RefreshMode, TiltDirection};

pub use panel::{EmulatedPanel, RecordedFrame};
pub use profile::{DeviceProfile, RefreshTimings};
pub use snapshot::write_png;

/// Errors the emulator can report. The emulator is strict about device
/// capabilities: injecting a tilt on an IMU-less X4 is a test bug, not a
/// no-op.
#[derive(Debug, PartialEq, Eq)]
pub enum EmulatorError {
    /// The device profile has no IMU (X4) so tilt input cannot exist.
    NoImu,
}

/// Deterministic harness around the real application core.
pub struct Emulator {
    profile: DeviceProfile,
    app: App,
    fb: FrameBuffer,
    panel: EmulatedPanel,
}

impl Emulator {
    pub fn new(profile: DeviceProfile) -> Self {
        let ctx = Ctx {
            model: profile.model,
            caps: profile.caps,
        };
        let mut emu = Self {
            profile,
            app: App::new(ctx),
            fb: FrameBuffer::new(profile.geometry(), Rotation::Portrait),
            panel: EmulatedPanel::new(profile),
        };
        // Paint the boot splash, like the shell does on power-on.
        emu.app.render_if_needed(&mut emu.fb, &mut emu.panel);
        emu
    }

    pub fn profile(&self) -> &DeviceProfile {
        &self.profile
    }

    /// Let boot complete (the shell's splash timeout, collapsed to zero time).
    pub fn finish_boot(&mut self) {
        self.dispatch(Event::Tick);
    }

    /// Press and release a button.
    pub fn press(&mut self, button: Button) {
        self.dispatch(Event::Input(InputEvent::Press(button)));
    }

    /// Long-press a button.
    pub fn long_press(&mut self, button: Button) {
        self.dispatch(Event::Input(InputEvent::LongPress(button)));
    }

    /// Tilt gesture — only valid on IMU-equipped profiles (X3).
    pub fn tilt(&mut self, direction: TiltDirection) -> Result<(), EmulatorError> {
        if !self.profile.caps.imu {
            return Err(EmulatorError::NoImu);
        }
        self.dispatch(Event::Input(InputEvent::Tilt(direction)));
        Ok(())
    }

    fn dispatch(&mut self, event: Event) {
        self.app.handle_event(event);
        self.app.render_if_needed(&mut self.fb, &mut self.panel);
    }

    /// Name of the activity currently on screen.
    pub fn activity(&self) -> &'static str {
        self.app.current_activity()
    }

    /// Read a pixel of the *displayed* frame in logical (portrait)
    /// coordinates; true = black ink.
    pub fn pixel(&self, x: u32, y: u32) -> bool {
        self.fb.pixel(x, y)
    }

    /// Logical screen size (width, height).
    pub fn screen_size(&self) -> (u32, u32) {
        self.fb.size()
    }

    /// Fraction of black pixels on screen — a cheap "is something drawn"
    /// probe for tests.
    pub fn ink_coverage(&self) -> f32 {
        let (w, h) = self.fb.size();
        let mut black = 0u32;
        for y in 0..h {
            for x in 0..w {
                black += self.fb.pixel(x, y) as u32;
            }
        }
        black as f32 / (w * h) as f32
    }

    /// All frames pushed to the panel so far, oldest first.
    pub fn frames(&self) -> &[RecordedFrame] {
        self.panel.frames()
    }

    /// Refresh mode of the most recent panel update.
    pub fn last_refresh(&self) -> Option<RefreshMode> {
        self.panel.frames().last().map(|f| f.mode)
    }

    /// Total emulated display-busy time in milliseconds, from the profile's
    /// per-mode refresh timings.
    pub fn display_busy_ms(&self) -> u32 {
        self.panel.busy_ms()
    }

    /// Save the current screen as a PNG (logical orientation, 1x scale).
    pub fn save_png(&self, path: &std::path::Path) -> std::io::Result<()> {
        snapshot::write_png(&self.fb, path)
    }

    /// Raw logical-orientation grayscale pixels (0 = black, 255 = white),
    /// row-major — for encoders and diffing.
    pub fn gray_pixels(&self) -> (u32, u32, Vec<u8>) {
        let (w, h) = self.fb.size();
        let mut out = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                out.push(if self.fb.pixel(x, y) { 0u8 } else { 255u8 });
            }
        }
        (w, h, out)
    }
}
