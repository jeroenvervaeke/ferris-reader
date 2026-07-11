//! SD card storage: `ferris_hal::Storage` over embedded-sdmmc's FAT
//! volume, on the SPI bus shared with the display.
//!
//! Mirrors the role of CrossPoint's `HalStorage`/`SDCardManager` (SdFat
//! over the shared bus). Long file names are read via
//! `iterate_dir_lfn`; embedded-sdmmc addresses entries by their FAT short
//! name, so every path component is resolved by listing its parent and
//! matching the long name (exactly what the card stores) or the short
//! name (case-insensitively). Creating entries only works with 8.3-clean
//! names — fine for everything the firmware creates (`/ferris/…` state
//! files); books are only ever read.
//!
//! No card at boot (or a dead card later) surfaces as
//! [`StorageError::NotAvailable`] per operation; embedded-sdmmc re-tries
//! the card acquire on the next operation, but only at the bus's full
//! speed, so hot-inserting a card generally needs a reboot — the same
//! rule as the C++ firmware's boot-time-only `Storage.begin()`.

use core::fmt::Write as _;

use embedded_hal_bus::spi::RefCellDevice;
use embedded_sdmmc::{
    Directory, Error as SdError, LfnBuffer, Mode, SdCard, ShortFileName, TimeSource, Timestamp,
    VolumeIdx, VolumeManager,
};
use esp_hal::delay::Delay;
use esp_hal::gpio::Output;
use esp_hal::spi::master::Spi;
use esp_hal::Blocking;
use esp_println::println;
use ferris_hal::{DirEntry, Storage, StorageError};

type SpiDev<'d> = RefCellDevice<'d, Spi<'d, Blocking>, Output<'d>, Delay>;
type Card<'d> = SdCard<SpiDev<'d>, Delay>;
type Dir<'a, 'd> = Directory<'a, Card<'d>, FixedTime, 4, 4, 1>;

/// Bytes of stack backing the long-file-name decoder: 255 UTF-16 code
/// units re-encode to at most 3 bytes each in UTF-8.
const LFN_BUFFER_BYTES: usize = 768;

/// FAT timestamps for files we create, fixed until the RTC is wired up
/// (roadmap: device services phase).
pub struct FixedTime;

impl TimeSource for FixedTime {
    fn get_timestamp(&self) -> Timestamp {
        // Infallible: a constant, in-range calendar date.
        Timestamp::from_calendar(2026, 1, 1, 0, 0, 0).expect("valid fixed date")
    }
}

pub struct SdStorage<'d> {
    volume_mgr: VolumeManager<Card<'d>, FixedTime>,
}

impl<'d> SdStorage<'d> {
    /// Wrap an already-probed card (see `board.rs` for the low-speed
    /// acquire sequence).
    pub fn new(card: Card<'d>) -> Self {
        Self {
            volume_mgr: VolumeManager::new(card, FixedTime),
        }
    }

    /// Run `f` against the FAT root directory; every public operation is
    /// one such transaction (volume and directory handles close on drop,
    /// so the fixed handle pool can't leak).
    fn with_root<R>(
        &mut self,
        f: impl FnOnce(Dir<'_, 'd>) -> Result<R, StorageError>,
    ) -> Result<R, StorageError> {
        let volume = self.volume_mgr.open_volume(VolumeIdx(0)).map_err(map_err)?;
        let root = volume.open_root_dir().map_err(map_err)?;
        f(root)
    }
}

impl Storage for SdStorage<'_> {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        self.with_root(|root| {
            let dir = walk(root, path)?;
            let mut lfn_bytes = [0u8; LFN_BUFFER_BYTES];
            let mut lfn = LfnBuffer::new(&mut lfn_bytes);
            dir.iterate_dir_lfn(&mut lfn, |entry, long_name| {
                if entry.attributes.is_volume() {
                    return;
                }
                let short;
                let name: &str = match long_name {
                    Some(long) => long,
                    None => {
                        short = render_short(&entry.name);
                        &short
                    }
                };
                // FAT subdirectories contain themselves and their parent;
                // neither is a listable entry.
                if name == "." || name == ".." {
                    return;
                }
                visit(DirEntry {
                    name,
                    is_dir: entry.attributes.is_directory(),
                });
            })
            .map_err(map_err)
        })
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            let short = resolve(&dir, name)?.ok_or(StorageError::NotFound)?;
            let file = dir
                .open_file_in_dir(&short, Mode::ReadOnly)
                .map_err(map_err)?;
            let mut filled = 0;
            while filled < buf.len() {
                let n = file.read(&mut buf[filled..]).map_err(map_err)?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            Ok(filled)
        })
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            let short = resolve(&dir, name)?.ok_or(StorageError::NotFound)?;
            let file = dir
                .open_file_in_dir(&short, Mode::ReadOnly)
                .map_err(map_err)?;
            // Clamp in u64 *before* narrowing: a stale/garbled saved position
            // past the file end — including a >4 GiB value from a torn
            // progress write — seeks to EOF and reads 0, which the reader
            // self-heals. Narrowing first would instead error and strand the
            // book (the reader can't self-heal a read error). FAT32 files are
            // <4 GiB, so the clamped value always fits a u32.
            let want = offset.min(u64::from(file.length())) as u32;
            file.seek_from_start(want).map_err(map_err)?;
            let mut filled = 0;
            while filled < buf.len() {
                let n = file.read(&mut buf[filled..]).map_err(map_err)?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            Ok(filled)
        })
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            // Re-use the on-disk short name when the file exists (so the
            // write can't create a duplicate under different 8.3 aliasing);
            // otherwise create it — which requires an 8.3-clean name, true
            // of every file the firmware creates.
            let file = match resolve(&dir, name)? {
                Some(short) => dir.open_file_in_dir(&short, Mode::ReadWriteTruncate),
                None => dir.open_file_in_dir(name, Mode::ReadWriteCreateOrTruncate),
            }
            .map_err(map_err)?;
            file.write(bytes).map_err(map_err)?;
            // Explicit close so a failed directory-entry/FAT flush is an
            // error, not a silently dropped write.
            file.close().map_err(map_err)
        })
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            if resolve(&dir, name)?.is_some() {
                return Ok(()); // exists — the trait contract's success case
            }
            dir.make_dir_in_dir(name).map_err(map_err)
        })
    }

    fn exists(&mut self, path: &str) -> bool {
        self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            resolve(&dir, name)
        })
        .ok()
        .flatten()
        .is_some()
    }
}

