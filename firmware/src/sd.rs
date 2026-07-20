//! SD card storage: `ferris_hal::Storage` over embedded-sdmmc's FAT
//! volume, on the SPI bus shared with the display.
//!
//! Long file names are read via `iterate_dir_lfn`; embedded-sdmmc addresses
//! entries by their FAT short
//! name, so every path component is resolved by listing its parent and
//! matching the long name (exactly what the card stores) or the short
//! name (case-insensitively). Creating entries only works with 8.3-clean
//! names — fine for everything the firmware creates (`/ferris/…` state
//! files); books are only ever read.
//!
//! No card at boot (or a dead card later) surfaces as
//! [`StorageError::NotAvailable`] per operation; embedded-sdmmc re-tries
//! the card acquire on the next operation, but only at the bus's full
//! speed, so hot-inserting a card generally needs a reboot.

use core::fmt::Write as _;
use core::sync::atomic::Ordering::Relaxed;

use embedded_hal_bus::spi::RefCellDevice;
use embedded_sdmmc::{
    Directory, Error as SdError, LfnBuffer, Mode, RawFile, RawVolume, SdCard, ShortFileName,
    TimeSource, Timestamp, VolumeIdx, VolumeManager,
};
use esp_hal::delay::Delay;
use esp_hal::gpio::Output;
use esp_hal::spi::master::Spi;
use esp_hal::Blocking;
use esp_println::println;
use ferris_hal::{DirEntry, Storage, StorageError};
use portable_atomic::AtomicU32;

type SpiDev<'d> = RefCellDevice<'d, Spi<'d, Blocking>, Output<'d>, Delay>;
type Card<'d> = SdCard<SpiDev<'d>, Delay>;
type Dir<'a, 'd> = Directory<'a, Card<'d>, FixedTime, 4, 4, 1>;

/// Bytes of stack backing the long-file-name decoder: 255 UTF-16 code
/// units re-encode to at most 3 bytes each in UTF-8.
const LFN_BUFFER_BYTES: usize = 768;

/// Cumulative SD accounting since the last [`take_stats`] call: how much of
/// a main-loop action was spent inside the blocking SD driver, split into
/// data reads / data writes / metadata (path walks, length, existence). The
/// runner resets this per action and folds it into the `[DBG] perf` line, so
/// a decode slice's wall time is attributable to I/O vs CPU on real hardware
/// (the evidence #41's overlap proposal was re-scoped against: CPU is ~9% of
/// a long decode slice, so I/O/CPU overlap has no headroom — per-op FAT
/// walks and the card's write-program latency are where the time goes).
struct SdStats {
    read_us: AtomicU32,
    read_bytes: AtomicU32,
    write_us: AtomicU32,
    write_bytes: AtomicU32,
    meta_us: AtomicU32,
}

static STATS: SdStats = SdStats {
    read_us: AtomicU32::new(0),
    read_bytes: AtomicU32::new(0),
    write_us: AtomicU32::new(0),
    write_bytes: AtomicU32::new(0),
    meta_us: AtomicU32::new(0),
};

/// Snapshot-and-reset the SD accounting:
/// `(read_us, read_bytes, write_us, write_bytes, meta_us)`.
pub fn take_stats() -> (u32, u32, u32, u32, u32) {
    (
        STATS.read_us.swap(0, Relaxed),
        STATS.read_bytes.swap(0, Relaxed),
        STATS.write_us.swap(0, Relaxed),
        STATS.write_bytes.swap(0, Relaxed),
        STATS.meta_us.swap(0, Relaxed),
    )
}

/// Add the wall time since `start` to `bucket`.
fn account(bucket: &AtomicU32, start: embassy_time::Instant) {
    let us = u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX);
    bucket.fetch_add(us, Relaxed);
}

/// FAT timestamps for files we create, fixed until the RTC is wired up
/// (roadmap: device services phase).
pub struct FixedTime;

impl TimeSource for FixedTime {
    fn get_timestamp(&self) -> Timestamp {
        // Infallible: a constant, in-range calendar date.
        Timestamp::from_calendar(2026, 1, 1, 0, 0, 0).expect("valid fixed date")
    }
}

