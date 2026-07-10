//! Built-in activities. Grows toward the CrossPoint activity surface
//! (library browser, reader, settings, network flows) as the project grows.
//!
//! Activities are dispatched through the closed [`ActivityState`] enum
//! instead of `Box<dyn Activity>`: navigation is then allocation-free with a
//! statically bounded stack — heap fragmentation from screen churn is the
//! C++ firmware's #1 documented crash cause, and this design makes it
//! unrepresentable. If a future activity carries large state (the reader),
//! `Box` that one variant rather than reverting to trait objects.

mod about;
mod boot;
mod home;
pub(crate) mod text;

use crate::activity::{Activity, ActivityKind, Ctx, Event, Outcome};
use crate::framebuffer::FrameBuffer;

pub use about::AboutActivity;
pub use boot::BootActivity;
pub use home::HomeActivity;

/// A live activity on the stack. One variant per [`ActivityKind`].
pub enum ActivityState {
    Boot(BootActivity),
    Home(HomeActivity),
    About(AboutActivity),
}

impl ActivityState {
    /// Construct an activity by kind — the single place navigation targets
    /// are wired up.
    pub fn create(kind: ActivityKind) -> Self {
        match kind {
            ActivityKind::Boot => ActivityState::Boot(BootActivity),
            ActivityKind::Home => ActivityState::Home(HomeActivity::default()),
            ActivityKind::About => ActivityState::About(AboutActivity),
        }
    }

    fn as_dyn(&self) -> &dyn Activity {
        match self {
            ActivityState::Boot(a) => a,
            ActivityState::Home(a) => a,
            ActivityState::About(a) => a,
        }
    }

    fn as_dyn_mut(&mut self) -> &mut dyn Activity {
        match self {
            ActivityState::Boot(a) => a,
            ActivityState::Home(a) => a,
            ActivityState::About(a) => a,
        }
    }

    pub fn name(&self) -> &'static str {
        self.as_dyn().name()
    }

    pub fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        self.as_dyn_mut().on_event(ctx, event)
    }

    pub fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
        self.as_dyn().render(ctx, fb);
    }
}
