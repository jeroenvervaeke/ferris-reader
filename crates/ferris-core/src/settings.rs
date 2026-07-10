//! User settings: the schema, the physical→logical button remap, and the
//! persistence encoding.
//!
//! Mirrors the role of the C++ `CrossPointSettings` but only carries what
//! the current feature set can act on — new fields arrive with the features
//! that consume them (a stored setting nothing reads is dead weight and a
//! forward-compat hazard). Persistence is a small self-validating blob:
//! `ferris-hal`'s `SettingsStore` moves the bytes, this module owns what
//! they mean.

use ferris_hal::{Button, InputEvent, SETTINGS_MAX_BYTES};

/// What the four physical front buttons do, listed in physical order
/// (the hardware's Back, Confirm, Left, Right positions). The same four
/// presets as the C++ firmware's `FRONT_BUTTON_LAYOUT`
/// (`CrossPointSettings.h`), with identical position→role semantics
/// (verified against the legacy-layout migration in
/// `CrossPointSettings.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum FrontButtonLayout {
    #[default]
    BackConfirmLeftRight = 0,
    LeftRightBackConfirm = 1,
    LeftBackConfirmRight = 2,
    BackConfirmRightLeft = 3,
}

impl FrontButtonLayout {
    pub const ALL: [FrontButtonLayout; 4] = [
        FrontButtonLayout::BackConfirmLeftRight,
        FrontButtonLayout::LeftRightBackConfirm,
        FrontButtonLayout::LeftBackConfirmRight,
        FrontButtonLayout::BackConfirmRightLeft,
    ];

    /// The logical role of each physical front-button position, in physical
    /// order (Back, Confirm, Left, Right positions). Single source of truth:
    /// the remap, the UI label, and the cycling order all derive from
    /// [`FrontButtonLayout::ALL`] and this table.
    const fn roles(self) -> [Button; 4] {
        use Button::{Back, Confirm, Left, Right};
        match self {
            FrontButtonLayout::BackConfirmLeftRight => [Back, Confirm, Left, Right],
            FrontButtonLayout::LeftRightBackConfirm => [Left, Right, Back, Confirm],
            FrontButtonLayout::LeftBackConfirmRight => [Left, Back, Confirm, Right],
            FrontButtonLayout::BackConfirmRightLeft => [Back, Confirm, Right, Left],
        }
    }

    /// Map a *physical* button to its *logical* role under this layout.
    /// Side buttons and Power are never remapped (same rule as the C++
    /// `MappedInputManager`: only the four front buttons are configurable).
    #[must_use]
    pub fn map(self, physical: Button) -> Button {
        let roles = self.roles();
        match physical {
            Button::Back => roles[0],
            Button::Confirm => roles[1],
            Button::Left => roles[2],
            Button::Right => roles[3],
            Button::Up | Button::Down | Button::Power => physical,
        }
    }

    /// UI label: the physical row read left to right.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            FrontButtonLayout::BackConfirmLeftRight => "Back OK < >",
            FrontButtonLayout::LeftRightBackConfirm => "< > Back OK",
            FrontButtonLayout::LeftBackConfirmRight => "< Back OK >",
            FrontButtonLayout::BackConfirmRightLeft => "Back OK > <",
        }
    }
}

/// How many consecutive fast (differential) updates may run before the app
/// forces a ghost-clearing scrub. Same option values as the C++ firmware's
/// `REFRESH_FREQUENCY` (`CrossPointSettings.h`); default every 15, as there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RefreshFrequency {
    Every1 = 0,
    Every5 = 1,
    Every10 = 2,
    #[default]
    Every15 = 3,
    Every30 = 4,
}

impl RefreshFrequency {
    pub const ALL: [RefreshFrequency; 5] = [
        RefreshFrequency::Every1,
        RefreshFrequency::Every5,
        RefreshFrequency::Every10,
        RefreshFrequency::Every15,
        RefreshFrequency::Every30,
    ];

    /// The Nth consecutive fast update is escalated to a scrub.
    #[must_use]
    pub fn updates(self) -> u8 {
        match self {
            RefreshFrequency::Every1 => 1,
            RefreshFrequency::Every5 => 5,
            RefreshFrequency::Every10 => 10,
            RefreshFrequency::Every15 => 15,
            RefreshFrequency::Every30 => 30,
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            RefreshFrequency::Every1 => "Every update",
            RefreshFrequency::Every5 => "Every 5",
            RefreshFrequency::Every10 => "Every 10",
            RefreshFrequency::Every15 => "Every 15",
            RefreshFrequency::Every30 => "Every 30",
        }
    }
}

