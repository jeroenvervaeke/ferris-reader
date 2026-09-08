//! User settings: the schema, the physical→logical button remap, and the
//! persistence encoding.
//!
//! Holds only what
//! the current feature set can act on — new fields arrive with the features
//! that consume them (a stored setting nothing reads is dead weight and a
//! forward-compat hazard). Persistence is a small self-validating blob:
//! `ferris-hal`'s `Storage` moves the bytes, this module owns what
//! they mean.

use ferris_hal::{Button, InputEvent, Storage, StorageError, SETTINGS_MAX_BYTES};

use crate::state_paths::{FERRIS_DIR, SETTINGS_PATH};
use crate::typography::ReadSize;
use crate::Direction;

/// The four physical front-button positions, in hardware order. Used to
/// index [`FrontButtonMap`] and to place button-sheet tabs.
pub const FRONT_POSITIONS: [Button; 4] =
    [Button::Back, Button::Confirm, Button::Left, Button::Right];

/// The logical role of each physical front button, in physical order (the
/// hardware's Back, Confirm, Left, Right positions).
///
/// Always a permutation of the four front roles — [`FrontButtonMap::new`]
/// rejects anything else, so a mapping that loses a role (two buttons both
/// "Confirm", no "Back" anywhere) is unrepresentable. Same data as the C++
/// firmware's `frontButtonBack/Confirm/Left/Right` quad, stored inverted
/// (physical→logical) because our event flow translates in that direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrontButtonMap([Button; 4]);

impl Default for FrontButtonMap {
    /// Identity: each position does what its label says.
    fn default() -> Self {
        Self(FRONT_POSITIONS)
    }
}

impl FrontButtonMap {
    /// Build from roles-in-physical-order; `None` unless `roles` is a
    /// permutation of Back/Confirm/Left/Right.
    #[must_use]
    pub fn new(roles: [Button; 4]) -> Option<Self> {
        let mut seen = [false; 4];
        for role in roles {
            let index = match role {
                Button::Back => 0,
                Button::Confirm => 1,
                Button::Left => 2,
                Button::Right => 3,
                Button::Up | Button::Down | Button::Power => return None,
            };
            // `index` is 0..=3 by the match above, so this slot always exists.
            let slot = seen.get_mut(index)?;
            if *slot {
                return None;
            }
            *slot = true;
        }
        Some(Self(roles))
    }

    /// The roles in physical order (for the settings row and the wizard).
    #[must_use]
    pub fn roles(self) -> [Button; 4] {
        self.0
    }

    /// Map a *physical* button to its *logical* role. Side buttons and
    /// Power are never remapped: only the four front buttons are configurable.
    #[must_use]
    pub fn map(self, physical: Button) -> Button {
        match physical {
            Button::Back => self.0[0],
            Button::Confirm => self.0[1],
            Button::Left => self.0[2],
            Button::Right => self.0[3],
            Button::Up | Button::Down | Button::Power => physical,
        }
    }

    /// The physical position currently holding a logical role — where a
    /// button-sheet label for that role must be drawn.
    #[must_use]
    pub fn position_of(self, role: Button) -> Button {
        for (position, held) in FRONT_POSITIONS.iter().zip(self.0) {
            if held == role {
                return *position;
            }
        }
        // Non-front roles (Up/Down/Power) are their own position.
        role
    }
}

/// How many consecutive fast (differential) updates may run before the app
/// forces a ghost-clearing scrub. Default every 15 updates.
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
            RefreshFrequency::Every1 => "Every page",
            RefreshFrequency::Every5 => "Every 5 pages",
            RefreshFrequency::Every10 => "Every 10 pages",
            RefreshFrequency::Every15 => "Every 15 pages",
            RefreshFrequency::Every30 => "Every 30 pages",
        }
    }
}

/// How decoded images render on the page. `Gray` uses the panel's four tones —
/// which costs a second (grayscale) refresh on every page whose images carry
/// gray pixels, the visible "double flash". The B&W modes collapse an image's
/// grays to pure black/white as it is loaded (the cache keeps the 4-tone
/// pixels, so switching costs no re-decode), and a collapsed page presents in
/// a single refresh. `BwSmall` collapses only small images — inline equation
/// strips, whose grays are just antialiasing fuzz — while real figures keep
/// the four tones; `BwAll` collapses everything. The reader sheet applies it
/// immediately; changing it elsewhere takes effect on the next book open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageTones {
    #[default]
    Gray = 0,
    BwSmall = 1,
    BwAll = 2,
}

