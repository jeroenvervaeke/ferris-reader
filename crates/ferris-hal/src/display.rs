//! The e-ink display boundary: refresh strategies, the packed-frame type, and
//! the [`EinkPanel`] trait the application core presents through.

use crate::PanelGeometry;

/// A caller-owned hook a panel invokes at its first hardware-only wait.
pub type BusyHook<'a> = &'a mut dyn FnMut();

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

/// SSD1677 waveform profile used by the controller-specific mode decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ssd1677Profile {
    X4,
    Stock,
}

/// Resolve the first X4 base paint. Only a differential Fast refresh needs an
/// absolute Full bootstrap; explicit Half and Full requests remain explicit.
#[must_use]
pub const fn resolve_initial_refresh_mode(
    needs_initial_full: bool,
    mode: RefreshMode,
) -> RefreshMode {
    if needs_initial_full {
        match mode {
            RefreshMode::Fast => RefreshMode::Full,
            _ => mode,
        }
    } else {
        mode
    }
}

/// Return the SSD1677 display-update control sequence for a profile and mode.
#[must_use]
pub const fn ssd1677_sequence(profile: Ssd1677Profile, mode: RefreshMode) -> u8 {
    match mode {
        RefreshMode::Full => 0xF7,
        RefreshMode::Half => 0xD7,
        RefreshMode::Fast => match profile {
            Ssd1677Profile::X4 => 0x1C,
            Ssd1677Profile::Stock => 0xFC,
        },
    }
}

/// Keep a later differential refresh safe when the controller's dual-plane
/// old-frame baseline is no longer valid.
#[must_use]
pub const fn resolve_ssd1677_refresh_mode(
    needs_initial_full: bool,
    dual_plane_baseline_valid: bool,
    mode: RefreshMode,
) -> RefreshMode {
    let mode = resolve_initial_refresh_mode(needs_initial_full, mode);
    if !dual_plane_baseline_valid {
        match mode {
            RefreshMode::Fast => RefreshMode::Half,
            _ => mode,
        }
    } else {
        mode
    }
}

