//! Async SD storage over embedded-fatfs and the Sans-I/O `ferris-sdspi` core.
//!
//! The firmware shell executes the core's actions through an
//! embassy-embedded-hal `SpiDeviceWithConfig` (the display shares the same
//! bus behind an embassy mutex — see `board.rs`). `BatchStream` gives it a
//! 512-byte sector cache and batches contiguous full-sector spans into
//! multi-block CMD18/CMD25 transfers (#60), `StreamSlice` windows the FAT
//! partition out of the MBR, and `embedded-fatfs` (async rust-fatfs) is the
//! filesystem. Every transfer is awaited: while the SD card streams a sector
//! over DMA the executor runs other tasks instead of spinning the CPU on the
//! FIFO.
//!
//! **Phase 1 shim**: `ferris_core` still calls the *sync* [`Storage`] trait,
//! so each op is driven to completion here with `block_on` — same blocking
//! behaviour as the old embedded-sdmmc driver (parity), but the stack below
//! is fully async, ready for the core's async boundary (phase 2) and the
//! decode task (phase 3) to consume without blocking the UI loop.
//!
//! Differences from the old driver worth knowing:
//! - Path lookup is embedded-fatfs's own (case-insensitive, LFN-aware,
//!   multi-component paths) — no hand-rolled short-name resolution.
//! - A missing card at boot degrades to a card-less [`SdFs`]: every op reports
//!   `NotAvailable` (same UI outcome as before). There is no per-op
//!   re-acquire — hot-inserting a card needs a reboot, as it effectively
//!   always did.
//! - Sticky read handles keep the archive/section cluster walks O(1) per
//!   sequential read, same design as before; embedded-fatfs tolerates
//!   multiple read handles on one file, so the old double-open hazard class
//!   is gone, but the single-writer discipline (close a path's read handle
//!   before writing it) is kept.

use aligned::A1;
use block_device_adapters::StreamSlice;
use embassy_embedded_hal::shared_bus::asynch::spi::SpiDeviceWithConfig;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embedded_fatfs::{
    Error as FatError, File, FileContext, FileResume, FileSystem, FsOptions, LossyOemCpConverter,
    NullTimeProvider,
};
use embedded_io_async::{Read as _, Seek as _, SeekFrom, Write as _};
use esp_hal::gpio::Output;
use esp_hal::spi::master::Config;
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_hal::Async;
use esp_println::println;
use ferris_blockstream::BatchStream;
use ferris_hal::{DirEntry, Storage, StorageError};
use static_cell::StaticCell;

use crate::sdcard::SdCard;
use crate::sdstats::{account, account_bytes, STATS};

/// The shared SPI bus: display bursts lock it raw, the SD card goes through
/// a [`SpiDeviceWithConfig`] on it.
pub type SharedSpiBus = Mutex<NoopRawMutex, esp_hal::spi::master::SpiDmaBus<'static, Async>>;

type SdDev = SpiDeviceWithConfig<
    'static,
    NoopRawMutex,
    esp_hal::spi::master::SpiDmaBus<'static, Async>,
    Output<'static>,
>;
type Card = SdCard<SdDev, A1>;
type Disk = StreamSlice<BatchStream<Card, 512>>;
type Fs = FileSystem<Disk, NullTimeProvider, LossyOemCpConverter>;
type FsFile = File<'static, Disk, NullTimeProvider, LossyOemCpConverter>;
type FsEntry = FileResume<'static, Disk, NullTimeProvider, LossyOemCpConverter>;
type IoError = <Disk as embedded_io_async::ErrorType>::Error;

/// SD cards must be acquired below 400kHz (SD physical spec); after init the
/// card runs at the SPI-mode ceiling.
const SD_INIT_KHZ: u32 = 400;
/// X3 high-speed clock after CMD6 negotiation.
const SD_MHZ: u32 = 40;
/// ESP32-C3 SPI2 MISO delay: one APB-clock step moves sampling away from the
/// GPIO-matrix-delayed transition at 40 MHz. Keep these explicit: board trace
/// timing, not the SD protocol, determines the working point.
const SD_MISO_DELAY_MODE: u8 = 1;
const SD_MISO_DELAY_NUM: u8 = 0;

