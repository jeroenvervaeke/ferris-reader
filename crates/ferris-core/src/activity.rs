//! The activity model: one screen = one activity, arranged in a stack.
//!
//! Same lifecycle idea as the C++ firmware (`src/activities/`, onEnter /
//! loop / onExit) but as a pure state machine: activities receive [`Event`]s
//! and answer with an [`Outcome`]. No activity ever touches hardware or
//! time directly.

use ferris_hal::{DeviceCapabilities, DeviceModel, InputEvent, RefreshMode};

use crate::framebuffer::FrameBuffer;
use crate::settings::Settings;

/// Immutable device/session facts available to every activity. Small and
/// `Copy` — passed by value. Capabilities are derived from the model
/// ([`DeviceModel::caps`]), never stored, so a contradictory pairing cannot
/// exist.
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    pub model: DeviceModel,
}

impl Ctx {
    #[must_use]
    pub const fn caps(self) -> DeviceCapabilities {
        self.model.caps()
    }
}

/// Events delivered to the active activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Input(InputEvent),
    /// Coarse heartbeat from the shell (e.g. boot splash timeout). The shell
    /// decides *when* ticks happen; activities only decide what they mean.
    /// This keeps time out of the core so tests stay deterministic.
    Tick,
}

impl From<InputEvent> for Event {
    fn from(event: InputEvent) -> Self {
        Event::Input(event)
    }
}

/// Which activity to construct when navigating. A closed enum (rather than a
/// dynamic registry) keeps navigation exhaustively checkable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    Boot,
    Home,
    Settings,
    About,
}

/// Result of handling an event: either stay (with an optional screen
/// update), or navigate. Navigation always repaints with a full flash to
/// clear ghosting — that policy is structural here, not something each
/// activity re-decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Stay on this activity, updating the screen as requested
    /// (`Stay(RenderRequest::None)` = event consumed, nothing to redraw).
    Stay(RenderRequest),
    /// Push a child activity (Back pops it).
    Push(ActivityKind),
    /// Pop back to the parent activity.
    Pop,
    /// Replace this activity (no way back), e.g. boot -> home.
    Replace(ActivityKind),
    /// Stay, and commit new settings (the app stores them, flags them for
    /// the shell to persist, and repaints fast). Emitted only on an actual
    /// value change, so persistence is naturally change-guarded.
    UpdateSettings(Settings),
}

/// How the screen should update after an event that stays on-screen.
///
/// There is deliberately no `Half` variant: the scrub waveform is a
/// panel-internal concern (e.g. the X3's wake transition — see the firmware
/// panel driver), never something a screen requests. Activities can only
/// ask for a fast differential or a full flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderRequest {
    None,
    /// Fast differential update within a screen.
    Fast,
    /// Full flash (e.g. a screen decides it accumulated too much ghosting).
    Full,
}

impl RenderRequest {
    #[must_use]
    pub fn mode(self) -> Option<RefreshMode> {
        match self {
            RenderRequest::None => None,
            RenderRequest::Fast => Some(RefreshMode::Fast),
            RenderRequest::Full => Some(RefreshMode::Full),
        }
    }
}

/// One screen of UI.
pub trait Activity {
    /// Stable name, used by tests and debug overlays.
    fn name(&self) -> &'static str;

    /// Handle one event.
    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome;

    /// Draw the full screen into the framebuffer. Must be a pure function of
    /// the activity's current state.
    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer);
}
