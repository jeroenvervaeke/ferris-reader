//! Input event types and the button press tracker.
//!
//! The types ([`Button`], [`TiltDirection`], [`InputEvent`]) are what the
//! application core consumes; the tracker below turns raw sampled button state
//! into those events.
//!
//! The tracker is the *time-parametrized but clock-free* part of the input
//! driver: the firmware feeds it raw sampled button state plus a millisecond
//! timestamp, and it emits [`InputEvent`]s. Keeping it host-side (rather than
//! in the firmware crate) makes the gesture logic host-testable — the same
//! reason `ferris-core` owns no clocks.
//!
//! Semantics (debounce values from the freeink-sdk `InputManager`):
//! - Raw state must hold for [`DEBOUNCE_MS`] before edges are applied.
//! - A button held for [`LONG_PRESS_MS`] emits `LongPress` once, while
//!   still held (so "hold to act" doesn't require releasing).
//! - Releasing earlier emits `Press` on the release edge. Press therefore
//!   costs the physical hold duration in latency (~100ms for a normal tap);
//!   that is the price of distinguishing the two gestures at all, and it is
//!   well under any e-ink refresh.
//!
//! The C++ firmware instead polls `getHeldTime()` with per-feature
//! thresholds (400/700/1000ms in `ReaderUtils.h`); in ferris's event model
//! the driver classifies the gesture once and activities consume semantic
//! `Press`/`LongPress` events.

/// Physical buttons, mirroring `HalGPIO::BTN_*` in the C++ firmware.
/// Logical remapping (Back/Confirm swap, page-turn side swap) is an
/// application-core concern layered on top, exactly like C++
/// `MappedInputManager`.
///
/// The discriminants are the `InputManager` BTN_* indices; bitmask-based
/// input code derives bit positions from them (`1 << button as u8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Button {
    Back = 0,
    Confirm = 1,
    Left = 2,
    Right = 3,
    /// Side button (upper).
    Up = 4,
    /// Side button (lower).
    Down = 5,
    Power = 6,
}

impl Button {
    /// Every button, in discriminant order. Input drivers iterate this to
    /// translate edge masks back to buttons.
    pub const ALL: [Button; 7] = [
        Button::Back,
        Button::Confirm,
        Button::Left,
        Button::Right,
        Button::Up,
        Button::Down,
        Button::Power,
    ];
}

// Compile-time enforcement of the ALL/discriminant contract: the table must
// be dense and in discriminant order, and every discriminant must fit a u8
// bitmask. A misordered ALL or a discriminant >= 8 fails the build instead
// of aliasing buttons at runtime.
const _: () = {
    let mut i = 0;
    while i < Button::ALL.len() {
        assert!(Button::ALL[i] as usize == i);
        i += 1;
    }
    assert!(Button::ALL.len() <= 8);
};

/// Tilt gesture direction reported by the IMU (X3 only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TiltDirection {
    Forward,
    Backward,
}

/// A single input event delivered to the application core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Press(Button),
    LongPress(Button),
    /// IMU tilt gesture. Only ever produced on devices where
    /// [`DeviceCapabilities::imu`](crate::DeviceCapabilities::imu) is true.
    Tilt(TiltDirection),
}

/// Raw state must hold this long before press/release edges are applied
/// (freeink-sdk `InputManager` DEBOUNCE_DELAY).
pub const DEBOUNCE_MS: u64 = 5;

/// Held this long → the press is a long-press.
pub const LONG_PRESS_MS: u64 = 500;

/// A set of currently-held buttons. Bit positions come from the `Button`
/// discriminants, never from local index math (a compile-time assert in
/// `lib.rs` keeps discriminants dense and < 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ButtonSet(u8);

impl ButtonSet {
    pub fn insert(&mut self, button: Button) {
        self.0 |= 1 << button as u8;
    }

    #[must_use]
    pub fn contains(self, button: Button) -> bool {
        self.0 & (1 << button as u8) != 0
    }

    /// Buttons held in `self` that were not held in `previous`.
    pub fn newly_pressed(self, previous: ButtonSet) -> impl Iterator<Item = Button> {
        Self(self.0 & !previous.0).iter()
    }

    /// Buttons held in `previous` that are no longer held in `self`.
    pub fn newly_released(self, previous: ButtonSet) -> impl Iterator<Item = Button> {
        Self(previous.0 & !self.0).iter()
    }

    pub fn iter(self) -> impl Iterator<Item = Button> {
        Button::ALL.into_iter().filter(move |&b| self.contains(b))
    }
}

/// Per-button debounce + press/long-press state machine.
///
/// Drive it with [`InputTracker::update`] at the driver's poll cadence.
/// Events come out through a visitor closure so the tracker allocates
/// nothing and doesn't dictate a queue type.
#[derive(Debug, Default)]
pub struct InputTracker {
    /// Last raw (un-debounced) sample; changes reset the debounce clock.
    last_raw: ButtonSet,
    /// The debounced state edges are computed against.
    debounced: ButtonSet,
    last_change_ms: u64,
    /// When each held button was (debounced-)pressed. Indexed by `Button`
    /// discriminant; only meaningful while the button is in `debounced`.
    pressed_at_ms: [u64; Button::ALL.len()],
    /// Buttons whose current hold already emitted `LongPress` (so release
    /// emits nothing, and `LongPress` fires once per hold).
    long_fired: ButtonSet,
}