/// Longest path we keep a sticky read handle for (same bound as
/// the old driver; a longer path just skips the optimisation).
const MAX_STICKY_PATH: usize = 256;

/// Read-only resume tokens cover state and cache paths without paying the RAM
/// for arbitrary user paths. Longer paths still use the normal FAT lookup.
const MAX_RESUME_PATH: usize = 64;
const MAX_READ_RESUMES: usize = 8;

/// Cache paths are short (`/ferris/cache/<key>/...`); longer generic storage
/// paths use the old open-and-seek append without growing decode futures.
const MAX_APPEND_PATH: usize = 64;

/// How many read handles stay sticky at once: the decode's two hot streams —
/// the multi-megabyte book archive and the frontier cache file. A miss
/// re-walks the directory path and, at a deep offset, the FAT cluster chain
/// from the file's start.
const MAX_STICKY_READS: usize = 2;

/// A file kept open across [`Storage::read_at`] calls so consecutive reads
/// reuse its cluster position instead of re-walking from the start.
struct ReadHandle {
    path: heapless::String<MAX_STICKY_PATH>,
    file: FsFile,
    /// File length, cached at open. Stable for the handle's life — every
    /// writer (`write_file`/`append_file`/`remove_file`) drops the handle
    /// first (`close_read_of`), so nothing changes the size underneath it.
    /// Lets [`len`](Storage::len) answer without a seek and lets a read clamp
    /// a past-EOF offset without one.
    size: u64,
    /// Where `file`'s cursor currently sits. A `read_at` whose `offset`
    /// matches this reuses the cursor and reads straight on — no seek, so a
    /// forward stream (a whole-file `get`) never re-walks the cluster chain
    /// (O(n) instead of O(n²)).
    pos: u64,
}

/// Allocation-free FAT entry metadata for reopening a read-only file at
/// offset zero without walking every path component again.
struct ReadResume {
    path: heapless::String<MAX_RESUME_PATH>,
    entry: FsEntry,
    size: u64,
}

type ReadResumes = heapless::Vec<ReadResume, MAX_READ_RESUMES>;

/// A closed file ready for the next append. Unlike [`ReadHandle`], this keeps
/// no [`File`] open. Drop it before mutating any other path: its cached FAT
/// directory entry can be invalidated by that mutation.
struct AppendContext {
    path: heapless::String<MAX_APPEND_PATH>,
    entry: FsEntry,
    context: FileContext,
}

/// The async-backed storage the shell hands to `ferris_core`. `ready` is
/// `None` when no card was present at boot: every operation then reports
/// `NotAvailable` (same UI outcome as the old driver).
pub struct SdFs {
    ready: Option<Ready>,
}

pub struct Ready {
    fs: &'static Fs,
    /// Sticky read handles, most recently used first.
    reads: heapless::Vec<ReadHandle, MAX_STICKY_READS>,
    /// Closed read-only entries, most recently used first.
    resumes: &'static mut ReadResumes,
    /// The most recently written file, closed at all times between calls.
    append: Option<AppendContext>,
}

/// The one [`Fs`] this firmware ever mounts, made `'static` so sticky
/// [`File`] handles (which borrow the filesystem) can live in [`SdFs`].
static FS: StaticCell<Fs> = StaticCell::new();
/// Kept out of the SD-init future: its task stack has no room for eight FAT
/// entry tokens, while fixed BSS costs no heap and cannot fragment.
static READ_RESUMES: StaticCell<ReadResumes> = StaticCell::new();

