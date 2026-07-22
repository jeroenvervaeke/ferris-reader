//! Peak-heap budget for the image-decode pipeline, driven through the real
//! `App` — the host-side guard for the device's 256 KB heap.
//!
//! This exists because of a shipped bug this suite would have caught: queued
//! image decodes each held their inflate windows (~44–88 KB apiece), stacking
//! until an allocation failed on the device and the firmware froze mid-book.
//! The host has gigabytes, so no ordinary test noticed. Here a tracking
//! allocator measures the *peak live heap above the pre-open baseline* while
//! a chart-heavy book decodes, against a budget derived from the device.
//!
//! Storage is disk-backed (a temp dir), not in-memory, so cache files the
//! decode writes do not count as heap — exactly like the SD card.
//!
//! Single test on purpose: the binary runs it alone, so no parallel test
//! inflates the global peak.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferris_emulator::{DeviceProfile, Emulator};
use ferris_hal::{Button, DirEntry, Storage, StorageError};

mod common;

/// Live-byte tracking allocator: forwards to the system allocator and keeps a
/// high-water mark.
struct Tracking;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn note_alloc(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note_alloc(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            note_alloc(new_size);
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

/// Disk-backed `Storage` over a temp directory — cache writes land on disk,
/// like the SD card, not in the measured heap.
struct FsStorage {
    root: PathBuf,
}

impl FsStorage {
    fn new(root: PathBuf) -> Self {
        fs::create_dir_all(&root).expect("create storage root");
        Self { root }
    }

    fn resolve(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
}

fn io_err<E>(_: E) -> StorageError {
    StorageError::Io
}

impl Storage for FsStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        let entries = fs::read_dir(self.resolve(path)).map_err(io_err)?;
        for entry in entries {
            let entry = entry.map_err(io_err)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_dir = entry.file_type().map_err(io_err)?.is_dir();
            let size = if is_dir {
                0
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            };
            visit(DirEntry {
                name: &name,
                is_dir,
                size,
            });
        }
        Ok(())
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let mut file = fs::File::open(self.resolve(path)).map_err(|_| StorageError::NotFound)?;
        let mut filled = 0;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..]).map_err(io_err)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        Ok(filled)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let mut file = fs::File::open(self.resolve(path)).map_err(|_| StorageError::NotFound)?;
        file.seek(SeekFrom::Start(offset)).map_err(io_err)?;
        let mut filled = 0;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..]).map_err(io_err)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        Ok(filled)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        fs::metadata(self.resolve(path))
            .map(|m| m.len())
            .map_err(|_| StorageError::NotFound)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let full = self.resolve(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(io_err)?;
        }
        fs::write(full, bytes).map_err(io_err)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        let full = self.resolve(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(io_err)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(full)
            .map_err(io_err)?;
        file.write_all(bytes).map_err(io_err)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        fs::create_dir_all(self.resolve(path)).map_err(io_err)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        fs::remove_file(self.resolve(path)).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => StorageError::NotFound,
            _ => StorageError::Io,
        })
    }

    fn exists(&mut self, path: &str) -> bool {
        self.resolve(path).exists()
    }
}

/// Peak heap the decode phase may add on top of the booted app, in bytes.
///
/// Derivation from the device: 256 KB heap, minus the boot-time baseline the
/// firmware already holds (framebuffer ~52 KB, activities, UI scratch —
/// ~70 KB measured), leaves ~185 KB for everything a decoding session adds.
/// The budget sits *well* under that because this counter has no allocator
/// fragmentation and the device very much does: peaks near 175 KB here
/// panicked or errored the real heap, and what kills the device is less the
/// standing peak than mid-build transients against a shredded free list — a
/// 158.3 KB standing config still died on a ~40 KB record-buffer regrow.
/// The current bound admits the wider record headroom that makes that regrow
/// impossible (standing +4 KB for a transient -40 KB, a clear trade) plus the
/// session-warmed JPEG build box (~5 KB host `JpegBuild`): warming it is what
/// keeps an image-heavy book's pictures decoding — its 4.4 KB *contiguous*
/// box has no hole once the heap fragments, so the alternative is a book that
/// shows *no* images (see `book::image::warm_jpeg_build`). This fixture is
/// PNG-only, so it pays the box's standing cost without using it — the honest
/// worst case. Calibrated just above the measured peak so any further growth
/// fails this test before it reaches the glass.
const MAX_DECODE_HEAP_DELTA: usize = 171 * 1000;

#[test]
fn decoding_a_chart_heavy_book_stays_within_the_device_heap_budget() {
    let root = std::env::temp_dir().join(format!("ferris-membudget-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);

    // A book shaped like the ones that crashed the device: hundreds of tiny
    // inline images plus multi-megabyte DEFLATEd charts. Built and written to
    // disk *before* the baseline snapshot, so fixture bytes are not counted.
    let tiny = common::bw_png(24, 16);
    let chart = common::noise_png(1200, 1600);
    // Mid-paragraph images (inline flow): the builder holds each paragraph's
    // record unflushed while it paces the inline-dimension probes, so this also
    // guards that records-holding against the heap budget.
    let mut dense = String::from("<p>intro</p>");
    for i in 0..40 {
        dense.push_str(&format!("<p>eq {i} <img src=\"t{i}.png\"/> tail {i}</p>"));
    }
    let mut images: Vec<(String, &[u8])> = (0..40)
        .map(|i| (format!("t{i}.png"), tiny.as_slice()))
        .collect();
    for name in ["c1.png", "c2.png", "c3.png"] {
        images.push((name.to_string(), chart.as_slice()));
    }
    let book = {
        let image_refs: Vec<(&str, &[u8])> = images.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        common::epub_bytes_with_images(
            &[
                ("dense", &dense),
                (
                    "charts",
                    "<p>a</p><img src=\"c1.png\"/><p>b</p><img src=\"c2.png\"/>\
                     <p>c</p><img src=\"c3.png\"/><p>d</p>",
                ),
            ],
            &image_refs,
        )
    };
    let mut seed = FsStorage::new(root.clone());
    seed.write_file("/pictures.epub", &book).expect("seed book");
    drop(images);
    drop((book, dense, tiny, chart));

    // Boot to the reader threshold; everything allocated so far is baseline.
    let mut emu =
        Emulator::with_storage(DeviceProfile::x3(), Box::new(FsStorage::new(root.clone())));
    emu.finish_boot();
    // Two host-model exclusions the device has no equivalent of: presented-
    // frame history (keep only the latest), and the gray plane buffers the
    // panel model allocates on its first gray present (device panel RAM is
    // hardware, not heap) — warmed into the baseline via the gray card.
    emu.retain_latest_frame_only();
    emu.open_gray_card();
    emu.press(Button::Back);
    emu.press(Button::Confirm); // Home -> Library
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);

    // Open the book (synchronous first-page decode) and run the whole
    // background decode; the peak above baseline is the decode session's cost.
    emu.press(Button::Confirm); // book -> reader
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();

    let peak = PEAK.load(Ordering::Relaxed);
    let delta = peak.saturating_sub(baseline);
    eprintln!("decode peak delta: {delta} bytes");
    assert!(
        delta <= MAX_DECODE_HEAP_DELTA,
        "decode session peaked {delta} bytes above baseline \
         (budget {MAX_DECODE_HEAP_DELTA}) — this is the class of regression \
         that froze the device with `memory allocation failed`"
    );

    let _ = fs::remove_dir_all(&root);
}
