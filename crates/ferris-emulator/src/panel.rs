//! Emulated e-ink panel: records every frame the app pushes, with its
//! refresh mode, and accounts emulated display-busy time from the device
//! profile's timings.
//!
//! Grayscale is modelled the way the UC8253 driver behaves, but *strictly*:
//! where the hardware driver defensively no-ops a misordered grayscale call
//! (SDK behaviour), the emulator panics — a wrong sequence out of the core is
//! a bug a deterministic test should catch, not silently survive. The modelled
//! protocol is the one `ferris_hal::EinkPanel` documents: base `push_frame`,
//! LSB plane, MSB plane, `refresh_gray`, `rebase_gray`.

use ferris_hal::{EinkPanel, GrayPlane, PackedFrame, PanelGeometry, RefreshMode, SleepingPanel};

use crate::profile::DeviceProfile;

/// One panel update as the hardware would have seen it.
pub struct RecordedFrame {
    /// Packed native-orientation 1bpp bits (copy of the framebuffer at push
    /// time).
    pub bits: Vec<u8>,
    pub mode: RefreshMode,
}

/// The gray nudge planes currently *on glass* — written, fired with
/// [`EinkPanel::refresh_gray`], and not yet overwritten by a BW frame. Both
/// are packed native-orientation 1bpp, bit set = pixel was nudged gray.
#[derive(Clone)]
pub struct GrayOverlay {
    /// Flags dark-gray pixels (subset of `msb`).
    pub lsb: Vec<u8>,
    /// Flags both grays.
    pub msb: Vec<u8>,
}

/// Grayscale plane RAM bookkeeping, mirroring the UC8253 driver's state: which
/// planes have been written since the last refresh, and whether the controller
/// still has the gray waveform state loaded (`in_gray_mode`).
#[derive(Default)]
struct GrayState {
    pending_lsb: Option<Vec<u8>>,
    pending_msb: Option<Vec<u8>>,
    /// Set by `refresh_gray`, cleared by `rebase_gray` (clean exit) or by the
    /// next `push_frame` (which models the driver's scrub revert).
    in_gray_mode: bool,
    /// What the glass shows on top of the last BW frame.
    displayed: Option<GrayOverlay>,
}

pub struct EmulatedPanel {
    profile: DeviceProfile,
    frames: Vec<RecordedFrame>,
    gray: GrayState,
    gray_refreshes: u32,
    gray_reverts: u32,
    busy_ms: u32,
    sleeps: u32,
    /// When false, only the most recent frame is retained instead of the full
    /// presentation history. The history is host-side observability (flow
    /// tests assert on it) that the device has no equivalent of; the
    /// memory-budget test disables it so recorded frames don't drown the
    /// measurement.
    record_history: bool,
    /// Retired plane/frame buffers, reused by the next recording so a present
    /// (BW or gray) costs no frame-sized allocation — panel RAM is hardware
    /// on the device, and a fresh copy per plane both skewed the peak
    /// measurements and aborted the fragmentation harness.
    spare: Vec<Vec<u8>>,
}

impl EmulatedPanel {
    pub fn new(profile: DeviceProfile) -> Self {
        Self {
            profile,
            frames: Vec::new(),
            gray: GrayState::default(),
            gray_refreshes: 0,
            gray_reverts: 0,
            busy_ms: 0,
            sleeps: 0,
            record_history: true,
            // Pre-sized to its retire cap so retiring never allocates inside
            // an app turn (see the devheap exemptions below).
            spare: Vec::with_capacity(4),
        }
    }

    /// A buffer holding a copy of `bits`, recycled from [`spare`](Self::spare)
    /// when a retired one of the right size exists.
    ///
    /// Panel RAM is hardware on the device, not heap, so the fresh copy on a
    /// spare miss is devheap-exempt (like every recorder allocation here — a
    /// per-present frame copy the device never makes skewed the counting
    /// tests' peaks and aborted the arena harness).
    fn buf_from(&mut self, bits: &[u8]) -> Vec<u8> {
        if let Some(pos) = self.spare.iter().position(|b| b.len() == bits.len()) {
            let mut buf = self.spare.swap_remove(pos);
            buf.copy_from_slice(bits);
            return buf;
        }
        ferris_devheap::exempt(|| bits.to_vec())
    }

    /// Retire a buffer for reuse (bounded — panels only juggle a few planes).
    fn retire(&mut self, buf: Vec<u8>) {
        if self.spare.len() < 4 {
            self.spare.push(buf);
        }
    }