/// Longest book path we keep a sticky read handle for. Real library paths
/// (`/[Author]/Title.epub`) are well under this; a longer one just reads
/// without the sticky optimisation.
const MAX_STICKY_PATH: usize = 256;

/// A file kept open across [`Storage::read_at`] calls so consecutive reads of
/// the same book reuse its position instead of re-walking the FAT from the
/// start each call. See [`SdStorage::read_at`] for why this is load-bearing.
struct ReadHandle {
    path: heapless::String<MAX_STICKY_PATH>,
    file: RawFile,
}

/// How many read handles stay sticky at once. The cache build interleaves two
/// read streams every step — the multi-megabyte book archive and a cache file
/// (a paged section, a reused image) — and a single slot forced a reopen on
/// every switch. A reopen is not just an open: reaching a deep offset again
/// walks the FAT cluster chain from the file's start, which on a 100+ MB
/// archive costs *seconds* per switch. Two slots keep both streams warm.
const MAX_STICKY_READS: usize = 2;

pub struct SdStorage<'d> {
    volume_mgr: VolumeManager<Card<'d>, FixedTime>,
    /// The card's FAT volume, opened once and kept open (a fresh volume per
    /// operation would forbid holding a read handle across a write, since the
    /// manager allows only one volume at a time).
    volume: Option<RawVolume>,
    /// The sticky read handles, most recently used first.
    reads: heapless::Vec<ReadHandle, MAX_STICKY_READS>,
    /// Path and length of the last one-shot [`Storage::read_file`] target.
    /// The image reuse probe (`stored_dims`) reads a `.fim`'s 6-byte header
    /// and immediately `len`s the same path — without this, each probe pays
    /// *two* full FAT directory walks (~48ms on hardware, once per unique
    /// image per session: the dominant recurring cost of an image-heavy
    /// cold build, measured at ~2s of a ~17s decode). The one-shot open
    /// already knows the length; remember it and serve `len` from it.
    last_stat: Option<(heapless::String<MAX_STICKY_PATH>, u64)>,
}

impl<'d> SdStorage<'d> {
    /// Wrap an already-probed card (see `board.rs` for the low-speed
    /// acquire sequence).
    pub fn new(card: Card<'d>) -> Self {
        Self {
            volume_mgr: VolumeManager::new(card, FixedTime),
            volume: None,
            reads: heapless::Vec::new(),
            last_stat: None,
        }
    }

    /// Forget the remembered length for `path`, if that is the one held —
    /// any write to the path makes it stale.
    fn forget_stat(&mut self, path: &str) {
        if self
            .last_stat
            .as_ref()
            .is_some_and(|(known, _)| known.as_str() == path)
        {
            self.last_stat = None;
        }
    }

    /// Run `f` against the FAT root directory. The root handle closes on drop;
    /// the volume is the shared persistent one. A device error (card gone)
    /// drops the cached volume/read so the next call re-acquires the card.
    fn with_root<R>(
        &mut self,
        f: impl FnOnce(Dir<'_, 'd>) -> Result<R, StorageError>,
    ) -> Result<R, StorageError> {
        let result = self.with_root_inner(f);
        if matches!(result, Err(StorageError::NotAvailable)) {
            self.invalidate();
        }
        result
    }

    fn with_root_inner<R>(
        &mut self,
        f: impl FnOnce(Dir<'_, 'd>) -> Result<R, StorageError>,
    ) -> Result<R, StorageError> {
        let volume = self.ensure_volume()?;
        let root = self.volume_mgr.open_root_dir(volume).map_err(map_err)?;
        f(root.to_directory(&self.volume_mgr))
    }

    /// The persistent FAT volume, opened on first use.
    fn ensure_volume(&mut self) -> Result<RawVolume, StorageError> {
        if let Some(volume) = self.volume {
            return Ok(volume);
        }
        let volume = self
            .volume_mgr
            .open_raw_volume(VolumeIdx(0))
            .map_err(map_err)?;
        self.volume = Some(volume);
        Ok(volume)
    }

    /// Close every sticky read handle; the next read reopens. Required before
    /// any operation that mutates *directory structure* (create_dir), and on
    /// device errors.
    fn close_reads(&mut self) {
        while let Some(handle) = self.reads.pop() {
            let _ = self.volume_mgr.close_file(handle.file);
        }
    }

