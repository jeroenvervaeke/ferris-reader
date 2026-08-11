//! Presentation policy: *when* the shell pushes the coalesced frame to the
//! panel.
//!
//! Extracted from the firmware main loop so render-timing behaviour is
//! host-testable (the firmware workspace has no test harness). The rules it
//! encodes shipped real bugs when they lived inline — background decode
//! slices re-arming the debounce forever and starving every repaint, and
//! navigations held through the debounce window reading as a hang — so every
//! rule here has a regression test below.
//!
//! The machine is pure and time-free: `T` is an opaque instant the shell
//! supplies (`embassy_time::Instant` on device, a plain `u64` of virtual
//! milliseconds on host). The machine only *stores* instants; the shell does
//! the arithmetic (`pending_since() + debounce` is the wake-up deadline),
//! which keeps ferris-core to its charter — no clocks.
//!
//! The rules, in the order [`decide`](Presenter::decide) applies them:
//! - the **deadline** firing presents the coalesced frame;
//! - a **navigation** (route change) presents immediately, except a cold
//!   Reader open may wait one debounce interval so background work can replace
//!   its transient progress screen with readable content;
//! - a **standby/power** transition presents immediately — a mode change must
//!   show at once;
//! - an input that **resumed light sleep** presents immediately — the wake
//!   press must not pay the normal presentation debounce;
//! - a **command** that changed state presents immediately — scripted serial
//!   injections are deliberate and tooling expects a `shot` right after a
//!   `press` to capture the new frame;
//! - any other un-presented change **arms** the debounce; an input **event**
//!   re-arms it (reset-on-each-press is what coalesces a physical button
//!   burst into one frame), while a background slice arms it *once* and
//!   leaves the deadline alone (slices run back-to-back, and re-arming on
//!   each pushed the deadline forever).

/// Why the shell's loop woke this iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// An input event (button press or sensor sample) was handled.
    Event,
    /// A scripted debug command was handled.
    Command,
    /// A physical input resumed the MCU from transparent light sleep.
    Resume,
    /// A background work slice ran.
    Background,
    /// The render-debounce deadline fired.
    Deadline,
}

/// What the shell observed from the app after handling the wake.
#[derive(Debug, Clone, Copy, Default)]
pub struct Observed {
    /// [`App::take_navigated`](crate::App::take_navigated) — the wake pushed,
    /// popped, or replaced an activity.
    pub navigated: bool,
    /// [`App::defer_navigation_presentation`](crate::App::defer_navigation_presentation)
    /// — this navigation is a cold Reader open whose page is not ready yet.
    pub defer_navigation_presentation: bool,
    /// [`App::needs_render`](crate::App::needs_render) — an un-presented
    /// change exists.
    pub needs_render: bool,
    /// The app entered/left button-lock standby or changed deep-sleep state
    /// across handling the wake.
    pub device_mode_changed: bool,
}

/// The policy's verdict for one loop iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Push the coalesced frame to the panel now.
    Present,
    /// The screen just went stale — the first un-presented change since the
    /// last present armed the debounce deadline. This is the moment the
    /// state-vs-glass divergence window opens (the firmware's `[TRACE] dirty`
    /// line).
    Dirty,
    /// Nothing to present: the screen is current, or the deadline was already
    /// armed (an input event re-arms it silently).
    Hold,
}

/// How long input must go quiet before the shell presents the coalesced
/// frame, in milliseconds. A reset-on-each-press debounce: a run of rapid
/// presses repaints *once*, after the last one settles. Kept short so a
/// deliberate single tap still feels prompt against the panel's own
/// multi-second refresh. Lives with the machine (not the firmware) so the
/// emulator's virtual-time mode paces exactly like the device.
pub const RENDER_DEBOUNCE_MS: u64 = 300;

/// The present-vs-hold state machine. State is one field: the instant of the
/// most recent un-presented change, if any — `Some` means a repaint is owed
/// one debounce interval after it.
pub struct Presenter<T> {
    last_change: Option<T>,
}

impl<T: Copy> Presenter<T> {
    #[must_use]
    pub const fn new() -> Self {
        Self { last_change: None }
    }

    /// The instant of the most recent un-presented change, if a repaint is
    /// owed. The shell arms its wake-up timer at this plus the debounce
    /// interval ([`RENDER_DEBOUNCE_MS`]); `None` means the screen is current
    /// and no deadline is armed.
    #[must_use]
    pub fn pending_since(&self) -> Option<T> {
        self.last_change
    }

    /// Decide what this iteration does, after the app handled the wake.
    /// `now` is only stored (never compared), so any monotonic instant works.
    pub fn decide(&mut self, wake: Wake, observed: Observed, now: T) -> Decision {
        let present = wake == Wake::Deadline
            || (observed.navigated && !observed.defer_navigation_presentation)
            || observed.device_mode_changed
            || (matches!(wake, Wake::Command | Wake::Resume) && observed.needs_render);
        if present {
            // Presenting paints every pending change; any armed deadline is
            // consumed with it.
            self.last_change = None;
            return Decision::Present;
        }
        if !observed.needs_render {
            return Decision::Hold;
        }
        if self.last_change.is_none() {
            self.last_change = Some(now);
            return Decision::Dirty;
        }
        if wake == Wake::Event {
            self.last_change = Some(now);
        }
        Decision::Hold
    }
}

