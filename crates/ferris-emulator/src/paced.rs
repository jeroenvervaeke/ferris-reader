//! Virtual-time pacing: the emulator driven through the firmware's
//! presentation policy.
//!
//! The plain [`Emulator`] presents after every event — right for asserting
//! *what* a state renders, blind to *when* the device would actually paint
//! it. [`PacedEmulator`] runs the same [`Presenter`] the firmware loop runs,
//! against a virtual millisecond clock the test advances by hand, so
//! render-timing behaviour — the debounce, the dirty→rendered window where
//! app state and the glass disagree, background slices starving repaints —
//! reproduces deterministically on host.

use ferris_core::activity::Event;
use ferris_core::present::{Decision, Observed, Presenter, Wake, RENDER_DEBOUNCE_MS};
use ferris_hal::{Button, InputEvent};

use crate::Emulator;

/// An [`Emulator`] presenting on the firmware's cadence instead of after
/// every event. Wrap a booted emulator, drive it with the same verbs, and
/// call [`advance_ms`](Self::advance_ms) to let virtual time pass; frames
/// land exactly when they would on device. Derefs to the inner emulator for
/// the read side (frames, pixels, scene).
pub struct PacedEmulator {
    emu: Emulator,
    presenter: Presenter<u64>,
    now_ms: u64,
}

impl PacedEmulator {
    #[must_use]
    pub fn new(emu: Emulator) -> Self {
        Self {
            emu,
            presenter: Presenter::new(),
            now_ms: 0,
        }
    }

    /// Current virtual time, in milliseconds since wrapping.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Let boot complete (the shell's splash tick), on the loop's event path.
    pub fn finish_boot(&mut self) {
        self.handle(Event::Tick);
    }

    /// Press and release a button at the current virtual instant. Like a
    /// physical press on device, the repaint is debounced: nothing presents
    /// until [`advance_ms`](Self::advance_ms) walks time past the deadline
    /// (route changes and sleep/wake still present immediately).
    pub fn press(&mut self, button: Button) {
        self.handle(InputEvent::Press(button).into());
    }

    /// Long-press a button at the current virtual instant.
    pub fn long_press(&mut self, button: Button) {
        self.handle(InputEvent::LongPress(button).into());
    }

    /// Run one bounded background slice (zero virtual time — interleave with
    /// [`advance_ms`](Self::advance_ms) to model slice cost), presenting only
    /// if the policy says so. Returns whether more background work remains.
    pub fn step_background(&mut self) -> bool {
        if !self.emu.has_background_work() {
            return false;
        }
        self.wake(Wake::Background, |emu| emu.background_slice());
        self.emu.has_background_work()
    }

    /// Advance virtual time by `ms`, presenting the coalesced frame if the
    /// debounce deadline elapses inside the window — the paced equivalent of
    /// the firmware loop waking on its render timer.
    pub fn advance_ms(&mut self, ms: u64) {
        let target = self.now_ms + ms;
        if let Some(deadline) = self
            .presenter
            .pending_since()
            .map(|since| since + RENDER_DEBOUNCE_MS)
        {
            if deadline <= target {
                self.now_ms = deadline;
                self.wake(Wake::Deadline, |_| {});
            }
        }
        self.now_ms = target;
    }

    fn handle(&mut self, event: Event) {
        self.wake(Wake::Event, |emu| emu.feed(event));
    }

    /// One firmware loop iteration: handle the wake, observe the app, let the
    /// shared presenter decide, and run the emulator's settle tail (persist +
    /// panel typestate around the present) when it says present.
    fn wake(&mut self, wake: Wake, handle: impl FnOnce(&mut Emulator)) {
        let was_sleeping = self.emu.is_sleeping();
        handle(&mut self.emu);
        let observed = Observed {
            navigated: self.emu.take_navigated(),
            needs_render: self.emu.needs_render(),
            sleep_changed: self.emu.is_sleeping() != was_sleeping,
        };
        if self.presenter.decide(wake, observed, self.now_ms) == Decision::Present {
            self.emu.settle();
        }
    }
}

/// Read-side passthrough (frames, pixels, scene, activity) — mutation stays
/// on [`PacedEmulator`]'s own verbs so every state change goes through the
/// presenter.
impl core::ops::Deref for PacedEmulator {
    type Target = Emulator;

    fn deref(&self) -> &Emulator {
        &self.emu
    }
}