/// Cycle to the next value in `all`, wrapping. Shared by the settings UI so
/// every enum cycles the same way and can't skip variants.
pub(crate) fn cycle<T: Copy + PartialEq>(all: &[T], current: T, forward: bool) -> T {
    let index = all.iter().position(|&v| v == current).unwrap_or(0);
    let last = all.len() - 1;
    let next = match (forward, index) {
        (true, i) if i == last => 0,
        (true, i) => i + 1,
        (false, 0) => last,
        (false, i) => i - 1,
    };
    all[next]
}

/// All persisted user settings. Small and `Copy`: activities that edit
/// settings hold a value and hand the whole struct back through
/// `Outcome::UpdateSettings` — no shared mutable state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Settings {
    pub front_button_layout: FrontButtonLayout,
    pub refresh_frequency: RefreshFrequency,
}

/// Encoded settings bytes, sized by the `ferris-hal` blob contract.
pub type SettingsBytes = heapless::Vec<u8, SETTINGS_MAX_BYTES>;

const MAGIC: [u8; 2] = *b"FR";
const VERSION: u8 = 1;
/// magic(2) + version(1) + payload_len(1)
const HEADER_LEN: usize = 4;

/// CRC-8 (poly 0x31, init 0xFF) — the usual Maxim/Dallas variant, enough to
/// reject torn flash writes and stale garbage.
fn crc8(bytes: &[u8]) -> u8 {
    let mut crc: u8 = 0xFF;
    for &byte in bytes {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x31
            } else {
                crc << 1
            };
        }
    }
    crc
}

impl Settings {
    /// Serialize for a `SettingsStore`:
    /// `magic(2) | version(1) | payload_len(1) | payload | crc8(1)`,
    /// crc over everything before it. New fields append to the payload;
    /// `VERSION` bumps only if existing bytes change meaning.
    #[must_use]
    pub fn encode(&self) -> SettingsBytes {
        let mut bytes = SettingsBytes::new();
        let payload = [self.front_button_layout as u8, self.refresh_frequency as u8];
        // Infallible by construction: header + payload + crc byte fits
        // SETTINGS_MAX_BYTES (compile-time checked).
        const _: () = assert!(HEADER_LEN + PAYLOAD_LEN < SETTINGS_MAX_BYTES);
        let _ = bytes.extend_from_slice(&MAGIC);
        let _ = bytes.push(VERSION);
        let _ = bytes.push(payload.len() as u8);
        let _ = bytes.extend_from_slice(&payload);
        let _ = bytes.push(crc8(&bytes));
        bytes
    }

    /// Decode a stored blob. `None` = unusable (missing, corrupt, or from an
    /// incompatible future version) — boot with defaults. Within a valid
    /// blob the decode is tolerant: a payload shorter than the current
    /// schema leaves the missing trailing fields at their defaults (how a
    /// firmware upgrade picks up an old blob), and an out-of-range enum
    /// byte falls back to that field's default (how a downgrade survives a
    /// value it never knew).
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Settings> {
        if bytes.len() < HEADER_LEN + 1 || bytes[..2] != MAGIC || bytes[2] != VERSION {
            return None;
        }
        let payload_len = bytes[3] as usize;
        let total = HEADER_LEN + payload_len + 1;
        if bytes.len() < total {
            return None;
        }
        if crc8(&bytes[..total - 1]) != bytes[total - 1] {
            return None;
        }
        let payload = &bytes[HEADER_LEN..total - 1];

        let mut settings = Settings::default();
        if let Some(&raw) = payload.first() {
            if let Some(&layout) = FrontButtonLayout::ALL.get(raw as usize) {
                settings.front_button_layout = layout;
            }
        }
        if let Some(&raw) = payload.get(1) {
            if let Some(&freq) = RefreshFrequency::ALL.get(raw as usize) {
                settings.refresh_frequency = freq;
            }
        }
        Some(settings)
    }

    /// Apply the front-button remap to an input event: physical button in,
    /// logical role out. Tilt and non-front buttons pass through.
    #[must_use]
    pub fn map_input(&self, event: InputEvent) -> InputEvent {
        match event {
            InputEvent::Press(b) => InputEvent::Press(self.front_button_layout.map(b)),
            InputEvent::LongPress(b) => InputEvent::LongPress(self.front_button_layout.map(b)),
            InputEvent::Tilt(_) => event,
        }
    }
}