    /// Close the sticky read handle of `path` alone, if one is held. A write
    /// to a file invalidates only *that file's* cached cluster chain and
    /// length — other files' chains are untouched by the FAT allocation — so
    /// writes drop just the matching handle and the expensive archive handle
    /// survives every cache-file append (see [`MAX_STICKY_READS`]).
    fn close_read_of(&mut self, path: &str) {
        if let Some(index) = self.reads.iter().position(|h| h.path.as_str() == path) {
            let handle = self.reads.remove(index);
            let _ = self.volume_mgr.close_file(handle.file);
        }
    }

    fn write_file_inner(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.forget_stat(path);
        // Drop this file's sticky read handle first: the write rewrites its
        // cluster chain and length, which would leave that handle's cached
        // chain stale and make later reads return wrong bytes. Handles on
        // *other* files stay warm — the FAT allocation for this write never
        // touches their chains — which is what keeps the book archive's
        // expensive deep-offset handle alive across cache writes.
        self.close_read_of(path);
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

    fn append_file_inner(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.forget_stat(path);
        // Drop only this file's sticky read handle (see `write_file`).
        self.close_read_of(path);
        self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            // Append to an existing file, or create it 8.3-clean (as with
            // write_file, only names the firmware itself picks reach here —
            // the cache uses 8-hex-char stems).
            let file = match resolve(&dir, name)? {
                Some(short) => dir.open_file_in_dir(&short, Mode::ReadWriteAppend),
                None => dir.open_file_in_dir(name, Mode::ReadWriteCreateOrAppend),
            }
            .map_err(map_err)?;
            file.write(bytes).map_err(map_err)?;
            file.close().map_err(map_err)
        })
    }

    /// Drop all cached handles after a card error, so the next operation
    /// re-acquires from scratch (matching the old per-operation behaviour).
    fn invalidate(&mut self) {
        self.close_reads();
        self.last_stat = None;
        if let Some(volume) = self.volume.take() {
            let _ = self.volume_mgr.close_volume(volume);
        }
    }

    /// The body of [`Storage::read_at`], via the sticky handle. Kept separate so
    /// the trait method can invalidate the caches on a device error.
    fn read_at_inner(
        &mut self,
        path: &str,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, StorageError> {
        let volume = self.ensure_volume()?;
        // A path too long to cache falls back to a one-shot open (never a real
        // library path).
        let Ok(key) = heapless::String::<MAX_STICKY_PATH>::try_from(path) else {
            return self.with_root(|root| read_at_in_dir(root, path, offset, buf));
        };
        // Reuse a warm handle, promoting it to most-recent; otherwise evict
        // the least-recent slot and open fresh.
        match self.reads.iter().position(|h| h.path == key) {
            Some(0) => {}
            Some(index) => {
                let handle = self.reads.remove(index);
                // Capacity was just freed by the remove, so this cannot fail.
                let _ = self.reads.insert(0, handle);
            }
            None => {
                if self.reads.is_full() {
                    if let Some(oldest) = self.reads.pop() {
                        let _ = self.volume_mgr.close_file(oldest.file);
                    }
                }
                let file = open_read_file(&self.volume_mgr, volume, path)?;
                // A slot was freed above (or was already free), so this
                // cannot fail; the guard keeps it panic-free regardless.
                let _ = self.reads.insert(0, ReadHandle { path: key, file });
            }
        }
        let Some(handle) = self.reads.first() else {
            return Err(StorageError::NotFound);
        };
        let file = handle.file;

        // Clamp in u64 *before* narrowing: a stale/garbled saved position past
        // the file end — including a >4 GiB value from a torn progress write —
        // seeks to EOF and reads 0, which the reader self-heals. Narrowing
        // first would instead error and strand the book. FAT32 files are
        // <4 GiB, so the clamped value always fits a u32.
        let len = self.volume_mgr.file_length(file).map_err(map_err)?;
        let want = offset.min(u64::from(len)) as u32;
        self.volume_mgr
            .file_seek_from_start(file, want)
            .map_err(map_err)?;
        let mut filled = 0;
        while filled < buf.len() {
            let n = self
                .volume_mgr
                .read(file, &mut buf[filled..])
                .map_err(map_err)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        Ok(filled)
    }

    fn read_dir_inner(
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

    fn len_inner(&mut self, path: &str) -> Result<u64, StorageError> {
        // A sticky read handle may hold this very file open, and
        // embedded-sdmmc refuses to open a file twice — a fresh open here would
        // error, which callers' `unwrap_or(0)` fallbacks then turned into a
        // phantom zero-length section (corrupting `SectionedDocument`'s offset
        // table and the page-map's cache-length stamp). Serve the length from
        // the already-open handle instead; nothing appends to a stickily-read
        // file without closing that handle first (see `write_file`).
        if let Some(handle) = self.reads.iter().find(|h| h.path.as_str() == path) {
            return self
                .volume_mgr
                .file_length(handle.file)
                .map(u64::from)
                .map_err(map_err);
        }
        // The probe pair: `read_file` just opened this path and saw its
        // length — no second walk (see `last_stat`).
        if let Some((known, length)) = &self.last_stat {
            if known.as_str() == path {
                return Ok(*length);
            }
        }
        self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            let short = resolve(&dir, name)?.ok_or(StorageError::NotFound)?;
            let file = dir
                .open_file_in_dir(&short, Mode::ReadOnly)
                .map_err(map_err)?;
            Ok(u64::from(file.length()))
        })
    }

    /// The body of [`Storage::read_file`]. A path a sticky read handle
    /// already holds open is served through that handle — embedded-sdmmc
    /// refuses double opens, and closing the handle instead (the old
    /// behaviour) forfeited its warm FAT position. Otherwise a one-shot
    /// open, deliberately **not** inserted into the sticky table:
    /// `stored_dims` probes a different `.fim` per image reference, and
    /// inserting each would churn the archive/section handles out (the
    /// contract documented at that call site). The open's observed length is
    /// remembered for the `len` call that follows a probe (see `last_stat`).
    fn read_file_inner(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        if self.reads.iter().any(|h| h.path.as_str() == path) {
            return self.read_at_inner(path, 0, buf);
        }
        let result = self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            let short = resolve(&dir, name)?.ok_or(StorageError::NotFound)?;
            let file = dir
                .open_file_in_dir(&short, Mode::ReadOnly)
                .map_err(map_err)?;
            let length = u64::from(file.length());
            let mut filled = 0;
            while filled < buf.len() {
                let n = file.read(&mut buf[filled..]).map_err(map_err)?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            Ok((filled, length))
        });
        if let Ok((_, length)) = result {
            if let Ok(key) = heapless::String::<MAX_STICKY_PATH>::try_from(path) {
                self.last_stat = Some((key, length));
            }
        }
        result.map(|(filled, _)| filled)
    }
}