impl SdFs {
    /// Bring up the card and mount its first FAT partition (or the whole
    /// device when the card is partitionless). `bus` must currently be
    /// configured at any rate — this takes it to 400kHz for the acquire and
    /// leaves the SD device applying its own full-speed config per
    /// transaction. A missing/broken card yields a card-less [`SdFs`].
    pub async fn init(bus: &'static SharedSpiBus, mut cs: Output<'static>) -> SdFs {
        // The 74-clock preamble + card init must run below 400kHz. Do the
        // preamble on the raw locked bus (sd_init drives CS itself), then
        // hand CS to the SpiDevice and run the command-level init through a
        // 400kHz per-device config.
        {
            let mut spi = bus.lock().await;
            if let Err(e) = embassy_embedded_hal::SetConfig::set_config(
                &mut *spi,
                &Config::default()
                    .with_frequency(Rate::from_khz(SD_INIT_KHZ))
                    .with_mode(Mode::_0),
            ) {
                println!("[SD] init bus config failed: {e:?}");
                return SdFs { ready: None };
            }
            let mut ok = false;
            for _ in 0..3 {
                cs.set_high();
                match embedded_hal_async::spi::SpiBus::write(&mut *spi, &[0xFF; 10]).await {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err(e) => {
                        println!("[SD] preamble failed: {e:?}");
                        embassy_time::Timer::after_millis(10).await;
                    }
                }
            }
            if !ok {
                return SdFs { ready: None };
            }
        }
        let init_config = Config::default()
            .with_frequency(Rate::from_khz(SD_INIT_KHZ))
            .with_mode(Mode::_0);
        let device = SpiDeviceWithConfig::new(bus, cs, init_config);
        let mut card: Card = SdCard::new(device);
        let mut ok = false;
        for _ in 0..3 {
            match card
                .init_after_preamble(true, |speed, spi| {
                    let mhz = match speed {
                        ferris_sdspi::Speed::Identification => return,
                        ferris_sdspi::Speed::Default => 25,
                        ferris_sdspi::Speed::High => SD_MHZ,
                    };
                    spi.set_config(
                        Config::default()
                            .with_frequency(Rate::from_mhz(mhz))
                            .with_mode(Mode::_0),
                    );
                    configure_sd_miso_delay(speed == ferris_sdspi::Speed::High);
                })
                .await
            {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(e) => {
                    println!("[SD] card init failed: {e:?}");
                    embassy_time::Timer::after_millis(10).await;
                }
            }
        }
        if !ok {
            return SdFs { ready: None };
        }
        match card.size().await {
            Ok(bytes) => println!("[SD] card acquired: {} MiB", bytes / (1024 * 1024)),
            Err(e) => println!("[SD] size read failed: {e:?}"),
        }
        let mut stream = BatchStream::<_, 512>::new(card);
        let Some((start, end)) = partition_window(&mut stream).await else {
            return SdFs { ready: None };
        };
        let disk = match StreamSlice::new(stream, start, end).await {
            Ok(disk) => disk,
            Err(e) => {
                println!("[SD] partition slice failed: {e:?}");
                return SdFs { ready: None };
            }
        };
        match FileSystem::new(disk, FsOptions::new()).await {
            Ok(fs) => SdFs {
                ready: Some(Ready {
                    fs: FS.init(fs),
                    reads: heapless::Vec::new(),
                    resumes: READ_RESUMES.init_with(heapless::Vec::new),
                    append: None,
                }),
            },
            Err(e) => {
                println!("[SD] mount failed: {e:?}");
                SdFs { ready: None }
            }
        }
    }
}

fn configure_sd_miso_delay(high_speed: bool) {
    let (mode, number) = if high_speed {
        (SD_MISO_DELAY_MODE, SD_MISO_DELAY_NUM)
    } else {
        (0, 0)
    };
    let registers = esp_hal::peripherals::SPI2::regs();
    registers
        .din_mode()
        .modify(|_, w| unsafe { w.din1_mode().bits(mode).timing_hclk_active().clear_bit() });
    registers
        .din_num()
        .modify(|_, w| unsafe { w.din1_num().bits(number) });
}

impl Ready {
    fn resume_file(&mut self, path: &str) -> Option<(FsFile, u64)> {
        let index = self
            .resumes
            .iter()
            .position(|cached| cached.path.as_str() == path)?;
        let cached = self.resumes.remove(index);
        let file = cached.entry.to_file();
        let size = cached.size;
        let _ = self.resumes.insert(0, cached);
        Some((file, size))
    }

    fn remember_resume(&mut self, path: &str, entry: FsEntry, size: u64) {
        let Ok(path) = heapless::String::try_from(path) else {
            return;
        };
        if let Some(index) = self.resumes.iter().position(|cached| cached.path == path) {
            self.resumes.remove(index);
        } else if self.resumes.is_full() {
            self.resumes.pop();
        }
        let _ = self.resumes.insert(0, ReadResume { path, entry, size });
    }

