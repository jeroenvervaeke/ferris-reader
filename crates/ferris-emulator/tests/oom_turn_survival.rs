//! OOM survival for the *page-turn + decode interleave* (#53): turning pages
//! (and the repaints the turns and the progress banner trigger) while a
//! cold-cache background decode holds the heap at its trough must degrade
//! gracefully — never panic. On device this exact interleave froze the
//! executor: the scene-assembly allocations (the reader's widget tree and the
//! laid-out element list) were infallible, and one of them died on the
//! shredded 256 KB heap mid-book.
//!
//! Unlike `oom_survival`'s live-byte cap, the allocator here models
//! **fragmentation**: while armed, every allocation at or above the window's
//! biggest-hole size fails, regardless of the live total — plenty of small
//! holes, no big ones, which is what the device's `heap_free=5–14 KB` really
//! means. An infallible allocation on the failing path aborts the process
//! with the culprit's size — the class of death the device shows as a silent
//! freeze. The scenario is the one issue #53 reproduces: a book with a saved
//! place deep inside, its cache wiped (a fresh install / format bump),
//! reopened so the restore-first decode runs — with forward turns hammered
//! the whole way through, and a Back-exit at the end (the other press that
//! froze on device).
//!
//! Single test on purpose: no parallel test may share the allocator state.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferris_emulator::{DeviceProfile, Emulator};
use ferris_hal::{Button, DirEntry, Storage, StorageError};

mod common;

/// The tight trough: no contiguous hole of even 896 bytes — an *896-byte*
/// scene reserve is on record panicking on device (see `App::scene`), so the
/// smallest windows sit at that size. Every guarded path must fail its
/// reserve up front and skip cleanly.
const TIGHT_HOLE: usize = 896;

/// The mid trough: mid-size holes exist — a guard's up-front fallible reserve
/// *succeeds* — but nothing bigger does, so an infallible growth past the
/// reserve (a list doubling beyond its planned capacity) dies. A flat
/// "everything big fails" model can never catch this class: the first
/// fallible guard on the path fails first and shields everything behind it,
/// which is exactly how the device's freeze slipped past `oom_survival`.
/// Sized between the scene element-list's up-front reserve (96 × 40-byte
/// host `Element` = 3840) and its first doubling past that reserve (7680),
/// mirroring the device trough where a ~3 KB hole survives and a ~6 KB one
/// does not.
const MID_HOLE: usize = 6 * 1024;

/// The depleting trough: one big-hole *budget* per window. Big allocations
/// are granted first-come until they have consumed the budget, then refused —
/// the shape behind the device's final #53 panic: a job's own *fallible*
/// 8 KB reserve succeeded (and ate the last big hole), so the *infallible*
/// ~4.4 KB Box right after it died. No flat threshold can express that —
/// any window admitting the earlier, larger fallible reserve admits the
/// smaller Box too. Sized to fit one such reserve but not the whole
/// job-start sequence.
const WINDOW_BUDGET: usize = 13 * 1024;

/// Small holes always survive, in every armed mode (the trough's free list
/// is shredded, not empty).
const SMALL_HOLE: usize = 896;

/// How many refused allocations to remember for the failure report.
const FAIL_LOG: usize = 32;

struct Capping;

static ARMED: AtomicBool = AtomicBool::new(false);
/// The current window's biggest-available-hole size (allocations at or above
/// it fail while armed). `usize::MAX` = budget mode: grant from
/// [`BUDGET_LEFT`] instead.
static HOLE: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Remaining big-hole bytes in a budget-mode window.
static BUDGET_LEFT: AtomicUsize = AtomicUsize::new(0);
static FAILED_SIZES: [AtomicUsize; FAIL_LOG] = [const { AtomicUsize::new(0) }; FAIL_LOG];
static FAILED_COUNT: AtomicUsize = AtomicUsize::new(0);

fn should_fail(size: usize) -> bool {
    if !ARMED.load(Ordering::Relaxed) || size < SMALL_HOLE {
        return false;
    }
    let hole = HOLE.load(Ordering::Relaxed);
    if hole == usize::MAX {
        // Budget mode: grant while the window's big holes last.
        if BUDGET_LEFT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(size)
            })
            .is_ok()
        {
            return false;
        }
    } else if size < hole {
        return false;
    }
    let n = FAILED_COUNT.fetch_add(1, Ordering::Relaxed);
    if let Some(slot) = FAILED_SIZES.get(n) {
        slot.store(size, Ordering::Relaxed);
    }
    // Diagnostics: name the refusal site while the allocator still works
    // (an *infallible* caller aborts right after this, where no backtrace
    // can print). Disarmed during capture so the capture's own allocations
    // aren't refused recursively.
    if std::env::var_os("FERRIS_OOM_TRACE").is_some() {
        ARMED.store(false, Ordering::Relaxed);
        eprintln!(
            "refusing {size}-byte allocation at:\n{}",
            std::backtrace::Backtrace::force_capture()
        );
        ARMED.store(true, Ordering::Relaxed);
    }
    true
}

