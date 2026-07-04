//! The application state machine: an activity stack plus render policy.
//!
//! `App` is fully synchronous and deterministic. The Embassy shell (device)
//! and the emulator (host) both drive it the same way: feed an [`Event`],
//! then call [`App::render_if_needed`].

use alloc::boxed::Box;
use alloc::vec::Vec;

use ferris_hal::{EinkPanel, RefreshMode};

use crate::activities;
use crate::activity::{Activity, ActivityKind, Ctx, Event, RenderRequest, Transition};
use crate::framebuffer::FrameBuffer;

pub struct App {
    ctx: Ctx,
    stack: Vec<Box<dyn Activity>>,
    pending: Option<RefreshMode>,
}

impl App {
    pub fn new(ctx: Ctx) -> Self {
        let mut stack = Vec::with_capacity(8);
        stack.push(activities::create(ActivityKind::Boot));
        Self {
            ctx,
            stack,
            // The boot splash needs an initial full paint.
            pending: Some(RefreshMode::Full),
        }
    }

    pub fn ctx(&self) -> &Ctx {
        &self.ctx
    }

    /// Name of the activity currently on top of the stack (for tests and
    /// debug output).
    pub fn current_activity(&self) -> &'static str {
        self.stack.last().expect("stack never empty").name()
    }

    pub fn stack_depth(&self) -> usize {
        self.stack.len()
    }

    /// Feed one event through the active activity and apply any navigation.
    pub fn handle_event(&mut self, event: Event) {
        let top = self.stack.last_mut().expect("stack never empty");
        let (transition, request) = top.on_event(&self.ctx, event);

        match transition {
            Transition::None => self.request(request),
            Transition::Push(kind) => {
                self.stack.push(activities::create(kind));
                // Activity changes always take a full flash to clear ghosting,
                // mirroring the C++ firmware's refresh policy.
                self.request(RenderRequest::Full);
            }
            Transition::Pop => {
                if self.stack.len() > 1 {
                    self.stack.pop();
                }
                self.request(RenderRequest::Full);
            }
            Transition::Replace(kind) => {
                *self.stack.last_mut().expect("stack never empty") = activities::create(kind);
                self.request(RenderRequest::Full);
            }
        }
    }

    fn request(&mut self, request: RenderRequest) {
        match (self.pending, request.mode()) {
            // Full always wins over an already-pending partial.
            (Some(RefreshMode::Full), _) => {}
            (_, Some(mode)) => self.pending = Some(mode),
            (_, None) => {}
        }
    }

    /// True if an event since the last render requested a screen update.
    pub fn needs_render(&self) -> bool {
        self.pending.is_some()
    }

    /// Render the top activity and push the frame to the panel, if anything
    /// requested it. Returns the refresh mode used, if any.
    pub fn render_if_needed<P: EinkPanel>(
        &mut self,
        fb: &mut FrameBuffer,
        panel: &mut P,
    ) -> Option<RefreshMode> {
        let mode = self.render_pending(fb)?;
        panel.push_frame(fb.packed(), mode);
        Some(mode)
    }

    /// Render the top activity into the framebuffer if anything requested
    /// it, returning the refresh mode the caller should present it with.
    /// For asynchronously driven panels (the Embassy firmware awaits
    /// multi-second busy waits between render and present).
    pub fn render_pending(&mut self, fb: &mut FrameBuffer) -> Option<RefreshMode> {
        let mode = self.pending.take()?;
        self.stack
            .last()
            .expect("stack never empty")
            .render(&self.ctx, fb);
        Some(mode)
    }
}