    async fn open_file_with_size(&mut self, path: &str) -> Result<(FsFile, u64), StorageError> {
        if let Some(cached) = self.resume_file(path) {
            return Ok(cached);
        }
        let entry = self
            .fs
            .root_dir()
            .open_meta(rel(path))
            .await
            .map_err(map_err)?;
        if !entry.is_file() {
            return Err(StorageError::Io);
        }
        let size = entry.len();
        let (file, entry) = entry.into_file_with_resume();
        self.remember_resume(path, entry, size);
        Ok((file, size))
    }

    /// Close the sticky read handle of `path` alone, if held — a write to
    /// the path invalidates that handle's cached cluster chain and length.
    fn close_read_of(&mut self, path: &str) {
        if let Some(index) = self.reads.iter().position(|h| h.path.as_str() == path) {
            // Dropping a read-only File has nothing to flush.
            self.reads.remove(index);
        }
    }

    /// Forget read-only metadata for a path before mutating it.
    fn forget_resume(&mut self, path: &str) {
        // FAT does not relocate existing directory entries when a sibling is
        // changed, so only an exact-path mutation invalidates this token.
        if let Some(index) = self
            .resumes
            .iter()
            .position(|cached| cached.path.as_str() == path)
        {
            self.resumes.remove(index);
        }
    }