impl ImageTones {
    pub const ALL: [ImageTones; 3] = [ImageTones::Gray, ImageTones::BwSmall, ImageTones::BwAll];

    #[must_use]
    #[inline(never)] // share one flash/RAM label table across both settings UIs
    pub fn label(self) -> &'static str {
        match self {
            ImageTones::Gray => "Grayscale",
            ImageTones::BwSmall => "B&W small images",
            ImageTones::BwAll => "B&W all images",
        }
    }
}

/// How long the device may receive no user input before entering the normal
/// sleep state. Timing stays in the firmware/emulator shells; the core stores
/// only the user's policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum InactivityTimeout {
    #[default]
    Off = 0,
    Minutes5 = 1,
    Minutes15 = 2,
    Minutes30 = 3,
}

impl InactivityTimeout {
    pub const ALL: [InactivityTimeout; 4] = [
        InactivityTimeout::Off,
        InactivityTimeout::Minutes5,
        InactivityTimeout::Minutes15,
        InactivityTimeout::Minutes30,
    ];

    #[must_use]
    pub fn milliseconds(self) -> Option<u64> {
        match self {
            InactivityTimeout::Off => None,
            InactivityTimeout::Minutes5 => Some(5 * 60 * 1_000),
            InactivityTimeout::Minutes15 => Some(15 * 60 * 1_000),
            InactivityTimeout::Minutes30 => Some(30 * 60 * 1_000),
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            InactivityTimeout::Off => "Off",
            InactivityTimeout::Minutes5 => "5 min",
            InactivityTimeout::Minutes15 => "15 min",
            InactivityTimeout::Minutes30 => "30 min",
        }
    }
}

/// How long after physical input the firmware waits before transparent MCU
/// light sleep. USB attachment overrides this policy and keeps the MCU awake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum LightSleepDelay {
    #[default]
    Immediate = 0,
    Seconds1 = 1,
    Seconds5 = 2,
    Seconds30 = 3,
}

impl LightSleepDelay {
    pub const ALL: [LightSleepDelay; 4] = [
        LightSleepDelay::Immediate,
        LightSleepDelay::Seconds1,
        LightSleepDelay::Seconds5,
        LightSleepDelay::Seconds30,
    ];

    #[must_use]
    pub const fn milliseconds(self) -> u64 {
        match self {
            LightSleepDelay::Immediate => 0,
            LightSleepDelay::Seconds1 => 1_000,
            LightSleepDelay::Seconds5 => 5_000,
            LightSleepDelay::Seconds30 => 30_000,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            LightSleepDelay::Immediate => "Immediate",
            LightSleepDelay::Seconds1 => "1 sec",
            LightSleepDelay::Seconds5 => "5 sec",
            LightSleepDelay::Seconds30 => "30 sec",
        }
    }
}

/// Cycle to the next value in `all`, wrapping. Shared by the settings UI so
/// every enum cycles the same way and can't skip variants.
pub(crate) fn cycle<T: Copy + PartialEq>(all: &[T], current: T, direction: Direction) -> T {
    let index = all.iter().position(|&v| v == current).unwrap_or(0);
    let last = all.len() - 1;
    let next = match (direction, index) {
        (Direction::Forward, i) if i == last => 0,
        (Direction::Forward, i) => i + 1,
        (Direction::Backward, 0) => last,
        (Direction::Backward, i) => i - 1,
    };
    // `next` is in range for any non-empty `all`; fall back to the current value.
    all.get(next).copied().unwrap_or(current)
}

/// All persisted user settings. Small and `Copy`: activities that edit
/// settings hold a value and hand the whole struct back through
/// `Outcome::UpdateSettings` — no shared mutable state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Settings {
    pub front_buttons: FrontButtonMap,
    pub refresh_frequency: RefreshFrequency,
    /// Debug aid: when set, an EPUB is re-decoded to its block cache on every
    /// open instead of reusing the cached copy — so a change to the decoder or
    /// block format takes effect without bumping `CACHE_FORMAT` or clearing the
    /// card. Off by default; costs a full re-decode per open.
    pub disable_cache: bool,
    /// Reading text size for the book surface (the Luxi serif face). The reader
    /// sheet re-flows immediately; block-anchored positions keep the same place.
    pub font_size: ReadSize,
    /// How images render: the panel's four tones, or collapsed to pure
    /// black/white (see [`ImageTones`]).
    pub image_tones: ImageTones,
    /// Render book text with four-level anti-aliased glyphs. Off by default:
    /// an enabled text page pays the panel's grayscale refresh on every turn.
    pub text_antialias: bool,
    /// Automatic sleep after this much time without physical user input.
    pub inactivity_timeout: InactivityTimeout,
    /// Delay before transparent MCU light sleep after physical user input.
    pub light_sleep_delay: LightSleepDelay,
    /// Decode EPUB caches opportunistically outside the reader. Off by
    /// default: enabling it deliberately keeps the device awake until the
    /// library sweep has finished.
    pub predecode_books: bool,
}

