//! Input event types: the [`Button`]s and [`InputEvent`]s the application
//! core consumes. The concrete tracker that turns raw sampled
//! button state into these events lives in the `ferris-input` crate — kept
//! host-testable and out of this plain-type/trait boundary crate.

/// Physical buttons — the seven keys on the device. Logical remapping
/// (Back/Confirm swap, page-turn side swap) is an application-core concern
/// layered on top.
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

    fn name(self) -> &'static str {
        match self {
            Self::Back => "back",
            Self::Confirm => "confirm",
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
            Self::Power => "power",
        }
    }
}

impl core::str::FromStr for Button {
    type Err = ();

    #[inline]
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|button| name.eq_ignore_ascii_case(button.name()))
            .ok_or(())
    }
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

/// A single input event delivered to the application core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Press(Button),
    LongPress(Button),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_names_parse_case_insensitively() {
        for (name, button) in [
            ("back", Button::Back),
            ("confirm", Button::Confirm),
            ("left", Button::Left),
            ("right", Button::Right),
            ("up", Button::Up),
            ("down", Button::Down),
            ("power", Button::Power),
        ] {
            assert_eq!(name.parse(), Ok(button));
        }
        assert_eq!("CoNfIrM".parse(), Ok(Button::Confirm));
        assert_eq!("middle".parse::<Button>(), Err(()));
        assert_eq!("".parse::<Button>(), Err(()));
    }
}