    async fn read_at_inner(
        &mut self,
        path: &str,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, StorageError> {
        // A path too long for the sticky table reads one-shot.
        let Ok(key) = heapless::String::<MAX_STICKY_PATH>::try_from(path) else {
            let (mut file, size) = self.open_file_with_size(path).await?;
            return read_span(&mut file, size, offset, buf).await;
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
                    self.reads.pop();
                }
                let (file, size) = self.open_file_with_size(path).await?;
                let _ = self.reads.insert(
                    0,
                    ReadHandle {
                        path: key,
                        file,
                        size,
                        pos: 0,
                    },
                );
            }
        }
        let Some(handle) = self.reads.first_mut() else {
            return Err(StorageError::NotFound);
        };
        read_span_seq(handle, offset, buf).await
    }

    async fn read_file_inner(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        // A path a sticky handle holds open is served through that handle,
        // keeping its warm cluster position.
        if self.reads.iter().any(|h| h.path.as_str() == path) {
            return self.read_at_inner(path, 0, buf).await;
        }
        // One-shot open, deliberately not inserted into the sticky table
        // (`stored_dims` probes a different `.fim` per image reference —
        // inserting each would churn the hot handles out). Remember the
        // entry for the `len` that follows a probe.
        let (mut file, _) = self.open_file_with_size(path).await?;
        fill(&mut file, buf).await
    }

    async fn len_inner(&mut self, path: &str) -> Result<u64, StorageError> {
        // Serve from an open handle's cached size first (no seek — that would
        // move the cursor and defeat the sequential-read fast path), then the
        // resume cache, then a directory walk.
        if let Some(handle) = self.reads.iter().find(|h| h.path.as_str() == path) {
            return Ok(handle.size);
        }
        if let Some(cached) = self
            .resumes
            .iter()
            .find(|cached| cached.path.as_str() == path)
        {
            return Ok(cached.size);
        }
        let entry = self
            .fs
            .root_dir()
            .open_meta(rel(path))
            .await
            .map_err(map_err)?;
        let size = entry.len();
        if entry.is_file() {
            let (_, entry) = entry.into_file_with_resume();
            self.remember_resume(path, entry, size);
        }
        Ok(size)
    }

    async fn write_file_inner(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.forget_resume(path);
        self.close_read_of(path);
        self.append = None;
        if path.len() > MAX_APPEND_PATH {
            let mut file = self
                .fs
                .root_dir()
                .create_file(rel(path))
                .await
                .map_err(map_err)?;
            file.truncate().await.map_err(map_err)?;
            file.write_all(bytes).await.map_err(map_err)?;
            return file.close().await.map(|_| ()).map_err(map_err);
        }
        // Keep an allocation-free entry token from the one path walk so
        // consecutive appends can resume this closed file directly.
        let entry = self
            .fs
            .root_dir()
            .create_file_entry(rel(path))
            .await
            .map_err(map_err)?;
        let (mut file, mut entry) = entry.into_file_with_resume();
        file.truncate().await.map_err(map_err)?;
        file.write_all(bytes).await.map_err(map_err)?;
        let context = file.close().await.map_err(map_err)?;
        if entry.try_update_from_context(&context).is_ok() {
            let key = heapless::String::try_from(path).map_err(|_| StorageError::Io)?;
            self.append = Some(AppendContext {
                path: key,
                entry,
                context,
            });
        }
        Ok(())
    }

    async fn append_file_inner(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.forget_resume(path);
        self.close_read_of(path);
        let cached = self
            .append
            .take()
            .filter(|cached| cached.path.as_str() == path);
        if path.len() > MAX_APPEND_PATH {
            let mut file = self
                .fs
                .root_dir()
                .create_file(rel(path))
                .await
                .map_err(map_err)?;
            file.seek(SeekFrom::End(0)).await.map_err(map_err)?;
            file.write_all(bytes).await.map_err(map_err)?;
            return file.close().await.map(|_| ()).map_err(map_err);
        }
        let (mut file, mut entry) = match cached {
            Some(cached) => {
                let entry = cached.entry;
                match entry.try_to_file_with_context(cached.context) {
                    Ok(file) => (file, entry),
                    Err(_) => {
                        let entry = self
                            .fs
                            .root_dir()
                            .create_file_entry(rel(path))
                            .await
                            .map_err(map_err)?;
                        let (mut file, entry) = entry.into_file_with_resume();
                        file.seek(SeekFrom::End(0)).await.map_err(map_err)?;
                        (file, entry)
                    }
                }
            }
            None => {
                let entry = self
                    .fs
                    .root_dir()
                    .create_file_entry(rel(path))
                    .await
                    .map_err(map_err)?;
                let (mut file, entry) = entry.into_file_with_resume();
                file.seek(SeekFrom::End(0)).await.map_err(map_err)?;
                (file, entry)
            }
        };
        file.write_all(bytes).await.map_err(map_err)?;
        let context = file.close().await.map_err(map_err)?;
        if entry.try_update_from_context(&context).is_ok() {
            let key = heapless::String::try_from(path).map_err(|_| StorageError::Io)?;
            self.append = Some(AppendContext {
                path: key,
                entry,
                context,
            });
        }
        Ok(())
    }

    async fn write_at_inner(
        &mut self,
        path: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), StorageError> {
        self.forget_resume(path);
        self.close_read_of(path);
        let cached = self
            .append
            .take()
            .filter(|cached| cached.path.as_str() == path);
        if path.len() > MAX_APPEND_PATH {
            let mut file = self
                .fs
                .root_dir()
                .create_file(rel(path))
                .await
                .map_err(map_err)?;
            file.seek(SeekFrom::Start(offset)).await.map_err(map_err)?;
            file.write_all(bytes).await.map_err(map_err)?;
            return file.close().await.map(|_| ()).map_err(map_err);
        }
        let (mut file, mut entry) = match cached {
            Some(cached) => {
                let entry = cached.entry;
                match entry.try_to_file_with_context(cached.context) {
                    Ok(file) => (file, entry),
                    Err(_) => {
                        let entry = self
                            .fs
                            .root_dir()
                            .create_file_entry(rel(path))
                            .await
                            .map_err(map_err)?;
                        let (file, entry) = entry.into_file_with_resume();
                        (file, entry)
                    }
                }
            }
            None => {
                let entry = self
                    .fs
                    .root_dir()
                    .create_file_entry(rel(path))
                    .await
                    .map_err(map_err)?;
                let (file, entry) = entry.into_file_with_resume();
                (file, entry)
            }
        };
        file.seek(SeekFrom::Start(offset)).await.map_err(map_err)?;
        file.write_all(bytes).await.map_err(map_err)?;
        let context = file.close().await.map_err(map_err)?;
        if entry.try_update_from_context(&context).is_ok() {
            let key = heapless::String::try_from(path).map_err(|_| StorageError::Io)?;
            self.append = Some(AppendContext {
                path: key,
                entry,
                context,
            });
        }
        Ok(())
    }

    async fn read_dir_inner(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let root = self.fs.root_dir();
        let dir = if rel(path).is_empty() {
            root
        } else {
            root.open_dir(rel(path)).await.map_err(map_err)?
        };
        let mut iter = dir.iter();
        while let Some(entry) = iter.next().await {
            let entry = entry.map_err(map_err)?;
            let name = entry.file_name();
            // FAT subdirectories contain themselves and their parent;
            // neither is a listable entry.
            if name == "." || name == ".." {
                continue;
            }
            let is_dir = entry.is_dir();
            visit(DirEntry {
                name: &name,
                is_dir,
                size: if is_dir { 0 } else { entry.len() },
            });
        }
        Ok(())
    }

    async fn create_dir_inner(&mut self, path: &str) -> Result<(), StorageError> {
        // create_dir succeeds when the directory already exists (trait
        // contract) — embedded-fatfs's create_dir opens an existing one.
        self.append = None;
        self.fs
            .root_dir()
            .create_dir(rel(path))
            .await
            .map(|_| ())
            .map_err(map_err)
    }

    async fn remove_file_inner(&mut self, path: &str) -> Result<(), StorageError> {
        // A delete invalidates any warm handle/resume token for the path.
        self.forget_resume(path);
        self.close_read_of(path);
        self.append = None;
        // `Dir::remove` would silently drop an empty directory; the trait
        // refuses directories, so gate on the entry kind first (`open_meta`
        // resolves either kind).
        let meta = self
            .fs
            .root_dir()
            .open_meta(rel(path))
            .await
            .map_err(map_err)?;
        if meta.is_dir() {
            println!("[SD] refusing remove_file on a directory: {path}");
            return Err(StorageError::Io);
        }
        self.fs.root_dir().remove(rel(path)).await.map_err(map_err)
    }

    async fn exists_inner(&mut self, path: &str) -> bool {
        if self
            .resumes
            .iter()
            .any(|cached| cached.path.as_str() == path)
        {
            return true;
        }
        self.fs.root_dir().exists(rel(path)).await.unwrap_or(false)
    }
}

