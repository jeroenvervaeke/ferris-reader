//! The activity model: one screen = one activity, arranged in a stack.
//!
//! Same lifecycle idea as the C++ firmware (`src/activities/`, onEnter /
//! loop / onExit) but as a pure state machine: activities receive [`Event`]s
//! and answer with a [`Transition`] and a [`RenderRequest`]. No activity
//! ever touches hardware or time directly.

use ferris_hal::{DeviceCapabilities, DeviceModel, InputEvent, RefreshMode};

use crate::framebuffer::FrameBuffer;

/// Immutable device/session facts available to every activity.
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    pub model: DeviceModel,
    pub caps: DeviceCapabilities,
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

/// Which activity to construct when navigating. A closed enum (rather than a
/// dynamic registry) keeps navigation exhaustively checkable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    Boot,
    Home,
    About,
}

/// Result of handling an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// Stay on this activity.
    None,
    /// Push a child activity (Back pops it).
    Push(ActivityKind),
    /// Pop back to the parent activity.
    Pop,
    /// Replace this activity (no way back), e.g. boot -> home.
    Replace(ActivityKind),
}

/// Whether and how the screen should update after an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderRequest {
    None,
    /// Fast differential update within a screen.
    Partial,
    /// Full flash, used on activity changes to clear ghosting.
    Full,
}

impl RenderRequest {
    pub fn mode(self) -> Option<RefreshMode> {
        match self {
            RenderRequest::None => None,
            RenderRequest::Partial => Some(RefreshMode::Partial),
            RenderRequest::Full => Some(RefreshMode::Full),
        }
    }
}

/// One screen of UI.
///
/// `Send` so the app can be driven from whichever thread/task the shell
/// chooses (the emulator front-end holds it behind a mutex).
pub trait Activity: Send {
    /// Stable name, used by tests and debug overlays.
    fn name(&self) -> &'static str;

    /// Handle one event. Returns where to navigate and whether to redraw.
    fn on_event(&mut self, ctx: &Ctx, event: Event) -> (Transition, RenderRequest);

    /// Draw the full screen into the framebuffer. Must be a pure function of
    /// the activity's current state.
    fn render(&self, ctx: &Ctx, fb: &mut FrameBuffer);
}
