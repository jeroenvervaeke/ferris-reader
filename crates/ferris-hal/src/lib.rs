//! Hardware abstraction layer for ferris-reader.
//!
//! Everything the application core knows about hardware lives here, as plain
//! types and traits. The firmware crate implements these against real
//! ESP32-C3 peripherals (via esp-hal + Embassy); the emulator implements them
//! in pure Rust on the host. `ferris-core` only ever sees this boundary,
//! which is what makes headless UI-flow testing possible.
//!
//! Mirrors the C++ CrossPoint HAL layering (`lib/hal/HalGPIO.h`,
//! `lib/hal/HalDisplay.h`, `lib/hal/HalStorage.h`) but as traits instead of
//! singletons.

#![no_std]

mod input;

pub use input::{ButtonSet, InputTracker, DEBOUNCE_MS, LONG_PRESS_MS};

/// The supported device models. Both are ESP32-C3 boards with the same
/// pinout; they differ in panel controller/geometry and peripherals (see
/// [`DeviceCapabilities`] and [`PanelGeometry`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceModel {
    /// Xteink X3: UC8253 792x528 panel, IMU (tilt page turn), BQ27220 fuel
    /// gauge, external RTC.
    X3,
    /// Xteink X4: SSD1677 800x480 panel, the baseline device.
    X4,
}

impl DeviceModel {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            DeviceModel::X3 => "Xteink X3",
            DeviceModel::X4 => "Xteink X4",
        }
    }

    /// Native panel geometry. Values from the freeink-sdk board profiles
    /// (`BoardConfig.h`: XTEINK_X3 = UC8253 792x528, XTEINK_X4 = SSD1677
    /// 800x480).
    #[must_use]
    pub const fn geometry(self) -> PanelGeometry {
        match self {
            DeviceModel::X3 => PanelGeometry {
                width: 792,
                height: 528,
            },
            DeviceModel::X4 => PanelGeometry {
                width: 800,
                height: 480,
            },
        }
    }

    /// Peripheral capabilities are facts about the model, derived here so a
    /// contradictory pairing (an X4 with an IMU) is unrepresentable and
    /// exactly one place changes when a device is added. Facts from the
    /// freeink-sdk `BoardConfig.h` XTEINK_X3/X4 profiles, cross-checked by
    /// the firmware's boot-time I2C probe.
    #[must_use]
    pub const fn caps(self) -> DeviceCapabilities {
        match self {
            DeviceModel::X3 => DeviceCapabilities {
                imu: true,
                fuel_gauge: true,
                rtc: true,
            },
            DeviceModel::X4 => DeviceCapabilities {
                imu: false,
                fuel_gauge: false,
                rtc: false,
            },
        }
    }
}

/// Native (landscape) panel dimensions in pixels. Width is always a multiple
/// of 8 on these panels, so rows pack evenly into bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelGeometry {
    pub width: u32,
    pub height: u32,
}

impl PanelGeometry {
    /// Bytes per packed 1bpp row.
    #[must_use]
    pub const fn stride(self) -> usize {
        (self.width as usize) / 8
    }

    /// Total packed 1bpp frame size (X4: 48,000 bytes; X3: 52,272 bytes).
    #[must_use]
    pub const fn frame_bytes(self) -> usize {
        self.stride() * self.height as usize
    }
}

/// Peripheral capabilities that differ between device models.
///
/// Derived from the C++ device fingerprint probe
/// (`crosspoint-reader/lib/hal/HalGPIO.cpp`, X3 probe scores bq/rtc/imu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceCapabilities {
    /// Accelerometer present (X3 tilt page-turn).
    pub imu: bool,
    /// BQ27220 battery fuel gauge (X3); X4 estimates from an ADC rail.
    pub fuel_gauge: bool,
    /// External RTC chip (X3).
    pub rtc: bool,
}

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
    /// [`DeviceCapabilities::imu`] is true.
    Tilt(TiltDirection),
}

/// E-ink refresh strategies, using the freeink-sdk waveform names
/// (`PanelDriver.h`: Full / Half / Fast).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    /// Full quality flash: slow (hundreds of ms), clears ghosting.
    Full,
    /// Scrub bank: drives every pixel to target regardless of the previous
    /// frame; the X3's wake transition and grayscale-revert path.
    Half,
    /// Fast differential update against the previous frame; accumulates
    /// ghosting.
    Fast,
}

/// The e-ink panel as seen by the application core.
///
/// The core owns the framebuffer (as on hardware: one buffer, single-buffer
/// mode) and hands the packed native-orientation bits to the panel to
/// display. Implementations: the UC8253 SPI driver in firmware (real awaits
/// for multi-second busy waits, real SPI errors), the frame recorder in the
/// emulator (resolves immediately, `Error = Infallible`).
/// A packed 1bpp frame (row-major, MSB-first, bit set = black ink) that
/// carries the geometry it was rendered for. Constructible only when the
/// byte length matches the geometry, so "frame of the wrong size for this
/// panel" is caught at construction, not deep inside a driver — the driver's
/// residual check shrinks to one geometry equality.
#[derive(Clone, Copy)]
pub struct PackedFrame<'a> {
    bits: &'a [u8],
    geometry: PanelGeometry,
}