/// The **sync** face of the SD stack, for the UI/event paths that still
/// speak the blocking `Storage` trait. Transparent over [`SdFs`] so one
/// mounted stack serves both faces; each op runs the async inner to
/// completion with `block_on` **while the caller already holds the env
/// guard** — safe (the op depends on DMA interrupts, never on another
/// task), and deliberately not implemented on `SdFs` itself so the blanket
/// sync→async impl can't shadow the native async one below.
#[repr(transparent)]
pub struct SyncSdFs(pub SdFs);

impl Storage for SyncSdFs {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.read_dir_inner(path, visit));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            true,
        );
        account(&STATS.meta_us, start);
        result
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.read_file_inner(path, buf));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdReadFile,
            start.elapsed(),
            true,
        );
        account(&STATS.read_us, start);
        if let Ok(n) = result {
            account_bytes(&STATS.read_bytes, n);
        }
        result
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.read_at_inner(path, offset, buf));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdReadAt,
            start.elapsed(),
            true,
        );
        account(&STATS.read_us, start);
        if let Ok(n) = result {
            account_bytes(&STATS.read_bytes, n);
        }
        let ms = start.elapsed().as_millis();
        if ms > 150 {
            println!("[DBG] perf sd read_at({offset}) {ms}ms {path}");
        }
        result
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.len_inner(path));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            true,
        );
        account(&STATS.meta_us, start);
        result
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.write_file_inner(path, bytes));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdWriteFile,
            start.elapsed(),
            true,
        );
        account(&STATS.write_us, start);
        if result.is_ok() {
            account_bytes(&STATS.write_bytes, bytes.len());
        }
        let ms = start.elapsed().as_millis();
        if ms > 150 {
            println!("[DBG] perf sd write_file({}) {ms}ms {path}", bytes.len());
        }
        result
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.append_file_inner(path, bytes));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdAppendFile,
            start.elapsed(),
            true,
        );
        account(&STATS.write_us, start);
        if result.is_ok() {
            account_bytes(&STATS.write_bytes, bytes.len());
        }
        let ms = start.elapsed().as_millis();
        if ms > 150 {
            println!("[DBG] perf sd append_file({}) {ms}ms {path}", bytes.len());
        }
        result
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.write_at_inner(path, offset, bytes));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdWriteAt,
            start.elapsed(),
            true,
        );
        account(&STATS.write_us, start);
        if result.is_ok() {
            account_bytes(&STATS.write_bytes, bytes.len());
        }
        let ms = start.elapsed().as_millis();
        if ms > 150 {
            println!(
                "[DBG] perf sd write_at({offset}, {}) {ms}ms {path}",
                bytes.len()
            );
        }
        result
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.create_dir_inner(path));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            true,
        );
        account(&STATS.meta_us, start);
        result
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        let Some(ready) = self.0.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.remove_file_inner(path));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            true,
        );
        account(&STATS.meta_us, start);
        result
    }

    fn exists(&mut self, path: &str) -> bool {
        let Some(ready) = self.0.ready.as_mut() else {
            return false;
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = embassy_futures::block_on(ready.exists_inner(path));
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            true,
        );
        account(&STATS.meta_us, start);
        result
    }
}