/// Current payload size; the encode-capacity assert above uses it.
const PAYLOAD_LEN: usize = 2;

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn encode_decode_roundtrips_every_combination() {
        for &layout in &FrontButtonLayout::ALL {
            for &freq in &RefreshFrequency::ALL {
                let settings = Settings {
                    front_button_layout: layout,
                    refresh_frequency: freq,
                };
                assert_eq!(Settings::decode(&settings.encode()), Some(settings));
            }
        }
    }

    #[test]
    fn corrupt_blobs_are_rejected() {
        let good = Settings::default().encode();
        // Flip each byte in turn: every single-byte corruption must fail
        // decode (magic/version/crc), never mis-decode.
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0xA5;
            assert_eq!(Settings::decode(&bad), None, "byte {i} corrupted");
        }
        assert_eq!(Settings::decode(&[]), None);
        assert_eq!(Settings::decode(&good[..good.len() - 1]), None);
        assert_eq!(Settings::decode(&[0xFF; 64]), None);
    }

    #[test]
    fn shorter_old_payload_defaults_missing_fields() {
        // A version-1 blob written before refresh_frequency existed:
        // one payload byte only.
        let mut blob = std::vec![
            b'F',
            b'R',
            VERSION,
            1,
            FrontButtonLayout::LeftRightBackConfirm as u8
        ];
        blob.push(crc8(&blob));
        let settings = Settings::decode(&blob).expect("valid short blob");
        assert_eq!(
            settings.front_button_layout,
            FrontButtonLayout::LeftRightBackConfirm
        );
        assert_eq!(settings.refresh_frequency, RefreshFrequency::default());
    }

    #[test]
    fn out_of_range_field_bytes_fall_back_to_defaults() {
        let mut blob = std::vec![b'F', b'R', VERSION, 2, 200, 201];
        blob.push(crc8(&blob));
        assert_eq!(Settings::decode(&blob), Some(Settings::default()));
    }

    #[test]
    fn future_longer_payload_still_decodes_known_fields() {
        // A newer firmware appended a third field; ours must read the two
        // it knows and validate the crc over the whole payload.
        let mut blob = std::vec![
            b'F',
            b'R',
            VERSION,
            3,
            FrontButtonLayout::LeftBackConfirmRight as u8,
            RefreshFrequency::Every5 as u8,
            7
        ];
        blob.push(crc8(&blob));
        let settings = Settings::decode(&blob).expect("valid longer blob");
        assert_eq!(
            settings.front_button_layout,
            FrontButtonLayout::LeftBackConfirmRight
        );
        assert_eq!(settings.refresh_frequency, RefreshFrequency::Every5);
    }

    #[test]
    fn front_layout_map_matches_cpp_migration_table() {
        use Button::{Back, Confirm, Left, Right, Up};
        // CrossPointSettings.cpp LEFT_RIGHT_BACK_CONFIRM migration:
        // logical Left <- physical BACK, logical Right <- physical CONFIRM,
        // logical Back <- physical LEFT, logical Confirm <- physical RIGHT.
        let layout = FrontButtonLayout::LeftRightBackConfirm;
        assert_eq!(layout.map(Back), Left);
        assert_eq!(layout.map(Confirm), Right);
        assert_eq!(layout.map(Left), Back);
        assert_eq!(layout.map(Right), Confirm);
        // Side buttons never remap.
        assert_eq!(layout.map(Up), Up);
        // The default layout is the identity.
        for b in Button::ALL {
            assert_eq!(FrontButtonLayout::BackConfirmLeftRight.map(b), b);
        }
    }

    #[test]
    fn every_layout_is_a_permutation_of_the_front_roles() {
        use Button::{Back, Confirm, Left, Right};
        for layout in FrontButtonLayout::ALL {
            let mut roles = layout.roles();
            roles.sort_unstable_by_key(|b| *b as u8);
            assert_eq!(roles, [Back, Confirm, Left, Right], "{layout:?}");
        }
    }

    #[test]
    fn cycle_wraps_both_directions() {
        let all = FrontButtonLayout::ALL;
        assert_eq!(cycle(&all, all[3], true), all[0]);
        assert_eq!(cycle(&all, all[0], false), all[3]);
        assert_eq!(cycle(&all, all[1], true), all[2]);
    }
}
