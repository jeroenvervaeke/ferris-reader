//! Emulated e-ink panel: records every frame the app pushes, with its
//! refresh mode, and accounts emulated display-busy time from the device
//! profile's timings.

use ferris_hal::{EinkPanel, PackedFrame, PanelGeometry, RefreshMode, SleepingPanel};

use crate::profile::DeviceProfile;

/// One panel update as the hardware would have seen it.
pub struct RecordedFrame {
    /// Packed native-orientation 1bpp bits (copy of the framebuffer at push
    /// time).
    pub bits: Vec<u8>,
    pub mode: RefreshMode,
}

pub struct EmulatedPanel {
    profile: DeviceProfile,
    frames: Vec<RecordedFrame>,
    busy_ms: u32,
    sleeps: u32,
}

impl EmulatedPanel {
    pub fn new(profile: DeviceProfile) -> Self {
        Self {
            profile,
            frames: Vec::new(),
            busy_ms: 0,
            sleeps: 0,
        }
    }

    pub fn frames(&self) -> &[RecordedFrame] {
        &self.frames
    }

    pub fn busy_ms(&self) -> u32 {
        self.busy_ms
    }

    /// How many times this panel has been deep-slept — lets tests assert the
    /// shell wiring actually drove the typestate, not just the app flag.
    pub fn sleeps(&self) -> u32 {
        self.sleeps
    }
}

/// The emulated panel while deep asleep. Like the hardware type, it exposes
/// no display operations — only [`wake`](SleepingPanel::wake) — plus
/// read-only access to the recorder so frame/busy assertions keep working
/// while the emulated device sleeps.
pub struct SleepingEmulatedPanel {
    panel: EmulatedPanel,
}

impl SleepingEmulatedPanel {
    /// The recorder inside (read-only: a sleeping panel can't record).
    pub fn recorder(&self) -> &EmulatedPanel {
        &self.panel
    }
}

impl EinkPanel for EmulatedPanel {
    type Error = std::convert::Infallible;
    type Sleeping = SleepingEmulatedPanel;

    fn geometry(&self) -> PanelGeometry {
        self.profile.geometry()
    }

    // No awaits: the future is always immediately ready, which is what lets
    // the emulator drive the app deterministically (see `Emulator::present`).
    async fn push_frame(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
    ) -> Result<(), Self::Error> {
        assert_eq!(
            frame.geometry(),
            self.geometry(),
            "frame rendered for a different device than this panel emulates"
        );
        self.busy_ms += self.profile.timings.for_mode(mode);
        self.frames.push(RecordedFrame {
            bits: frame.bits().to_vec(),
            mode,
        });
        Ok(())
    }

    async fn deep_sleep(mut self) -> Result<SleepingEmulatedPanel, Self::Error> {
        self.sleeps += 1;
        Ok(SleepingEmulatedPanel { panel: self })
    }
}

impl SleepingPanel for SleepingEmulatedPanel {
    type Error = std::convert::Infallible;
    type Awake = EmulatedPanel;

    async fn wake(self) -> Result<EmulatedPanel, Self::Error> {
        Ok(self.panel)
    }
}