/// Strip the trait's leading `/` — embedded-fatfs paths are root-relative.
fn rel(path: &str) -> &str {
    path.trim_start_matches('/')
}

/// Seek to `offset` clamped to the file's end (a stale saved position past
/// EOF must read 0 bytes, not error — the reader self-heals on it; and a
/// garbled offset past 4GiB would otherwise be a seek error, not a clamp),
/// then fill `buf`. The one-shot path (no sticky handle to remember position).
async fn read_span(
    file: &mut FsFile,
    size: u64,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, StorageError> {
    let want = offset.min(size);
    file.seek(SeekFrom::Start(want)).await.map_err(map_err)?;
    fill(file, buf).await
}

/// [`read_span`] for a sticky handle: reuse the cursor when `offset` is where
/// the last read left off (the sequential case) so a forward stream never
/// re-seeks. Only a random-access `offset` pays a seek; the size comes from
/// the handle's cache, so the clamp costs nothing either. `pos` is kept in
/// step with the cursor across both paths.
async fn read_span_seq(
    handle: &mut ReadHandle,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, StorageError> {
    let want = offset.min(handle.size);
    if want != handle.pos {
        handle
            .file
            .seek(SeekFrom::Start(want))
            .await
            .map_err(map_err)?;
        handle.pos = want;
    }
    let n = fill(&mut handle.file, buf).await?;
    handle.pos += n as u64;
    Ok(n)
}

/// Read until `buf` is full or the file ends.
async fn fill(file: &mut FsFile, buf: &mut [u8]) -> Result<usize, StorageError> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).await.map_err(map_err)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// The byte window of the FAT filesystem on the card: the first MBR
/// partition when sector 0 is an MBR, or the whole device when the card is
/// formatted partitionless (a FAT boot sector starts with a jump opcode).
async fn partition_window(stream: &mut BatchStream<Card, 512>) -> Option<(u64, u64)> {
    let mut sector = [0u8; 512];
    if let Err(e) = stream.rewind().await {
        println!("[SD] partition rewind failed: {e:?}");
        return None;
    }
    if let Err(e) = stream.read_exact(&mut sector).await {
        println!("[SD] partition read failed: {e:?}");
        return None;
    }
    if sector.get(510..512) != Some(&[0x55, 0xAA]) {
        println!("[SD] sector 0 has no boot signature");
        return None;
    }
    // FAT boot sectors begin with a short jump (EB xx 90) or near jump (E9);
    // an MBR begins with boot code that is neither.
    if matches!(sector.first(), Some(0xEB) | Some(0xE9)) {
        let end = 512 * 0x1_0000_0000u64; // whole device; StreamSlice clamps
        return Some((0, end));
    }
    // First MBR partition entry: start LBA at 0x1C6, sector count at 0x1CA.
    let lba = u32::from_le_bytes([sector[0x1C6], sector[0x1C7], sector[0x1C8], sector[0x1C9]]);
    let count = u32::from_le_bytes([sector[0x1CA], sector[0x1CB], sector[0x1CC], sector[0x1CD]]);
    if lba == 0 || count == 0 {
        println!("[SD] MBR has no first partition");
        return None;
    }
    let start = u64::from(lba) * 512;
    let end = start + u64::from(count) * 512;
    println!(
        "[SD] partition 0: {} MiB at LBA {lba}",
        u64::from(count) / 2048
    );
    Some((start, end))
}

fn map_err(e: FatError<IoError>) -> StorageError {
    match e {
        FatError::NotFound => StorageError::NotFound,
        // Every other failure funnels here: log it, because the layers above
        // collapse errors to three coarse variants.
        other => {
            println!("[SD] error: {other:?}");
            StorageError::Io
        }
    }
}

/// The decode env's shared state: the mounted SD stack plus the session
/// inflate pool, behind one executor-level mutex (#41 phase 3). The decoder
/// task owns its machines and locks only this environment.
pub type EnvMutex =
    embassy_sync::mutex::Mutex<NoopRawMutex, (SyncSdFs, ferris_core::book::InflatePool)>;

/// `Copy` handle decoder machines capture: locks the env per operation.
#[derive(Clone, Copy)]
pub struct FwEnv(pub &'static EnvMutex);

/// One held env: storage + pool borrowed together.
pub struct FwGuard<'a> {
    guard: embassy_sync::mutex::MutexGuard<
        'a,
        NoopRawMutex,
        (SyncSdFs, ferris_core::book::InflatePool),
    >,
}

impl ferris_core::book::DecodeGuard for FwGuard<'_> {
    type Stor = SdFs;

    fn parts(&mut self) -> (&mut SdFs, &mut ferris_core::book::InflatePool) {
        let (storage, pool) = &mut *self.guard;
        (&mut storage.0, pool)
    }

    fn sync_parts(&mut self) -> (&mut dyn Storage, &mut ferris_core::book::InflatePool) {
        let (storage, pool) = &mut *self.guard;
        (storage, pool)
    }
}

