//! Input event types: the [`Button`]s, [`TiltDirection`], and [`InputEvent`]
//! the application core consumes. The concrete tracker that turns raw sampled
//! button state into these events lives in the `ferris-input` crate — kept
//! host-testable and out of this plain-type/trait boundary crate.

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