/// One of the two 1bpp grayscale nudge planes (see [`EinkPanel`]'s grayscale
/// contract). The names match the freeink-sdk convention: the LSB plane goes
/// to the controller's "old" RAM (DTM1), the MSB plane to its "new" RAM
/// (DTM2), and the gray waveform bank interprets the (old, new) bit pair per
/// pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrayPlane {
    /// Flags **dark-gray** pixels only.
    Lsb,
    /// Flags **both** gray levels (dark and light).
    Msb,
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

    /// Issue a frame refresh and return after its activation command. The
    /// caller may do CPU/RAM-only work, then must call [`finish_frame`](Self::finish_frame)
    /// before any other panel or shared-bus operation. No SD or other shared-SPI
    /// operation is legal while the refresh is pending.
    async fn trigger_frame(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
    ) -> Result<(), Self::Error> {
        self.push_frame(frame, mode).await
    }

    /// Complete a refresh started by [`trigger_frame`](Self::trigger_frame).
    /// Blocking/default panels have nothing deferred to finish.
    async fn finish_frame(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Present a frame while running one bounded unit of independent work in
    /// a controller-BUSY window.
    ///
    /// Implementations that override this must not invoke `overlap` until
    /// pre-refresh transport has released its shared resources, and must
    /// invoke it exactly once. The caller owns the completion barrier. The
    /// safe default starts the work after the whole panel operation.
    async fn push_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
        overlap: BusyHook<'_>,
    ) -> Result<(), Self::Error> {
        let result = self.push_frame(frame, mode).await;
        overlap();
        result
    }

    /// Clear retained charge before presenting `frame`. Panels without a
    /// dedicated cleaning sequence fall back to an ordinary Full refresh.
    async fn clean_frame(&mut self, frame: PackedFrame<'_>) -> Result<(), Self::Error> {
        self.push_frame(frame, RefreshMode::Full).await
    }

    /// Cleaning variant of [`EinkPanel::push_frame_overlapping`]. The default
    /// preserves correctness by completing the clean before invoking
    /// `overlap`; drivers with a bus-free cleaning refresh window can override
    /// it to overlap the work.
    async fn clean_frame_overlapping(
        &mut self,
        frame: PackedFrame<'_>,
        overlap: BusyHook<'_>,
    ) -> Result<(), Self::Error> {
        let result = self.clean_frame(frame).await;
        overlap();
        result
    }

    /// Write one grayscale nudge plane into controller RAM (no refresh).
    ///
    /// Grayscale is a **second pass over an already-displayed BW frame**
    /// (the CrossPoint/OEM 4-level scheme): gray pixels render *black* in the
    /// base frame, then a gentler waveform lifts them toward their gray level.
    /// A plane is a packed 1bpp frame in the same layout as [`PackedFrame`],
    /// but its bits mean "this pixel participates in the gray drive", not ink:
    /// - [`GrayPlane::Msb`] set on light-gray *and* dark-gray pixels;
    /// - [`GrayPlane::Lsb`] set on dark-gray pixels only (a strict subset).
    ///
    /// The full sequence a shell/core drives, in order:
    /// 1. [`push_frame`](Self::push_frame) — the BW base (grays painted black);
    /// 2. `push_gray_plane(Lsb, …)` then `push_gray_plane(Msb, …)`;
    /// 3. [`refresh_gray`](Self::refresh_gray) — fires the gray waveform;
    /// 4. [`rebase_gray`](Self::rebase_gray) with the BW base — re-syncs
    ///    controller RAM so the next differential refresh is valid.
    ///
    /// Rendering each plane may reuse the single framebuffer (render LSB,
    /// push, render MSB, push), which is why the planes are two calls rather
    /// than one — the core never holds both planes in memory at once.
    async fn push_gray_plane(
        &mut self,
        plane: GrayPlane,
        frame: PackedFrame<'_>,
    ) -> Result<(), Self::Error>;

    /// Fire the grayscale refresh over the planes written by
    /// [`push_gray_plane`](Self::push_gray_plane). Flagged pixels move from
    /// their (black) base state to their gray level; unflagged pixels are
    /// untouched. Leaves the controller in "gray mode": its RAM holds nudge
    /// planes, not the displayed frame, until [`rebase_gray`](Self::rebase_gray)
    /// (or a reverting [`push_frame`](Self::push_frame)) cleans up.
    async fn refresh_gray(&mut self) -> Result<(), Self::Error>;

    /// Exit gray mode without disturbing the glass: rewrite both controller
    /// RAM planes with the displayed BW base frame, so the next differential
    /// [`push_frame`](Self::push_frame) diffs against reality instead of the
    /// nudge planes. Skipping this is safe but ugly — the driver then has to
    /// scrub the panel white before the next BW frame (a visible flash).
    async fn rebase_gray(&mut self, frame: PackedFrame<'_>) -> Result<(), Self::Error>;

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

/// The panel as a shell owns it: awake or deep asleep. The consuming
/// typestate (`deep_sleep(self)` / `wake(self)`) makes pushing a frame to a
/// slept controller unrepresentable; this enum is where a shell parks
/// whichever type it currently holds. Shared by the firmware loop and the
/// emulator so both mirror the app's sleep flag through the exact same
/// transitions.
pub enum PanelSlot<P: EinkPanel> {
    Awake(P),
    Asleep(P::Sleeping),
}

impl<P: EinkPanel> PanelSlot<P> {
    /// Whether the slot currently holds the deep-slept type — for shells that
    /// announce a transition before [`sync`](Self::sync) performs it.
    #[must_use]
    pub fn is_asleep(&self) -> bool {
        matches!(self, PanelSlot::Asleep(_))
    }

    /// The awake panel, if the slot holds one — the render path presents
    /// through this, so a frame push on a sleeping panel is unrepresentable.
    pub fn awake_mut(&mut self) -> Option<&mut P> {
        match self {
            PanelSlot::Awake(panel) => Some(panel),
            PanelSlot::Asleep(_) => None,
        }
    }

    /// Drive the slot to match the app's sleep flag, consuming and returning
    /// `self` (the typestate transitions take the panel by value). Shells
    /// order the two directions around the present — wake *before* rendering
    /// (the queued Full flash lands on a woken panel), deep-sleep *after* it
    /// (the power-off frame is on glass before the controller sleeps) — by
    /// calling this with the matching flag on each side.
    pub async fn sync(self, sleeping: bool) -> Result<Self, P::Error> {
        Ok(match (self, sleeping) {
            (PanelSlot::Awake(panel), true) => PanelSlot::Asleep(panel.deep_sleep().await?),
            (PanelSlot::Asleep(panel), false) => PanelSlot::Awake(panel.wake().await?),
            (slot, _) => slot,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_x4_only_promotes_fast() {
        assert_eq!(
            resolve_initial_refresh_mode(true, RefreshMode::Fast),
            RefreshMode::Full
        );
        assert_eq!(
            resolve_initial_refresh_mode(true, RefreshMode::Half),
            RefreshMode::Half
        );
        assert_eq!(
            resolve_initial_refresh_mode(true, RefreshMode::Full),
            RefreshMode::Full
        );
        assert_eq!(
            resolve_initial_refresh_mode(false, RefreshMode::Fast),
            RefreshMode::Fast
        );
        assert_eq!(
            resolve_ssd1677_refresh_mode(true, false, RefreshMode::Fast),
            RefreshMode::Full
        );
        assert_eq!(
            resolve_ssd1677_refresh_mode(false, false, RefreshMode::Fast),
            RefreshMode::Half
        );
        assert_eq!(
            resolve_ssd1677_refresh_mode(false, false, RefreshMode::Half),
            RefreshMode::Half
        );
        assert_eq!(
            resolve_ssd1677_refresh_mode(false, false, RefreshMode::Full),
            RefreshMode::Full
        );
        assert_eq!(
            resolve_ssd1677_refresh_mode(false, true, RefreshMode::Fast),
            RefreshMode::Fast
        );
    }

    #[test]
    fn ssd1677_sequences_keep_x4_fast_du_and_stock_modes() {
        assert_eq!(
            ssd1677_sequence(Ssd1677Profile::X4, RefreshMode::Fast),
            0x1C
        );
        assert_eq!(
            ssd1677_sequence(Ssd1677Profile::X4, RefreshMode::Full),
            0xF7
        );
        assert_eq!(
            ssd1677_sequence(Ssd1677Profile::X4, RefreshMode::Half),
            0xD7
        );
        assert_eq!(
            ssd1677_sequence(Ssd1677Profile::Stock, RefreshMode::Fast),
            0xFC
        );
    }
}