impl<T: Copy> Default for Presenter<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed() -> Observed {
        Observed {
            needs_render: true,
            ..Observed::default()
        }
    }

    #[test]
    fn press_burst_coalesces_into_one_deadline_present() {
        let mut p = Presenter::new();
        // First press arms the debounce; the burst re-arms it silently.
        assert_eq!(p.decide(Wake::Event, changed(), 0u64), Decision::Dirty);
        assert_eq!(p.decide(Wake::Event, changed(), 50), Decision::Hold);
        assert_eq!(p.decide(Wake::Event, changed(), 100), Decision::Hold);
        assert_eq!(
            p.pending_since(),
            Some(100),
            "each press must re-arm the deadline to itself"
        );
        // The deadline fires once input has gone quiet: one present.
        assert_eq!(p.decide(Wake::Deadline, changed(), 400), Decision::Present);
        assert_eq!(p.pending_since(), None, "presenting consumes the deadline");
    }

    #[test]
    fn navigation_presents_immediately() {
        let mut p = Presenter::new();
        let observed = Observed {
            navigated: true,
            needs_render: true,
            ..Observed::default()
        };
        assert_eq!(p.decide(Wake::Event, observed, 0u64), Decision::Present);
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn cold_reader_navigation_waits_for_the_deadline() {
        let mut p = Presenter::new();
        let observed = Observed {
            navigated: true,
            defer_navigation_presentation: true,
            needs_render: true,
            ..Observed::default()
        };
        assert_eq!(p.decide(Wake::Event, observed, 0u64), Decision::Dirty);
        assert_eq!(p.pending_since(), Some(0));
        assert_eq!(p.decide(Wake::Deadline, changed(), 300), Decision::Present);
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn command_keeps_a_cold_reader_navigation_immediate() {
        let mut p = Presenter::new();
        let observed = Observed {
            navigated: true,
            defer_navigation_presentation: true,
            needs_render: true,
            ..Observed::default()
        };
        assert_eq!(p.decide(Wake::Command, observed, 0u64), Decision::Present);
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn navigation_consumes_a_pending_debounce() {
        let mut p = Presenter::new();
        // A scroll armed the debounce, then the user navigated away: the
        // present paints both changes and the stale deadline must not linger.
        assert_eq!(p.decide(Wake::Event, changed(), 0u64), Decision::Dirty);
        let observed = Observed {
            navigated: true,
            needs_render: true,
            ..Observed::default()
        };
        assert_eq!(p.decide(Wake::Event, observed, 50), Decision::Present);
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn background_slices_arm_the_deadline_once() {
        // Regression: back-to-back decode slices re-armed the debounce on
        // every iteration, pushing the deadline forever — no progress repaint
        // until the whole decode finished.
        let mut p = Presenter::new();
        assert_eq!(p.decide(Wake::Background, changed(), 0u64), Decision::Dirty);
        assert_eq!(p.decide(Wake::Background, changed(), 50), Decision::Hold);
        assert_eq!(p.decide(Wake::Background, changed(), 100), Decision::Hold);
        assert_eq!(
            p.pending_since(),
            Some(0),
            "background slices must not push the armed deadline"
        );
        assert_eq!(p.decide(Wake::Deadline, changed(), 300), Decision::Present);
    }

    #[test]
    fn command_that_changed_state_presents_immediately() {
        // Tooling expects a `shot` right after a `press` to capture the new
        // frame, so scripted injections never wait out the debounce.
        let mut p = Presenter::new();
        assert_eq!(p.decide(Wake::Command, changed(), 0u64), Decision::Present);
    }

    #[test]
    fn light_sleep_resume_presents_immediately() {
        let mut p = Presenter::new();
        assert_eq!(p.decide(Wake::Resume, changed(), 0u64), Decision::Present);
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn command_that_changed_nothing_holds() {
        // A pure query (trace toggle, scene dump on a current screen) must
        // not flash the panel.
        let mut p = Presenter::new();
        assert_eq!(
            p.decide(Wake::Command, Observed::default(), 0u64),
            Decision::Hold
        );
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn command_presents_a_pending_debounced_change() {
        // A screen query while the debounce is armed presents first, so the
        // dump describes what is actually on glass.
        let mut p = Presenter::new();
        assert_eq!(p.decide(Wake::Event, changed(), 0u64), Decision::Dirty);
        assert_eq!(p.decide(Wake::Command, changed(), 50), Decision::Present);
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn device_mode_transition_presents_immediately() {
        let mut p = Presenter::new();
        let observed = Observed {
            defer_navigation_presentation: true,
            needs_render: true,
            device_mode_changed: true,
            ..Observed::default()
        };
        assert_eq!(p.decide(Wake::Event, observed, 0u64), Decision::Present);
    }

    #[test]
    fn a_no_change_wake_holds_without_arming() {
        let mut p = Presenter::new();
        assert_eq!(
            p.decide(Wake::Event, Observed::default(), 0u64),
            Decision::Hold
        );
        assert_eq!(p.pending_since(), None, "nothing to repaint, no deadline");
    }

    #[test]
    fn deadline_present_clears_even_without_pending_render() {
        // A deadline racing a state change that already presented: the wake
        // still presents (a no-op render) and leaves nothing armed.
        let mut p = Presenter::new();
        assert_eq!(p.decide(Wake::Event, changed(), 0u64), Decision::Dirty);
        assert_eq!(
            p.decide(Wake::Deadline, Observed::default(), 300),
            Decision::Present
        );
        assert_eq!(p.pending_since(), None);
    }

    #[test]
    fn event_after_background_arm_still_rearms() {
        // The once-only rule is per *background* slices; a physical press in
        // the middle of a decode still resets the deadline (the user is
        // scrolling — coalesce their burst).
        let mut p = Presenter::new();
        assert_eq!(p.decide(Wake::Background, changed(), 0u64), Decision::Dirty);
        assert_eq!(p.decide(Wake::Event, changed(), 200), Decision::Hold);
        assert_eq!(
            p.pending_since(),
            Some(200),
            "a press re-arms even mid-decode"
        );
    }
}