unsafe impl GlobalAlloc for Capping {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_fail(layout.size()) {
            return core::ptr::null_mut();
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() && should_fail(new_size) {
            return core::ptr::null_mut();
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Capping = Capping;

/// Disk-backed storage, same shape as the sibling suites': cache writes land
/// on disk, not in the capped heap.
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

#[test]
fn page_turns_during_a_cold_decode_survive_a_heap_that_refuses_allocations() {
    let root = std::env::temp_dir().join(format!("ferris-oomturn-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);

    // A book shaped like the one that froze the device: image-heavy sections
    // whose *pages* are dense — many short emphasised paragraphs with inline
    // images, so a laid-out page is fragment-heavy (a `Line` widget per line,
    // several elements per line), plus multi-megabyte charts so the decode
    // spans many background slices with big inflate transients.
    let tiny = common::bw_png(24, 16);
    let chart = common::noise_png(1200, 1600);
    // Real JPEGs from the shared corpus: starting a JPEG job boxes the whole
    // decoder state (Huffman tables inline, ~4.4 KB) — the infallible Box the
    // on-device tracer pinned as #53's final panic. PNG-only fixtures never
    // reached that allocation.
    let jpeg = std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/images/gradient-444-96x64.jpg"),
    )
    .expect("jpeg fixture");
    // Every paragraph is one short display line carrying many fragments —
    // style flips and two inline images — so a full page lowers to well over
    // a hundred positioned elements (the equation-dense-page shape).
    let mut dense = String::from("<p>intro</p>");
    for i in 0..80 {
        dense.push_str(&format!(
            "<p>a <b>b</b> <em>c</em> <img src=\"t{}.png\"/> d <b>e</b> \
             <img src=\"t{}.png\"/> <em>f{i}</em></p>",
            i % 60,
            (i + 1) % 60,
        ));
    }
    // A handful of base64 data-URI images, the multi-KB href shape real books
    // embed for equations: the href *is* the payload, so any owned copy of it
    // is a content-sized allocation at the decode trough — the 4380-byte
    // infallible clone that froze the device (#53's idle variant).
    let payload = "iVBORw0KGgoAAAANSUhEUg".repeat(200); // ~4.4 KB of base64
    for _ in 0..3 {
        dense.push_str(&format!(
            "<p>eq <img src=\"data:image/png;base64,{payload}\"/> tail</p>"
        ));
    }
    // Sixteen distinct JPEG entries (same bytes, unique names → unique image
    // ids → sixteen separate decode-job starts): each start boxes a decoder,
    // so the starts sample every trough-window phase deterministically.
    let mut charts = String::from(
        "<p>a</p><img src=\"c1.png\"/><p>b</p>\
                                   <img src=\"c3.png\"/><p>c</p>",
    );
    for j in 0..16 {
        charts.push_str(&format!("<img src=\"j{j}.jpg\"/><p>x{j}</p>"));
    }
    let mut images: Vec<(String, &[u8])> = (0..60)
        .map(|i| (format!("t{i}.png"), tiny.as_slice()))
        .collect();
    for name in ["c1.png", "c3.png"] {
        images.push((name.to_string(), chart.as_slice()));
    }
    for j in 0..16 {
        images.push((format!("j{j}.jpg"), jpeg.as_slice()));
    }
    let book = {
        let image_refs: Vec<(&str, &[u8])> = images.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        common::epub_bytes_with_images(
            &[
                ("front", &dense),
                ("charts", &charts),
                ("middle", &dense),
                ("deep", &dense),
                ("tail", &charts),
            ],
            &image_refs,
        )
    };
    let mut seed = FsStorage::new(root.clone());
    seed.write_file("/pictures.epub", &book).expect("seed book");
    drop(images);
    drop((book, dense, charts, tiny, chart, jpeg));

    // Session 1, uncapped: read deep into the book and leave, so a place well
    // past the first sections persists.
    {
        let mut emu =
            Emulator::with_storage(DeviceProfile::x3(), Box::new(FsStorage::new(root.clone())));
        emu.finish_boot();
        emu.press(Button::Confirm); // Home -> Library
        emu.press(Button::Confirm); // book -> reader
        assert_eq!(emu.activity(), "reader");
        common::settle_open(&mut emu);
        emu.run_background_to_idle();
        for _ in 0..25 {
            emu.press(Button::Down);
        }
        emu.press(Button::Back); // persists the deep place
        assert_eq!(emu.activity(), "library");
    }

    // Wipe the block cache (a fresh install / `CACHE_FORMAT` bump): the next
    // open is the issue's scenario — a cold restore-first decode chasing the
    // saved deep place.
    fs::remove_dir_all(root.join("ferris/cache")).expect("wipe cache");

    // Session 2: reopen cold, then hammer forward turns through the whole
    // decode with the heap flipping between healthy and trough-fragmented —
    // every turn (and every banner repaint a slice requests) interleaves a
    // layout + repaint with the decode's own slices, exactly the device's
    // freeze window. The trough comes in windows, like the device's: armed
    // for a stretch of slices (turn + repaint land on the shredded heap; the
    // decode's own fallible allocations get refused and must degrade), then
    // disarmed for a stretch (the decode breathes and progresses).
    let mut emu =
        Emulator::with_storage(DeviceProfile::x3(), Box::new(FsStorage::new(root.clone())));
    emu.finish_boot();
    emu.retain_latest_frame_only();
    // Warm the panel model's gray-plane buffers on the healthy heap (same as
    // `memory_budget`): on the device they are panel RAM, not heap, and the
    // first gray present would otherwise be a frame-sized host allocation
    // inside an armed window.
    emu.open_gray_card();
    emu.press(Button::Back);
    emu.press(Button::Confirm); // Home -> Library

    emu.press(Button::Confirm); // book -> reader, cold decode starts
    assert_eq!(emu.activity(), "reader");
    // Let the restore land on the saved deep place first, on a healthy heap —
    // the device scenario: the reader is *on* the saved page, showing real
    // content, while the background decode keeps running. The trough windows
    // start there.
    common::settle_open(&mut emu);
    let mut slices = 0usize;
    while emu.has_background_work() && slices < 200_000 {
        // Weave the heap through trough shapes: tight (nothing ≥896 B —
        // guards must fail-and-skip), mid (reserves succeed, doublings past
        // them die), depleting (early big reserves succeed and *consume* the
        // window — a later infallible allocation dies), healthy (the decode
        // breathes and progresses).
        match (slices / 8) % 4 {
            0 => {
                HOLE.store(TIGHT_HOLE, Ordering::Relaxed);
                ARMED.store(true, Ordering::Relaxed);
            }
            1 => {
                HOLE.store(MID_HOLE, Ordering::Relaxed);
                ARMED.store(true, Ordering::Relaxed);
            }
            2 => {
                // The budget refreshes every *slice*: the depletion the
                // device showed happened within one job-start sequence — a
                // fallible 8 KB reserve succeeded, consuming the region an
                // infallible ~4.4 KB Box needed a moment later, in the same
                // slice.
                BUDGET_LEFT.store(WINDOW_BUDGET, Ordering::Relaxed);
                HOLE.store(usize::MAX, Ordering::Relaxed);
                ARMED.store(true, Ordering::Relaxed);
            }
            _ => ARMED.store(false, Ordering::Relaxed),
        }
        emu.press(Button::Down); // forward turn at the frontier
        emu.step_background();
        emu.step_background();
        slices += 2;
        if slices.is_multiple_of(64) {
            emu.press(Button::Up); // the occasional Prev mixes in
            emu.press(Button::Down);
        }
        // The retry backoff waits on dwell heartbeats when the armed window
        // killed the decode: tick them, as the firmware's ticker would.
        if !emu.has_background_work() {
            ARMED.store(false, Ordering::Relaxed);
            for _ in 0..40 {
                emu.tick();
                if emu.has_background_work() {
                    break;
                }
            }
        }
    }
    assert!(
        slices < 200_000,
        "background decode never went idle under the armed windows"
    );

    ARMED.store(false, Ordering::Relaxed);
    let refused = FAILED_COUNT.load(Ordering::Relaxed);
    let sizes: Vec<usize> = FAILED_SIZES
        .iter()
        .take(refused.min(FAIL_LOG))
        .map(|s| s.load(Ordering::Relaxed))
        .collect();
    println!("refused {refused} large allocations; first sizes: {sizes:?}");

    // Reaching here at all is the core assertion: no allocation panicked
    // while turns hammered the decode. The app must also still be alive, and
    // the Back-exit (the other press that froze on device) must work.
    assert_eq!(emu.activity(), "reader");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");

    let _ = fs::remove_dir_all(&root);
}