impl Storage for SdStorage<'_> {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let __start = embassy_time::Instant::now();
        let __result = self.read_dir_inner(path, visit);
        account(&STATS.meta_us, __start);
        __result
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let start = embassy_time::Instant::now();
        let result = self.read_file_inner(path, buf);
        account(&STATS.read_us, start);
        if let Ok(n) = result {
            STATS
                .read_bytes
                .fetch_add(u32::try_from(n).unwrap_or(u32::MAX), Relaxed);
        }
        if matches!(result, Err(StorageError::NotAvailable)) {
            self.invalidate();
        }
        result
    }

    /// Streaming read, keyed to a **sticky** open file handle.
    ///
    /// embedded-sdmmc resolves an offset to a disk block by walking the FAT
    /// cluster chain from the file's current position, and a freshly-opened
    /// handle starts at cluster zero — so opening the file anew on every call
    /// (the old behaviour) makes each read O(offset): reaching a chapter late
    /// in an 11 MB image-heavy EPUB re-walks thousands of FAT entries *per
    /// 8 KB chunk*, turning one book's decode into minutes. Holding the handle
    /// open lets consecutive forward reads advance the cached cluster in O(1),
    /// and it survives the interleaved cache-file writes during a decode
    /// because the volume is persistent (see the struct fields). Opening a
    /// different book transparently swaps the handle.
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let start = embassy_time::Instant::now();
        let result = self.read_at_inner(path, offset, buf);
        account(&STATS.read_us, start);
        if let Ok(n) = result {
            STATS
                .read_bytes
                .fetch_add(u32::try_from(n).unwrap_or(u32::MAX), Relaxed);
        }
        let ms = start.elapsed().as_millis();
        if ms > 150 {
            println!("[DBG] perf sd read_at({offset}) {ms}ms {path}");
        }
        if matches!(result, Err(StorageError::NotAvailable)) {
            self.invalidate();
        }
        result
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        let __start = embassy_time::Instant::now();
        let __result = self.len_inner(path);
        account(&STATS.meta_us, __start);
        __result
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let __start = embassy_time::Instant::now();
        let __result = self.write_file_inner(path, bytes);
        account(&STATS.write_us, __start);
        if __result.is_ok() {
            STATS
                .write_bytes
                .fetch_add(u32::try_from(bytes.len()).unwrap_or(u32::MAX), Relaxed);
        }
        let __ms = __start.elapsed().as_millis();
        if __ms > 150 {
            println!("[DBG] perf sd write_file({}) {__ms}ms {path}", bytes.len());
        }
        __result
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let __start = embassy_time::Instant::now();
        let __result = self.append_file_inner(path, bytes);
        account(&STATS.write_us, __start);
        if __result.is_ok() {
            STATS
                .write_bytes
                .fetch_add(u32::try_from(bytes.len()).unwrap_or(u32::MAX), Relaxed);
        }
        let __ms = __start.elapsed().as_millis();
        if __ms > 150 {
            println!("[DBG] perf sd append_file({}) {__ms}ms {path}", bytes.len());
        }
        __result
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let __start = embassy_time::Instant::now();
        // Directory mutation: drop every sticky handle — a new directory can
        // relocate/extend directory clusters in ways an open handle's cached
        // walk state must not survive.
        self.close_reads();
        let __result = self.with_root(|root| {
            let (dir, name) = walk_to_parent(root, path)?;
            if resolve(&dir, name)?.is_some() {
                return Ok(()); // exists — the trait contract's success case
            }
            dir.make_dir_in_dir(name).map_err(map_err)
        });
        account(&STATS.meta_us, __start);
        __result
    }

    fn exists(&mut self, path: &str) -> bool {
        let __start = embassy_time::Instant::now();
        let __result = self
            .with_root(|root| {
                let (dir, name) = walk_to_parent(root, path)?;
                resolve(&dir, name)
            })
            .ok()
            .flatten()
            .is_some();
        account(&STATS.meta_us, __start);
        __result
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

/// Open `path` read-only and return a raw file handle that *stays open* (the
/// directory handles used to reach it close as this returns; the file does
/// not). The caller keeps the handle so later reads reuse its FAT position —
/// see [`SdStorage::read_at`].
fn open_read_file<'d>(
    mgr: &VolumeManager<Card<'d>, FixedTime>,
    volume: RawVolume,
    path: &str,
) -> Result<RawFile, StorageError> {
    let root = mgr.open_root_dir(volume).map_err(map_err)?;
    let (dir, name) = walk_to_parent(root.to_directory(mgr), path)?;
    let short = resolve(&dir, name)?.ok_or(StorageError::NotFound)?;
    let file = dir
        .open_file_in_dir(&short, Mode::ReadOnly)
        .map_err(map_err)?;
    Ok(file.to_raw_file())
}

/// One-shot streaming read, used only for paths too long to keep a sticky
/// handle for (never a real library path). Same clamp-then-read as the sticky
/// path, but opens and closes the file within the call.
fn read_at_in_dir(
    root: Dir<'_, '_>,
    path: &str,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, StorageError> {
    let (dir, name) = walk_to_parent(root, path)?;
    let short = resolve(&dir, name)?.ok_or(StorageError::NotFound)?;
    let file = dir
        .open_file_in_dir(&short, Mode::ReadOnly)
        .map_err(map_err)?;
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
    // Every SD failure funnels through here: log it, because the layers
    // above collapse errors to three coarse variants and the background
    // decode's death used to be completely silent and undiagnosable.
    println!("[SD] error: {e:?}");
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
