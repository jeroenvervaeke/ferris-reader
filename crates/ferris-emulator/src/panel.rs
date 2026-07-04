//! Emulated e-ink panel: records every frame the app pushes, with its
//! refresh mode, and accounts emulated display-busy time from the device
//! profile's timings.

use ferris_hal::{EinkPanel, PackedFrame, PanelGeometry, RefreshMode};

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
}

impl EmulatedPanel {
    pub fn new(profile: DeviceProfile) -> Self {
        Self {
            profile,
            frames: Vec::new(),
            busy_ms: 0,
        }
    }

    pub fn frames(&self) -> &[RecordedFrame] {
        &self.frames
    }

    pub fn busy_ms(&self) -> u32 {
        self.busy_ms
    }
}

impl EinkPanel for EmulatedPanel {
    type Error = std::convert::Infallible;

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
}
