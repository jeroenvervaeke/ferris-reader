//! The application state machine: an activity stack plus render policy.
//!
//! `App` is fully synchronous and deterministic. Shells feed it an
//! [`Event`], then present the frame: [`App::render_if_needed`] renders and
//! pushes to an [`EinkPanel`] (which may await real hardware busy waits);
//! headless tests can also inspect state between the two steps.
//!
//! The stack is a fixed-capacity `heapless::Vec` of [`ActivityState`] —
//! navigation never touches the heap (see `activities` module docs for why
//! that matters on this hardware).

use ferris_hal::{EinkPanel, RefreshMode};

use crate::activities::ActivityState;
use crate::activity::{ActivityKind, Ctx, Event, Outcome};
use crate::framebuffer::FrameBuffer;

/// Deepest legal activity nesting. The C++ firmware's deepest real flow is
/// ~4 (home -> reader -> menu -> sub-dialog); 8 leaves headroom and turns a
/// runaway push loop into a visible dropped navigation instead of memory
/// growth.
pub const MAX_STACK_DEPTH: usize = 8;

pub struct App {
    ctx: Ctx,
    stack: heapless::Vec<ActivityState, MAX_STACK_DEPTH>,
    pending: Option<RefreshMode>,
}

impl App {
    #[must_use]
    pub fn new(ctx: Ctx) -> Self {
        let mut stack = heapless::Vec::new();
        let _infallible = stack.push(ActivityState::create(ActivityKind::Boot));
        Self {
            ctx,
            stack,
            // The boot splash needs an initial full paint.
            pending: Some(RefreshMode::Full),
        }
    }

    #[must_use]
    pub fn ctx(&self) -> Ctx {
        self.ctx
    }

    fn top(&self) -> &ActivityState {
        self.stack.last().expect("activity stack is never empty")
    }

    fn top_mut(&mut self) -> &mut ActivityState {
        self.stack
            .last_mut()
            .expect("activity stack is never empty")
    }

    /// Name of the activity currently on top of the stack (for tests and
    /// debug output).
    #[must_use]
    pub fn current_activity(&self) -> &'static str {
        self.top().name()
    }

    #[must_use]
    pub fn stack_depth(&self) -> usize {
        self.stack.len()
    }

    /// Feed one event through the active activity and apply any navigation.
    /// Every navigation repaints with a full flash to clear ghosting; a
    /// no-op event costs nothing.
    pub fn handle_event(&mut self, event: Event) {
        let ctx = self.ctx;
        match self.top_mut().on_event(ctx, event) {
            Outcome::Stay(request) => self.request(request.mode()),
            Outcome::Push(kind) => {
                // A push beyond MAX_STACK_DEPTH is dropped: a bounded,
                // visible failure (nothing happens on screen) instead of
                // unbounded growth.
                if self.stack.push(ActivityState::create(kind)).is_ok() {
                    self.request(Some(RefreshMode::Full));
                }
            }
            Outcome::Pop => {
                // Popping the root is a no-op and must not burn a refresh.
                if self.stack.len() > 1 {
                    self.stack.pop();
                    self.request(Some(RefreshMode::Full));
                }
            }
            Outcome::Replace(kind) => {
                *self.top_mut() = ActivityState::create(kind);
                self.request(Some(RefreshMode::Full));
            }
        }
    }

    fn request(&mut self, mode: Option<RefreshMode>) {
        match (self.pending, mode) {
            // Full always wins over an already-pending fast update.
            (Some(RefreshMode::Full), _) => {}
            (_, Some(mode)) => self.pending = Some(mode),
            (_, None) => {}
        }
    }

    /// True if an event since the last render requested a screen update.
    #[must_use]
    pub fn needs_render(&self) -> bool {
        self.pending.is_some()
    }

    /// Render the top activity and present it on the panel, if anything
    /// requested it. Returns the refresh mode used, if any; errors are the
    /// panel's transport errors.
    pub async fn render_if_needed<P: EinkPanel>(
        &mut self,
        fb: &mut FrameBuffer,
        panel: &mut P,
    ) -> Result<Option<RefreshMode>, P::Error> {
        // Note: `pending` is consumed before the panel push; a failed push
        // is a transport error the shell must handle (re-init / reset), not
        // a state to retry from here.
        let Some(mode) = self.pending.take() else {
            return Ok(None);
        };
        self.top().render(self.ctx, fb);
        panel.push_frame(fb.packed(), mode).await?;
        Ok(Some(mode))
    }
}