/// Encoded settings bytes, sized by the `ferris-hal` blob contract.
pub type SettingsBytes = heapless::Vec<u8, SETTINGS_MAX_BYTES>;

const MAGIC: [u8; 2] = *b"FR";
/// v1 stored the front layout as one of four preset indices; v2 stores the
/// full four-role permutation. v1 blobs are migrated on decode.
const VERSION: u8 = 2;
/// magic(2) + version(1) + payload_len(1)
const HEADER_LEN: usize = 4;
/// Current payload: 4 role bytes + refresh frequency + disable-cache flag +
/// font-size index + image-tones index + text-antialias flag + inactivity
/// timeout index + light-sleep delay index + pre-decode flag.
const PAYLOAD_LEN: usize = 12;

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

/// Decode one role byte (a `Button` discriminant) — front roles only.
fn role_from_byte(byte: u8) -> Option<Button> {
    FRONT_POSITIONS.get(byte as usize).copied()
}

/// The persisted reading-size byte is [`ReadSize::index`]; [`Settings::decode`]
/// maps it back positionally through [`ReadSize::ALL`]. This pins the two
/// orderings together, so reordering either can't silently change the on-disk
/// meaning.
const _: () = assert!(
    ReadSize::ALL[0].index() == 0
        && ReadSize::ALL[1].index() == 1
        && ReadSize::ALL[2].index() == 2
        && ReadSize::ALL[3].index() == 3
);

/// The four preset layouts v1 could store, as roles-in-physical-order.
/// Kept only to migrate v1 blobs.
fn v1_preset_roles(preset: u8) -> Option<[Button; 4]> {
    use Button::{Back, Confirm, Left, Right};
    match preset {
        0 => Some([Back, Confirm, Left, Right]),
        1 => Some([Left, Right, Back, Confirm]),
        2 => Some([Left, Back, Confirm, Right]),
        3 => Some([Back, Confirm, Right, Left]),
        _ => None,
    }
}

