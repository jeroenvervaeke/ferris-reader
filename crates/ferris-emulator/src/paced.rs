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
use ferris_core::settings::InactivityTimeout;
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
    last_input_ms: u64,
    inactivity_setting: InactivityTimeout,
}

impl PacedEmulator {
    #[must_use]
    pub fn new(emu: Emulator) -> Self {
        let inactivity_setting = emu.settings().inactivity_timeout;
        Self {
            emu,
            presenter: Presenter::new(),
            now_ms: 0,
            last_input_ms: 0,
            inactivity_setting,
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
    /// (route and standby/power changes still present immediately).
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
        let target = self.now_ms.saturating_add(ms);
        loop {
            let render_deadline = self
                .presenter
                .pending_since()
                .map(|since| since.saturating_add(RENDER_DEBOUNCE_MS));
            let inactivity_deadline = (!self.emu.is_sleeping())
                .then(|| {
                    self.inactivity_setting
                        .milliseconds()
                        .map(|timeout| self.last_input_ms.saturating_add(timeout))
                })
                .flatten();
            let next = match (render_deadline, inactivity_deadline) {
                (Some(render), Some(inactivity)) => Some(render.min(inactivity)),
                (Some(render), None) => Some(render),
                (None, Some(inactivity)) => Some(inactivity),
                (None, None) => None,
            };
            let Some(next) = next.filter(|next| *next <= target) else {
                break;
            };
            self.now_ms = next;
            if inactivity_deadline == Some(next) {
                self.last_input_ms = self.now_ms;
                self.wake(Wake::Event, |emu| emu.feed(Event::InactivityTimeout));
            } else {
                self.wake(Wake::Deadline, |_| {});
            }
        }
        self.now_ms = target;
    }

    fn handle(&mut self, event: Event) {
        if matches!(event, Event::PhysicalInput(_)) {
            self.last_input_ms = self.now_ms;
        }
        self.wake(Wake::Event, |emu| emu.feed(event));
    }

    /// One firmware loop iteration: handle the wake, observe the app, let the
    /// shared presenter decide, and run the emulator's settle tail (persist +
    /// panel typestate around the present) when it says present.
    fn wake(&mut self, wake: Wake, handle: impl FnOnce(&mut Emulator)) {
        let was_device_mode = (self.emu.is_standby(), self.emu.is_sleeping());
        handle(&mut self.emu);
        let observed = Observed {
            navigated: self.emu.take_navigated(),
            defer_navigation_presentation: self.emu.defer_navigation_presentation(),
            needs_render: self.emu.needs_render(),
            device_mode_changed: (self.emu.is_standby(), self.emu.is_sleeping()) != was_device_mode,
        };
        if self.presenter.decide(wake, observed, self.now_ms) == Decision::Present {
            self.emu.settle();
        }
        let current = self.emu.settings().inactivity_timeout;
        if current != self.inactivity_setting {
            self.inactivity_setting = current;
            self.last_input_ms = self.now_ms;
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