impl<'a> PackedFrame<'a> {
    /// Returns `None` unless `bits.len() == geometry.frame_bytes()`.
    #[must_use]
    pub fn new(bits: &'a [u8], geometry: PanelGeometry) -> Option<Self> {
        (bits.len() == geometry.frame_bytes()).then_some(Self { bits, geometry })
    }

    #[must_use]
    pub fn bits(&self) -> &'a [u8] {
        self.bits
    }

    #[must_use]
    pub fn geometry(&self) -> PanelGeometry {
        self.geometry
    }
}

/// Errors reported by a [`Storage`] backend. Coarse on purpose: the UI can
/// only tell the user "no card" or "that failed", so finer distinctions
/// would be dead weight (backends log their own details).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    /// The medium is not there: no SD card inserted / mount failed / the
    /// emulator's root directory is missing.
    NotAvailable,
    /// The path does not exist.
    NotFound,
    /// Any other backend failure (transport error, filesystem corruption,
    /// out of space).
    Io,
}

/// One entry yielded by [`Storage::read_dir`]. The name borrows from the
/// backend's iteration state, so listing a directory allocates nothing in
/// the trait — the caller decides what to keep.
#[derive(Debug, Clone, Copy)]
pub struct DirEntry<'a> {
    /// Base name (no path, no trailing slash).
    pub name: &'a str,
    pub is_dir: bool,
}

/// The user-visible file store: the SD card on device, a host directory in
/// the emulator.
///
/// Paths are absolute, `/`-separated, rooted at the medium ("/" is the SD
/// root); no trailing slashes. This is where books live and where all
/// ferris state files (settings, recent books — the `.ferris/` layout,
/// mirroring CrossPoint's `.crosspoint/`) are kept, so user data survives
/// reflashing the firmware and travels with the card.
///
/// Sync on purpose, like the C++ firmware's FatFS calls: individual
/// operations are milliseconds-scale, and the input task keeps queueing
/// events while the app loop blocks. [`read_at`](Storage::read_at) is the
/// streaming (seek-and-read) primitive the reader engine pages books through.
pub trait Storage {
    /// Visit every entry of the directory at `path`, in backend order
    /// (callers sort). The callback borrows each name only for the duration
    /// of the call.
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError>;

    /// Read the file at `path` into `buf`, returning how many bytes were
    /// read. A file longer than `buf` is truncated to `buf.len()` — callers
    /// reading self-validating blobs size `buf` for their schema.
    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError>;

    /// Read up to `buf.len()` bytes from `path` starting at byte `offset`.
    /// Returns the number of bytes read; a value `< buf.len()` means the end
    /// of the file was reached (0 when `offset` is at or past the end). This
    /// is the streaming read the reader engine pages a book through without
    /// ever holding it whole in RAM.
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError>;

    /// The size of the file at `path`, in bytes. The EPUB engine needs this to
    /// locate a zip's end-of-central-directory record (anchored at the file's
    /// tail), which `read_at`'s clamp-to-EOF semantics hide — a streaming read
    /// alone can't find the size without walking the whole file.
    fn len(&mut self, path: &str) -> Result<u64, StorageError>;

    /// Create or replace the file at `path` with exactly `bytes`.
    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError>;

    /// Append `bytes` to the end of the file at `path`, creating it if absent.
    /// Lets the EPUB engine build its plain-text cache in bounded chunks so a
    /// whole decoded book never has to sit in RAM at once.
    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError>;

    /// Create the directory at `path`; succeeds if it already exists.
    /// (Parents must exist — nothing currently needs recursive creation.)
    fn create_dir(&mut self, path: &str) -> Result<(), StorageError>;

    /// True if a file or directory exists at `path`. Backends that cannot
    /// tell (no card) report false — callers treating "unknown" as "gone"
    /// is the right default for its one use, pruning recent-book entries.
    fn exists(&mut self, path: &str) -> bool;
}

/// Upper bound on the settings blob size, shared by shells (buffer sizing)
/// and the schema (encode capacity). Generous: the blob is currently well
/// under 16 bytes.
pub const SETTINGS_MAX_BYTES: usize = 64;

// Plain `async fn` (no Send bound on the returned future) is deliberate,
// matching embedded-hal-async: both implementors run on single-threaded
// executors (Embassy thread-mode on device, poll-once in the emulator), so
// demanding Send would only constrain drivers for no consumer.
#[allow(async_fn_in_trait)]
pub trait EinkPanel {
    /// Transport/controller error reported by [`EinkPanel::push_frame`].
    type Error;

    /// The panel's native geometry. Shells construct the framebuffer from
    /// this, so buffer and panel cannot disagree about dimensions.
    fn geometry(&self) -> PanelGeometry;

    /// Present a frame using the given refresh mode. The frame's geometry
    /// must match [`EinkPanel::geometry`]; implementations assert it.
    async fn push_frame(
        &mut self,
        frame: PackedFrame<'_>,
        mode: RefreshMode,
    ) -> Result<(), Self::Error>;
}