impl ferris_core::book::DecodeEnv for FwEnv {
    type Stor = SdFs;
    type Guard<'a> = FwGuard<'a>;

    async fn lock(&self) -> FwGuard<'_> {
        FwGuard {
            guard: self.0.lock().await,
        }
    }
}

/// The native async face of [`SdFs`] — what the decode machines call. Same
/// inners as the sync `Storage` impl, but awaited: while a DMA transfer is
/// in flight the executor runs the UI instead of spinning.
impl ferris_hal::AsyncStorage for SdFs {
    async fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let Some(ready) = self.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = ready.read_file_inner(path, buf).await;
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdReadFile,
            start.elapsed(),
            false,
        );
        account(&STATS.read_us, start);
        if let Ok(n) = result {
            account_bytes(&STATS.read_bytes, n);
        }
        result
    }

    async fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, StorageError> {
        let Some(ready) = self.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = ready.read_at_inner(path, offset, buf).await;
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdReadAt,
            start.elapsed(),
            false,
        );
        account(&STATS.read_us, start);
        if let Ok(n) = result {
            account_bytes(&STATS.read_bytes, n);
        }
        result
    }

    async fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        let Some(ready) = self.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = ready.len_inner(path).await;
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            false,
        );
        account(&STATS.meta_us, start);
        result
    }

    async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let Some(ready) = self.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = ready.write_file_inner(path, bytes).await;
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdWriteFile,
            start.elapsed(),
            false,
        );
        account(&STATS.write_us, start);
        if result.is_ok() {
            account_bytes(&STATS.write_bytes, bytes.len());
        }
        result
    }

    async fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let Some(ready) = self.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = ready.append_file_inner(path, bytes).await;
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdAppendFile,
            start.elapsed(),
            false,
        );
        account(&STATS.write_us, start);
        if result.is_ok() {
            account_bytes(&STATS.write_bytes, bytes.len());
        }
        result
    }

    async fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        let Some(ready) = self.ready.as_mut() else {
            return Err(StorageError::NotAvailable);
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = ready.create_dir_inner(path).await;
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            false,
        );
        account(&STATS.meta_us, start);
        result
    }

    async fn exists(&mut self, path: &str) -> bool {
        let Some(ready) = self.ready.as_mut() else {
            return false;
        };
        let profile_token = crate::profile::token();
        let start = embassy_time::Instant::now();
        let result = ready.exists_inner(path).await;
        crate::profile::record_duration(
            profile_token,
            ferris_core::profile::Stage::SdMetadata,
            start.elapsed(),
            false,
        );
        account(&STATS.meta_us, start);
        result
    }
}