/// Walk from the root to the directory at `path` (`"/"` = the root
/// itself). Uses `change_dir` so at most one directory handle is held.
fn walk<'a, 'd>(root: Dir<'a, 'd>, path: &str) -> Result<Dir<'a, 'd>, StorageError> {
    let mut dir = root;
    for component in path.split('/').filter(|c| !c.is_empty()) {
        let short = resolve(&dir, component)?.ok_or(StorageError::NotFound)?;
        dir.change_dir(&short).map_err(map_err)?;
    }
    Ok(dir)
}

/// Walk to the parent of `path`, returning the parent directory handle and
/// the final component.
fn walk_to_parent<'a, 'd, 'p>(
    root: Dir<'a, 'd>,
    path: &'p str,
) -> Result<(Dir<'a, 'd>, &'p str), StorageError> {
    let (parent, name) = path.rsplit_once('/').ok_or(StorageError::NotFound)?;
    if name.is_empty() {
        return Err(StorageError::NotFound);
    }
    Ok((walk(root, parent)?, name))
}

/// Find the on-disk short name for `name` in `dir`: the long name matches
/// case-insensitively (FAT long names are case-preserving but
/// case-insensitive), or the short name does (FAT short names are stored
/// uppercase).
fn resolve(dir: &Dir<'_, '_>, name: &str) -> Result<Option<ShortFileName>, StorageError> {
    let mut found = None;
    let mut lfn_bytes = [0u8; LFN_BUFFER_BYTES];
    let mut lfn = LfnBuffer::new(&mut lfn_bytes);
    dir.iterate_dir_lfn(&mut lfn, |entry, long_name| {
        if found.is_some() || entry.attributes.is_volume() {
            return;
        }
        let long_matches = long_name.is_some_and(|l| l.eq_ignore_ascii_case(name));
        if long_matches || short_name_matches(&entry.name, name) {
            found = Some(entry.name.clone());
        }
    })
    .map_err(map_err)?;
    Ok(found)
}

fn short_name_matches(short: &ShortFileName, name: &str) -> bool {
    render_short(short).eq_ignore_ascii_case(name)
}

/// Longest a FAT short name ("NAME.EXT") can be as UTF-8. `ShortFileName`'s
/// `Display` renders each of its 11 name bytes as an ISO-8859-1 codepoint
/// (`byte as char`); bytes >= 0x80 land in U+0080..=U+00FF, each a 2-byte
/// UTF-8 sequence — so an all-extended-ASCII name is 8*2 + 1 (the dot) +
/// 3*2 = 23 bytes, not 12. Sizing to 12 (the char count) panicked on
/// accented filenames.
const SHORT_NAME_MAX_BYTES: usize = 23;

/// Render a FAT short name to UTF-8. The buffer is sized for the worst
/// case above, so the write never overflows; even if that analysis were
/// wrong, a dropped write degrades to a truncated name (a missed match or
/// display glitch), never a panic on the device.
fn render_short(short: &ShortFileName) -> heapless::String<SHORT_NAME_MAX_BYTES> {
    let mut rendered = heapless::String::new();
    let _ = write!(rendered, "{short}");
    rendered
}

fn map_err<E: core::fmt::Debug>(e: SdError<E>) -> StorageError {
    match e {
        // Transport-level failure: overwhelmingly "no card in the slot".
        SdError::DeviceError(inner) => {
            println!("[SD] device error: {inner:?}");
            StorageError::NotAvailable
        }
        SdError::NoSuchVolume | SdError::FormatError(_) => StorageError::NotAvailable,
        SdError::NotFound => StorageError::NotFound,
        other => {
            println!("[SD] error: {other:?}");
            StorageError::Io
        }
    }
}
