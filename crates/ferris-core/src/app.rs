//! The application state machine: an activity stack plus render policy.
//!
//! `App` is fully synchronous and deterministic. Shells feed it an
//! [`Event`], then present the frame: [`App::render_if_needed`] renders and
//! pushes to an [`EinkPanel`] (which may await real hardware busy waits);
//! headless tests can also inspect state between the two steps.
//!
//! The stack is a root activity plus a fixed-capacity overlay `Vec` — never
//! empty *by construction* (no runtime "stack never empty" checks), and
//! navigation never touches the heap (see the `activities` module docs for
//! why that matters on this hardware).

use ferris_hal::{EinkPanel, RefreshMode};

use crate::activities::ActivityState;
use crate::activity::{ActivityKind, Ctx, Event, Outcome};
use crate::framebuffer::FrameBuffer;

/// Deepest legal activity nesting (root + overlays). The C++ firmware's
/// deepest real flow is ~4 (home -> reader -> menu -> sub-dialog); 8 leaves
/// headroom and turns a runaway push loop into a visible dropped navigation
/// instead of memory growth.
pub const MAX_STACK_DEPTH: usize = 8;
const OVERLAY_DEPTH: usize = MAX_STACK_DEPTH - 1;

pub struct App {
    ctx: Ctx,
    /// The bottom of the stack. Kept separate from `overlay` so an empty
    /// stack is unrepresentable and popping the root is structurally a
    /// no-op.
    root: ActivityState,
    overlay: heapless::Vec<ActivityState, OVERLAY_DEPTH>,
    pending: Option<RefreshMode>,
}

impl App {
    #[must_use]
    pub fn new(ctx: Ctx) -> Self {
        Self {
            ctx,
            root: ActivityState::create(ActivityKind::Boot),
            overlay: heapless::Vec::new(),
            // The boot splash needs an initial full paint.
            pending: Some(RefreshMode::Full),
        }
    }

    #[must_use]
    pub fn ctx(&self) -> Ctx {
        self.ctx
    }

    fn top(&self) -> &ActivityState {
        self.overlay.last().unwrap_or(&self.root)
    }

    fn top_mut(&mut self) -> &mut ActivityState {
        self.overlay.last_mut().unwrap_or(&mut self.root)
    }

    /// Name of the activity currently on top of the stack (for tests and
    /// debug output).
    #[must_use]
    pub fn current_activity(&self) -> &'static str {
        self.top().name()
    }

    #[must_use]
    pub fn stack_depth(&self) -> usize {
        1 + self.overlay.len()
    }

    /// Feed one event through the active activity and apply any navigation.
    /// Every navigation repaints with the Half scrub waveform: it drives
    /// every pixel to target (no ghosting from the previous screen) in a
    /// single refresh pass — measured ~2x faster on the X3 than the Full
    /// path, which adds a white-baseline retransmit and a settle refresh.
    /// A no-op event costs nothing.
    pub fn handle_event(&mut self, event: Event) {
        let ctx = self.ctx;
        match self.top_mut().on_event(ctx, event) {
            Outcome::Stay(request) => self.request(request.mode()),
            Outcome::Push(kind) => {
                // A push beyond MAX_STACK_DEPTH is dropped on hardware — a
                // bounded, visible failure (nothing happens on screen)
                // instead of unbounded growth. The emulator's debug builds
                // turn it into a test failure so a runaway loop is caught.
                let pushed = self.overlay.push(ActivityState::create(kind));
                debug_assert!(
                    pushed.is_ok(),
                    "activity stack overflow: navigation dropped"
                );
                if pushed.is_ok() {
                    self.request(Some(RefreshMode::Half));
                }
            }
            Outcome::Pop => {
                // Popping with no overlay (i.e. at the root) is a no-op and
                // must not burn a refresh.
                if self.overlay.pop().is_some() {
                    self.request(Some(RefreshMode::Half));
                }
            }
            Outcome::Replace(kind) => {
                *self.top_mut() = ActivityState::create(kind);
                self.request(Some(RefreshMode::Half));
            }
        }
    }

    fn request(&mut self, mode: Option<RefreshMode>) {
        // Stronger pending refreshes are never downgraded: Full > Half > Fast.
        fn strength(mode: RefreshMode) -> u8 {
            match mode {
                RefreshMode::Fast => 0,
                RefreshMode::Half => 1,
                RefreshMode::Full => 2,
            }
        }
        self.pending = match (self.pending, mode) {
            (Some(a), Some(b)) => Some(if strength(a) >= strength(b) { a } else { b }),
            (a, b) => a.or(b),
        };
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
        // is a transport error the shell must handle (currently: log +
        // panic with backtrace during bring-up), not a state to retry from
        // here.
        let Some(mode) = self.pending.take() else {
            return Ok(None);
        };
        self.top().render(self.ctx, fb);
        panel.push_frame(fb.packed(), mode).await?;
        Ok(Some(mode))
    }
}