impl InputTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one raw sample at time `now_ms` (any monotonic millisecond
    /// clock). Emits zero or more events, press/release edges first.
    pub fn update(&mut self, raw: ButtonSet, now_ms: u64, mut emit: impl FnMut(InputEvent)) {
        if raw != self.last_raw {
            self.last_change_ms = now_ms;
            self.last_raw = raw;
        } else if raw != self.debounced && now_ms - self.last_change_ms >= DEBOUNCE_MS {
            for button in raw.newly_pressed(self.debounced) {
                self.pressed_at_ms[button as usize] = now_ms;
            }
            let mut released = ButtonSet::default();
            for button in raw.newly_released(self.debounced) {
                if !self.long_fired.contains(button) {
                    emit(InputEvent::Press(button));
                }
                released.insert(button);
            }
            self.long_fired = ButtonSet(self.long_fired.0 & !released.0);
            self.debounced = raw;
        }

        // Long-press scan over held (debounced) buttons — fires while the
        // button is still down, once per hold.
        for button in self.debounced.iter() {
            if !self.long_fired.contains(button)
                && now_ms - self.pressed_at_ms[button as usize] >= LONG_PRESS_MS
            {
                self.long_fired.insert(button);
                emit(InputEvent::LongPress(button));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    /// Drive the tracker with (state, time) samples and collect emissions.
    fn run(samples: &[(ButtonSet, u64)]) -> Vec<InputEvent> {
        let mut tracker = InputTracker::new();
        let mut events = Vec::new();
        for &(raw, at) in samples {
            tracker.update(raw, at, |e| events.push(e));
        }
        events
    }

    fn held(buttons: &[Button]) -> ButtonSet {
        let mut set = ButtonSet::default();
        for &b in buttons {
            set.insert(b);
        }
        set
    }

    const IDLE: ButtonSet = ButtonSet(0);

    #[test]
    fn short_tap_emits_press_on_release() {
        let down = held(&[Button::Confirm]);
        let events = run(&[
            (down, 0),
            (down, 10), // debounced press edge
            (IDLE, 100),
            (IDLE, 110), // debounced release edge -> Press
        ]);
        assert_eq!(events, [InputEvent::Press(Button::Confirm)]);
    }

    #[test]
    fn long_hold_emits_long_press_while_held_and_nothing_on_release() {
        let down = held(&[Button::Back]);
        let events = run(&[
            (down, 0),
            (down, 10),
            (down, 400), // still short
            (down, 520), // crosses LONG_PRESS_MS -> LongPress
            (down, 600), // must not re-fire
            (IDLE, 700),
            (IDLE, 710), // release after a long-press is silent
        ]);
        assert_eq!(events, [InputEvent::LongPress(Button::Back)]);
    }

    #[test]
    fn bounce_shorter_than_debounce_is_ignored() {
        let down = held(&[Button::Up]);
        let events = run(&[(down, 0), (IDLE, 2), (down, 4), (IDLE, 6), (IDLE, 20)]);
        assert_eq!(events, []);
    }

    #[test]
    fn long_press_threshold_counts_from_debounced_press() {
        // Press at t=0, debounced at t=10: the hold clock starts at the
        // debounced edge, so t=505 (495ms held) is still short and t=510
        // crosses the threshold.
        let down = held(&[Button::Down]);
        let short = run(&[(down, 0), (down, 10), (down, 505)]);
        assert_eq!(short, []);
        let long = run(&[(down, 0), (down, 10), (down, 510)]);
        assert_eq!(long, [InputEvent::LongPress(Button::Down)]);
    }

    #[test]
    fn tap_after_long_press_works_again() {
        let down = held(&[Button::Confirm]);
        let events = run(&[
            (down, 0),
            (down, 10),
            (down, 520), // LongPress
            (IDLE, 600),
            (IDLE, 610),
            (down, 700),
            (down, 710),
            (IDLE, 800),
            (IDLE, 810), // fresh hold -> Press
        ]);
        assert_eq!(
            events,
            [
                InputEvent::LongPress(Button::Confirm),
                InputEvent::Press(Button::Confirm)
            ]
        );
    }

    #[test]
    fn chord_tracks_buttons_independently() {
        // Up goes down at 0 and is held long; Down taps in the middle.
        let up = held(&[Button::Up]);
        let both = held(&[Button::Up, Button::Down]);
        let events = run(&[
            (up, 0),
            (up, 10),
            (both, 100),
            (both, 110),
            (up, 200),
            (up, 210), // Down released short -> Press(Down)
            (up, 520), // Up crosses threshold -> LongPress(Up)
            (IDLE, 600),
            (IDLE, 610), // Up release silent
        ]);
        assert_eq!(
            events,
            [
                InputEvent::Press(Button::Down),
                InputEvent::LongPress(Button::Up)
            ]
        );
    }
}