impl Settings {
    /// Serialize for storage:
    /// `magic(2) | version(1) | payload_len(1) | payload | crc8(1)`,
    /// crc over everything before it. New fields append to the payload;
    /// `VERSION` bumps only if existing bytes change meaning.
    #[must_use]
    pub fn encode(&self) -> SettingsBytes {
        let mut bytes = SettingsBytes::new();
        let roles = self.front_buttons.roles();
        // The explicit type ties the array to PAYLOAD_LEN: adding a field
        // without growing the constant (and its size assert below) is a
        // compile error, not a silently drifted length byte.
        let payload: [u8; PAYLOAD_LEN] = [
            roles[0] as u8,
            roles[1] as u8,
            roles[2] as u8,
            roles[3] as u8,
            self.refresh_frequency as u8,
            self.disable_cache as u8,
            self.font_size.index(),
            self.image_tones as u8,
            self.text_antialias as u8,
            self.inactivity_timeout as u8,
            self.light_sleep_delay as u8,
            self.predecode_books as u8,
        ];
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
    /// incompatible future version) — boot with defaults. v1 blobs (preset
    /// layouts) are migrated. Within a valid blob the decode is tolerant: a
    /// payload shorter than the current schema leaves the missing trailing
    /// fields at their defaults (how a firmware upgrade picks up an old
    /// blob), and an invalid field (out-of-range byte, non-permutation
    /// role set) falls back to that field's default (how a downgrade
    /// survives a value it never knew).
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Settings> {
        if bytes.len() < HEADER_LEN + 1 || bytes.get(..2) != Some(MAGIC.as_slice()) {
            return None;
        }
        let version = *bytes.get(2)?;
        if version == 0 || version > VERSION {
            return None;
        }
        let payload_len = *bytes.get(3)? as usize;
        let total = HEADER_LEN + payload_len + 1;
        if bytes.len() < total {
            return None;
        }
        // `total >= HEADER_LEN + 1` and `bytes.len() >= total`, so the crc byte at
        // `total - 1` and the body before it are both in range.
        let (crc_body, rest) = bytes.split_at_checked(total - 1)?;
        let &crc_byte = rest.first()?;
        if crc8(crc_body) != crc_byte {
            return None;
        }
        let payload = crc_body.get(HEADER_LEN..)?;

        let mut settings = Settings::default();
        let refresh_byte = match version {
            1 => {
                // v1 payload: [preset, refresh].
                if let Some(roles) = payload.first().copied().and_then(v1_preset_roles) {
                    // v1 presets are permutations by construction.
                    settings.front_buttons = FrontButtonMap::new(roles).unwrap_or_default();
                }
                payload.get(1)
            }
            _ => {
                // v2 payload: [role0..role3, refresh].
                if let Some(&[r0, r1, r2, r3]) = payload.get(..4) {
                    let roles = [
                        role_from_byte(r0),
                        role_from_byte(r1),
                        role_from_byte(r2),
                        role_from_byte(r3),
                    ];
                    if let [Some(a), Some(b), Some(c), Some(d)] = roles {
                        settings.front_buttons =
                            FrontButtonMap::new([a, b, c, d]).unwrap_or_default();
                    }
                }
                payload.get(4)
            }
        };
        if let Some(&raw) = refresh_byte {
            if let Some(&freq) = RefreshFrequency::ALL.get(raw as usize) {
                settings.refresh_frequency = freq;
            }
        }
        // disable_cache appends after refresh (v2+); a v1 or pre-flag blob is too
        // short here, leaving the default (off).
        if let Some(&raw) = payload.get(5) {
            settings.disable_cache = raw != 0;
        }
        // font_size appends after disable_cache; an older/shorter blob leaves the
        // default, and an out-of-range index falls back to it too.
        if let Some(&raw) = payload.get(6) {
            if let Some(&size) = ReadSize::ALL.get(raw as usize) {
                settings.font_size = size;
            }
        }
        // image_tones appends after font_size; same tolerance.
        if let Some(&raw) = payload.get(7) {
            if let Some(&tones) = ImageTones::ALL.get(raw as usize) {
                settings.image_tones = tones;
            }
        }
        // text_antialias appends after image_tones; old blobs default off.
        if let Some(&raw) = payload.get(8) {
            settings.text_antialias = raw != 0;
        }
        // inactivity_timeout appends after text_antialias; old blobs default
        // to Off so an upgrade never starts sleeping unexpectedly.
        if let Some(&raw) = payload.get(9) {
            if let Some(&timeout) = InactivityTimeout::ALL.get(raw as usize) {
                settings.inactivity_timeout = timeout;
            }
        }
        // light_sleep_delay is transparent to old firmware and defaults to
        // immediate on old blobs, preserving the battery-first policy.
        if let Some(&raw) = payload.get(10) {
            if let Some(&delay) = LightSleepDelay::ALL.get(raw as usize) {
                settings.light_sleep_delay = delay;
            }
        }
        // predecode_books is opt-in: older blobs stay off so a firmware
        // upgrade never unexpectedly keeps the device awake rebuilding its
        // entire library.
        if let Some(&raw) = payload.get(11) {
            settings.predecode_books = raw != 0;
        }
        Some(settings)
    }

    /// Load the settings blob from storage ([`SETTINGS_PATH`]). `None` =
    /// nothing usable there (first boot, no card, corrupt file) — the
    /// caller falls back to [`Settings::default`].
    #[must_use]
    pub fn load_from(storage: &mut dyn Storage) -> Option<Settings> {
        let mut buf = [0u8; SETTINGS_MAX_BYTES];
        let n = storage.read_file(SETTINGS_PATH, &mut buf).ok()?;
        buf.get(..n).and_then(Settings::decode)
    }

    /// Persist the blob to storage, creating [`FERRIS_DIR`] if needed.
    /// Callers log failures; there is nothing smarter to do than keep
    /// running with the in-memory settings.
    pub fn save_to(&self, storage: &mut dyn Storage) -> Result<(), StorageError> {
        storage.create_dir(FERRIS_DIR)?;
        storage.write_file(SETTINGS_PATH, &self.encode())
    }

    /// Apply the front-button remap to an input event: physical button in,
    /// logical role out. Non-front buttons pass through unchanged.
    #[must_use]
    pub fn map_input(&self, event: InputEvent) -> InputEvent {
        match event {
            InputEvent::Press(b) => InputEvent::Press(self.front_buttons.map(b)),
            InputEvent::LongPress(b) => InputEvent::LongPress(self.front_buttons.map(b)),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use crate::test_support::MemStorage;

    use super::*;

    fn swapped() -> FrontButtonMap {
        use Button::{Back, Confirm, Left, Right};
        FrontButtonMap::new([Left, Right, Back, Confirm]).expect("permutation")
    }

    #[test]
    fn encode_decode_roundtrips() {
        for map in [FrontButtonMap::default(), swapped()] {
            for &freq in &RefreshFrequency::ALL {
                for disable_cache in [false, true] {
                    for &font_size in &ReadSize::ALL {
                        for &image_tones in &ImageTones::ALL {
                            for text_antialias in [false, true] {
                                for &inactivity_timeout in &InactivityTimeout::ALL {
                                    for &light_sleep_delay in &LightSleepDelay::ALL {
                                        let settings = Settings {
                                            front_buttons: map,
                                            refresh_frequency: freq,
                                            disable_cache,
                                            font_size,
                                            image_tones,
                                            text_antialias,
                                            inactivity_timeout,
                                            light_sleep_delay,
                                            predecode_books: false,
                                        };
                                        assert_eq!(
                                            Settings::decode(&settings.encode()),
                                            Some(settings)
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn corrupt_blobs_are_rejected() {
        let good = Settings::default().encode();
        // Flip each byte in turn: every single-byte corruption must fail
        // decode (magic/version/crc) or decode to valid settings — never
        // panic. Corruptions that keep magic+crc consistent can't exist
        // with a one-byte flip, so decode must return None.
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
    fn v1_blob_migrates_preset_to_permutation() {
        // A v1 blob storing preset 1 (LeftRightBackConfirm) + Every5.
        let mut blob = std::vec![b'F', b'R', 1, 2, 1, RefreshFrequency::Every5 as u8];
        blob.push(crc8(&blob));
        let settings = Settings::decode(&blob).expect("valid v1 blob");
        assert_eq!(settings.front_buttons, swapped());
        assert_eq!(settings.refresh_frequency, RefreshFrequency::Every5);
    }

    #[test]
    fn v1_out_of_range_preset_defaults() {
        let mut blob = std::vec![b'F', b'R', 1, 2, 200, 201];
        blob.push(crc8(&blob));
        assert_eq!(Settings::decode(&blob), Some(Settings::default()));
    }

    #[test]
    fn non_permutation_roles_fall_back_to_default_map() {
        use Button::{Back, Confirm};
        // Two Confirms, no Left: valid bytes, invalid mapping.
        let mut blob = std::vec![
            b'F',
            b'R',
            VERSION,
            5,
            Back as u8,
            Confirm as u8,
            Confirm as u8,
            Button::Right as u8,
            RefreshFrequency::Every5 as u8
        ];
        blob.push(crc8(&blob));
        let settings = Settings::decode(&blob).expect("crc-valid blob");
        assert_eq!(settings.front_buttons, FrontButtonMap::default());
        assert_eq!(settings.refresh_frequency, RefreshFrequency::Every5);
    }

    #[test]
    fn shorter_payload_defaults_missing_fields() {
        // A v2 blob written before refresh_frequency and disable_cache existed:
        // roles only.
        let roles = swapped().roles();
        let mut blob: Vec<u8> = std::vec![b'F', b'R', VERSION, 4];
        blob.extend(roles.iter().map(|&r| r as u8));
        blob.push(crc8(&blob));
        let settings = Settings::decode(&blob).expect("valid short blob");
        assert_eq!(settings.front_buttons, swapped());
        assert_eq!(settings.refresh_frequency, RefreshFrequency::default());
        assert!(!settings.disable_cache, "missing flag defaults off");
        assert_eq!(
            settings.font_size,
            ReadSize::default(),
            "missing size defaults"
        );
        assert!(!settings.text_antialias, "missing AA flag defaults off");
        assert_eq!(
            settings.inactivity_timeout,
            InactivityTimeout::Off,
            "missing timeout defaults off"
        );
        assert_eq!(settings.light_sleep_delay, LightSleepDelay::Immediate);
    }

    #[test]
    fn future_longer_payload_still_decodes_known_fields() {
        let roles = FrontButtonMap::default().roles();
        let mut blob: Vec<u8> = std::vec![b'F', b'R', VERSION, 12];
        blob.extend(roles.iter().map(|&r| r as u8));
        blob.push(RefreshFrequency::Every30 as u8);
        blob.push(1); // disable_cache = on
        blob.push(ReadSize::ExtraLarge.index()); // font size
        blob.push(ImageTones::BwAll as u8);
        blob.push(1); // text antialias = on
        blob.push(InactivityTimeout::Minutes15 as u8);
        blob.push(LightSleepDelay::Seconds5 as u8);
        blob.push(9); // a trailing field this firmware doesn't know
        blob.push(crc8(&blob));
        let settings = Settings::decode(&blob).expect("valid longer blob");
        assert_eq!(settings.refresh_frequency, RefreshFrequency::Every30);
        assert!(settings.disable_cache);
        assert_eq!(settings.font_size, ReadSize::ExtraLarge);
        assert_eq!(settings.image_tones, ImageTones::BwAll);
        assert!(settings.text_antialias);
        assert_eq!(settings.inactivity_timeout, InactivityTimeout::Minutes15);
        assert_eq!(settings.light_sleep_delay, LightSleepDelay::Seconds5);
    }

    #[test]
    fn map_new_rejects_non_permutations() {
        use Button::{Back, Confirm, Left, Right, Up};
        assert!(FrontButtonMap::new([Back, Confirm, Left, Right]).is_some());
        assert!(FrontButtonMap::new([Back, Back, Left, Right]).is_none());
        assert!(FrontButtonMap::new([Up, Confirm, Left, Right]).is_none());
    }

    #[test]
    fn map_matches_cpp_migration_table() {
        use Button::{Back, Confirm, Left, Right, Up};
        // LEFT_RIGHT_BACK_CONFIRM legacy layout migration:
        // logical Left <- physical BACK, logical Right <- physical CONFIRM,
        // logical Back <- physical LEFT, logical Confirm <- physical RIGHT.
        let map = swapped();
        assert_eq!(map.map(Back), Left);
        assert_eq!(map.map(Confirm), Right);
        assert_eq!(map.map(Left), Back);
        assert_eq!(map.map(Right), Confirm);
        // Side buttons never remap.
        assert_eq!(map.map(Up), Up);
        // The default map is the identity.
        for b in Button::ALL {
            assert_eq!(FrontButtonMap::default().map(b), b);
        }
    }

    #[test]
    fn position_of_inverts_the_map() {
        for map in [FrontButtonMap::default(), swapped()] {
            for role in FRONT_POSITIONS {
                assert_eq!(map.map(map.position_of(role)), role);
            }
        }
        assert_eq!(swapped().position_of(Button::Up), Button::Up);
    }

    fn non_default_settings() -> Settings {
        Settings {
            front_buttons: swapped(),
            refresh_frequency: RefreshFrequency::Every5,
            disable_cache: true,
            font_size: ReadSize::Small,
            image_tones: ImageTones::BwSmall,
            text_antialias: true,
            inactivity_timeout: InactivityTimeout::Minutes30,
            light_sleep_delay: LightSleepDelay::Seconds30,
            predecode_books: true,
        }
    }

    #[test]
    fn save_to_then_load_from_roundtrips_via_storage() {
        let mut storage = MemStorage::default();
        let settings = non_default_settings();
        settings.save_to(&mut storage).expect("save");
        assert!(storage.dirs.contains(FERRIS_DIR), "creates .ferris dir");
        assert_eq!(Settings::load_from(&mut storage), Some(settings));
    }

    #[test]
    fn load_from_empty_storage_is_none() {
        assert_eq!(Settings::load_from(&mut MemStorage::default()), None);
    }

    #[test]
    fn load_from_corrupt_file_is_none() {
        let mut storage = MemStorage::default();
        storage
            .write_file(SETTINGS_PATH, &[0xDE, 0xAD, 0xBE, 0xEF])
            .expect("write");
        assert_eq!(Settings::load_from(&mut storage), None);
    }

    #[test]
    fn cycle_wraps_both_directions() {
        let all = RefreshFrequency::ALL;
        assert_eq!(cycle(&all, all[4], Direction::Forward), all[0]);
        assert_eq!(cycle(&all, all[0], Direction::Backward), all[4]);
        assert_eq!(cycle(&all, all[1], Direction::Forward), all[2]);
    }
}