    /// Keep only the latest presented frame from now on (see
    /// `record_history`). Pixel/`gray_frame` accessors keep working; only the
    /// multi-frame history assertions lose their past.
    pub fn retain_latest_frame_only(&mut self) {
        self.record_history = false;
        let latest = self.frames.pop();
        self.frames.clear();
        self.frames.extend(latest);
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

    /// The gray nudge planes currently on glass, if the last refresh was a
    /// grayscale one (cleared by the next BW frame).
    pub fn gray_overlay(&self) -> Option<&GrayOverlay> {
        self.gray.displayed.as_ref()
    }

    /// Total grayscale refreshes fired.
    pub fn gray_refreshes(&self) -> u32 {
        self.gray_refreshes
    }

    /// How many BW pushes had to scrub-revert first because the core skipped
    /// [`EinkPanel::rebase_gray`] — each costs an extra visible white flash on
    /// hardware, so a well-behaved core keeps this at zero.
    pub fn gray_reverts(&self) -> u32 {
        self.gray_reverts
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

    /// Mutable access for recorder configuration (not for recording — a
    /// sleeping panel presents nothing).
    pub fn recorder_mut(&mut self) -> &mut EmulatedPanel {
        &mut self.panel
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
        if self.gray.in_gray_mode {
            // The driver scrubs the panel white before it can display a BW
            // frame over stale gray waveform state — an extra flash the core
            // avoids by calling rebase_gray. Account it like a Half scrub.
            self.gray_reverts += 1;
            self.busy_ms += self.profile.timings.half_ms;
            self.gray.in_gray_mode = false;
        }
        // Any BW refresh overwrites the nudged pixels: the overlay is gone —
        // its buffers retire for the next gray pass to reuse.
        if let Some(GrayOverlay { lsb, msb }) = self.gray.displayed.take() {
            self.retire(lsb);
            self.retire(msb);
        }
        if let Some(buf) = self.gray.pending_lsb.take() {
            self.retire(buf);
        }
        if let Some(buf) = self.gray.pending_msb.take() {
            self.retire(buf);
        }
        self.busy_ms += self.profile.timings.for_mode(mode);
        if !self.record_history {
            // Latest-only mode exists for the memory tests: reuse the retained
            // frame's allocation, so a present costs no frame-sized allocation
            // (the device's panel RAM is hardware, not heap — a fresh
            // `to_vec` per present here both skewed peak measurements and
            // aborted the fragmentation harness on a copy the device never
            // makes).
            if let Some(latest) = self.frames.last_mut() {
                if latest.bits.len() == frame.bits().len() {
                    latest.bits.copy_from_slice(frame.bits());
                    latest.mode = mode;
                    return Ok(());
                }
            }
            self.frames.clear();
        }
        // Host-side frame history — devheap-exempt, see `buf_from`.
        ferris_devheap::exempt(|| {
            self.frames.push(RecordedFrame {
                bits: frame.bits().to_vec(),
                mode,
            });
        });
        Ok(())
    }

    async fn clean_frame(&mut self, frame: PackedFrame<'_>) -> Result<(), Self::Error> {
        assert_eq!(
            frame.geometry(),
            self.geometry(),
            "frame rendered for a different device than this panel emulates"
        );
        self.busy_ms += self.profile.timings.half_ms;
        self.gray.in_gray_mode = false;
        self.push_frame(frame, RefreshMode::Half).await
    }

    async fn push_gray_plane(
        &mut self,
        plane: GrayPlane,
        frame: PackedFrame<'_>,
    ) -> Result<(), Self::Error> {
        assert_eq!(
            frame.geometry(),
            self.geometry(),
            "gray plane rendered for a different device than this panel emulates"
        );
        assert!(
            !self.frames.is_empty(),
            "gray planes must follow a displayed BW base frame"
        );
        match plane {
            GrayPlane::Lsb => {
                let buf = self.buf_from(frame.bits());
                self.gray.pending_lsb = Some(buf);
            }
            GrayPlane::Msb => {
                assert!(
                    self.gray.pending_lsb.is_some(),
                    "MSB gray plane pushed before the LSB plane"
                );
                let buf = self.buf_from(frame.bits());
                self.gray.pending_msb = Some(buf);
            }
        }
        Ok(())
    }

    async fn refresh_gray(&mut self) -> Result<(), Self::Error> {
        let (Some(lsb), Some(msb)) = (self.gray.pending_lsb.take(), self.gray.pending_msb.take())
        else {
            panic!("refresh_gray fired without both gray planes written");
        };
        // The LSB plane flags dark-gray pixels, the MSB plane flags both grays
        // — so LSB must be a subset of MSB. A stray LSB-only bit selects an
        // undefined waveform cell on the real controller.
        for (l, m) in lsb.iter().zip(&msb) {
            assert_eq!(l & !m, 0, "LSB gray plane flags a pixel the MSB doesn't");
        }
        self.busy_ms += self.profile.timings.gray_ms;
        self.gray_refreshes += 1;
        self.gray.in_gray_mode = true;
        if let Some(GrayOverlay { lsb, msb }) = self.gray.displayed.take() {
            self.retire(lsb);
            self.retire(msb);
        }
        self.gray.displayed = Some(GrayOverlay { lsb, msb });
        Ok(())
    }

    async fn rebase_gray(&mut self, frame: PackedFrame<'_>) -> Result<(), Self::Error> {
        assert_eq!(
            frame.geometry(),
            self.geometry(),
            "rebase frame rendered for a different device than this panel emulates"
        );
        assert!(
            self.gray.in_gray_mode,
            "rebase_gray without a preceding refresh_gray"
        );
        // RAM-only: re-syncs the controller planes for the next differential.
        // The glass is untouched, so the displayed overlay stays.
        self.gray.in_gray_mode = false;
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
