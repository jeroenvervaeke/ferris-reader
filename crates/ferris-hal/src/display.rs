//! The e-ink display boundary: refresh strategies, the packed-frame type, and
//! the [`EinkPanel`] trait the application core presents through.

use crate::PanelGeometry;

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

/// A packed 1bpp frame (row-major, MSB-first, bit set = black ink) that
/// carries the geometry it was rendered for. Constructible only when the
/// byte length matches the geometry, so "frame of the wrong size for this
/// panel" is caught at construction, not deep inside a driver — the driver's
/// residual check shrinks to one geometry equality.
#[derive(Clone, Copy)]
pub struct PackedFrame<'a> {
    bits: &'a [u8],
    geometry: PanelGeometry,
}

impl<'a> PackedFrame<'a> {
    /// Returns `None` unless `bits.len() == geometry.frame_bytes()`.
    #[must_use]
    pub fn new(bits: &'a [u8], geometry: PanelGeometry) -> Option<Self> {
        (bits.len() == geometry.frame_bytes()).then_some(Self { bits, geometry })
    }

    #[must_use]
    pub fn bits(&self) -> &'a [u8] {
        self.bits
    }

    #[must_use]
    pub fn geometry(&self) -> PanelGeometry {
        self.geometry
    }
}

/// The e-ink panel as seen by the application core.
///
/// The core owns the framebuffer (as on hardware: one buffer, single-buffer
/// mode) and hands the packed native-orientation bits to the panel to
/// display. Implementations: the UC8253 SPI driver in firmware (real awaits
/// for multi-second busy waits, real SPI errors), the frame recorder in the
/// emulator (resolves immediately, `Error = Infallible`).
///
/// Sleep is a typestate: [`deep_sleep`](EinkPanel::deep_sleep) *consumes*
/// the panel and returns a [`SleepingPanel`], whose only exit is
/// [`wake`](SleepingPanel::wake) back to the awake type — so pushing a frame
/// to a deep-slept controller is unrepresentable, not a runtime error.
// Plain `async fn` (no Send bound on the returned future) is deliberate,
// matching embedded-hal-async: both implementors run on single-threaded
// executors (Embassy thread-mode on device, poll-once in the emulator), so
// demanding Send would only constrain drivers for no consumer.
#[allow(async_fn_in_trait)]
pub trait EinkPanel: Sized {
    /// Transport/controller error reported by [`EinkPanel::push_frame`].
    type Error;

    /// This panel while deep asleep. The round-trip bound (`Awake = Self`)
    /// means shells can sleep and wake generically without losing the type.
    type Sleeping: SleepingPanel<Awake = Self, Error = Self::Error>;

    /// The panel's native geometry. Shells construct the framebuffer from
    /// this, so buffer and panel cannot disagree about dimensions.
    fn geometry(&self) -> PanelGeometry;

    /// Present a frame using the given refresh mode. The frame's geometry
    /// must match [`EinkPanel::geometry`]; implementations assert it.
    async fn push_frame(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
    ) -> Result<(), Self::Error>;

    /// Put the controller into its lowest-power state, consuming the awake
    /// panel. An error means the transport failed mid-sequence and the panel
    /// state is unknown — shells treat that like any other panel error
    /// (fatal during bring-up).
    async fn deep_sleep(self) -> Result<Self::Sleeping, Self::Error>;
}

/// A deep-slept [`EinkPanel`]. No display operations exist on this type;
/// [`wake`](SleepingPanel::wake) (typically a hardware reset + re-init) is
/// the only way back to a usable panel.
#[allow(async_fn_in_trait)]
pub trait SleepingPanel: Sized {
    /// Same error type as the awake panel's transport.
    type Error;
    /// The awake panel type this wakes back into.
    type Awake;

    /// Bring the controller back into service. Display RAM does not survive
    /// deep sleep, so the woken panel's first refresh is a full sync.
    async fn wake(self) -> Result<Self::Awake, Self::Error>;
}
