//! Per-event-turn storage I/O budgets (#39): no input handler may do unbounded
//! synchronous storage work inside one main-loop turn.
//!
//! Every reader freeze found on hardware had the same shape — an event handler
//! ran unbounded storage work in one turn, blocking input and repaints (a Prev
//! that replayed the whole book, an open that re-paginated it, a reopen that
//! decoded the rest of it). The background decode never froze, because its
//! per-slice cost is budget-tested in `ferris-core`. These tests give event
//! turns the same guard: drive the representative flows through the real app
//! and assert every press handles within a storage-op ceiling — the host-side
//! proxy for how long a turn blocks input on the device, where each path-open
//! is a FAT directory scan and each byte crosses a slow SPI bus.
//!
//! Counting semantics mirror `ferris-core`'s `test_support::CountingStorage`:
//! `read_at` counts as an op but not an open (sticky handles make repeated
//! same-file reads cheap on device); everything that opens a path by name
//! (`read_file`, `len`, `write_file`, `append_file`, `read_dir`, `create_dir`,
//! `exists`) counts as an open.

use std::sync::{Arc, Mutex};

use ferris_core::render::Element;
use ferris_core::state_paths::PROGRESS_PATH;
use ferris_core::typography::Font;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{Button, DirEntry, Storage, StorageError};

mod common;
use common::epub_bytes;

/// Ceiling for one *press* turn (Next/Prev/exit) in any reader state. Sized
/// from the worst deterministic turn observed (the bounded ~30-page history
/// rebuild after a deep resume, by design) with ~2x headroom for legitimate
/// drift — a regression back to "replay the whole book" costs several times
/// the ceiling on this fixture, and grows with the book while the ceiling
/// does not.
const TURN: Budget = Budget {
    name: "press turn",
    opens: 30,
    ops: 200,
    bytes: 160 * 1024,
};

/// Ceiling for the *open* turn (library Confirm -> reader on screen). The open
/// parses the archive and seeks the pager, but decodes **nothing** (#48) — the
/// first page arrives via background slices — so its ceiling sits just above
/// the archive-walk cost (worst measured: 20 opens / 31 ops / ~14 KB on the
/// cold deep resume). A regression that pulls a section decode back into the
/// open turn blows the bytes and ops ceilings on this fixture.
const OPEN: Budget = Budget {
    name: "open turn",
    opens: 30,
    ops: 64,
    bytes: 32 * 1024,
};

#[derive(Clone, Copy)]
struct Budget {
    name: &'static str,
    opens: u64,
    ops: u64,
    bytes: u64,
}

/// Storage-operation counters — the same device-time proxy the decode budget
/// test uses.
#[derive(Debug, Default, Clone, Copy)]
struct StorageOps {
    ops: u64,
    opens: u64,
    bytes: u64,
    /// Opens of `.fim` image-pixel files specifically — each one is two FAT
    /// walks on device, the dominant cost of a turn onto an image page unless
    /// the pixels were prefetched off-turn.
    fim_opens: u64,
}

/// Emulator harness whose storage counts every operation, with the counter
/// readable from outside while the emulator owns the storage box.
struct BudgetEmu {
    emu: Emulator,
    counts: Arc<Mutex<StorageOps>>,
}

impl BudgetEmu {
    /// Boot the X4 on `store` (counted), finish the splash, and land in the
    /// library. Boot/library turns are not budget-asserted here — the reader
    /// flows are; counters reset before each measured turn.
    fn boot(store: MemoryStorage) -> Self {
        let counts = Arc::new(Mutex::new(StorageOps::default()));
        let emu = Emulator::with_storage(
            DeviceProfile::x4(),
            Box::new(CountingStorage {
                inner: store,
                counts: Arc::clone(&counts),
            }),
        );
        let mut this = Self { emu, counts };
        this.emu.finish_boot();
        if this.emu.scene().iter().any(|element| {
            matches!(
                element,
                Element::Text {
                    font: Font::Heading,
                    ..
                }
            )
        }) {
            this.emu.press(Button::Down);
        }
        this.emu.press(Button::Confirm); // home -> library
        assert_eq!(this.emu.activity(), "library");
        this
    }

    /// Counters since the last call, resetting them.
    fn take(&self) -> StorageOps {
        std::mem::take(&mut self.counts.lock().unwrap())
    }

    /// Press `button` as one event turn and assert its storage cost stays
    /// within `budget`.
    fn press_within(&mut self, button: Button, budget: Budget, label: &str) {
        self.take();
        self.emu.press(button);
        let used = self.take();
        eprintln!(
            "{label}: opens={} ops={} bytes={}",
            used.opens, used.ops, used.bytes
        );
        assert!(
            used.opens <= budget.opens,
            "{label}: {} path-opens (each a FAT directory scan on device), {} budget is {}",
            used.opens,
            budget.name,
            budget.opens
        );
        assert!(
            used.ops <= budget.ops,
            "{label}: {} storage ops, {} budget is {}",
            used.ops,
            budget.name,
            budget.ops
        );
        assert!(
            used.bytes <= budget.bytes,
            "{label}: {} bytes moved, {} budget is {}",
            used.bytes,
            budget.name,
            budget.bytes
        );
    }
}

/// A [`MemoryStorage`] that counts every operation into a shared cell.
struct CountingStorage {
    inner: MemoryStorage,
    counts: Arc<Mutex<StorageOps>>,
}

impl CountingStorage {
    fn count(&self, opens: u64, bytes: usize, path: &str) {
        let mut counts = self.counts.lock().unwrap();
        counts.ops += 1;
        counts.opens += opens;
        counts.bytes += bytes as u64;
        if opens > 0 && path.ends_with(".fim") {
            counts.fim_opens += opens;
        }
    }
}

impl Storage for CountingStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        self.count(1, 0, path);
        self.inner.read_dir(path, visit)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        let n = self.inner.read_file(path, buf);
        self.count(1, n.as_ref().copied().unwrap_or(0), path);
        n
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        let n = self.inner.read_at(path, offset, buf);
        // Sticky handles make repeated same-file `read_at` cheap on device:
        // an op, not an open.
        self.count(0, n.as_ref().copied().unwrap_or(0), path);
        n
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        self.count(1, 0, path);
        self.inner.len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.count(1, bytes.len(), path);
        self.inner.write_file(path, bytes)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.count(1, bytes.len(), path);
        self.inner.append_file(path, bytes)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        self.count(1, 0, path);
        self.inner.create_dir(path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        self.count(1, 0, path);
        self.inner.remove_file(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        self.count(1, 0, path);
        self.inner.exists(path)
    }
}

/// Forty-eight page-filling sections: paging crosses section boundaries, a
/// saved place sits many sections deep, and any "walk the whole book in one
/// turn" regression costs several times the ceilings — bounded work and
/// unbounded work are not confusable on this fixture.
fn multi_section_epub() -> Vec<u8> {
    let chapters: Vec<(String, String)> = (0..48)
        .map(|i| {
            let body = format!(
                "<h1>Chapter {i}</h1><p>Chapter {i}. {}</p>",
                "A filler sentence for this chapter. ".repeat(40)
            );
            (format!("Ch{i}"), body)
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    epub_bytes(&refs)
}

/// Read forward while fully decoded, close deep in the book — the fixture
/// state (complete cache + page-map + deep saved place) the resume flows
/// start from.
fn read_deep_and_close(store: &MemoryStorage) {
    let mut h = BudgetEmu::boot(store.clone());
    h.emu.press(Button::Confirm);
    assert_eq!(h.emu.activity(), "reader");
    h.emu.run_background_to_idle(); // full decode + page-map build
    for _ in 0..90 {
        h.emu.press(Button::Down);
    }
    h.emu.press(Button::Back); // saves the deep place
    assert_eq!(h.emu.activity(), "library");
}

/// Drop the decoded block cache and its marker but keep reading progress —
/// what a `CACHE_FORMAT` bump does to every book at once.
fn wipe_cache(store: &MemoryStorage) {
    for path in store.paths() {
        if path.starts_with("/ferris/cache") {
            store.delete(&path);
        }
    }
}

#[test]
fn fresh_open_paging_turns_stay_within_the_storage_budget() {
    let store = MemoryStorage::new();
    store.seed("/book.epub", &multi_section_epub());

    let mut h = BudgetEmu::boot(store);
    h.press_within(Button::Confirm, OPEN, "fresh open");
    assert_eq!(h.emu.activity(), "reader");
    assert!(
        h.emu.has_background_work(),
        "decode continues in background"
    );

    // Page around while the decode is still running, interleaving a few
    // background slices like the device loop does; run past the decoded edge
    // (Next parks at the edge) and back to the first page (Prev goes inert).
    for i in 0..10 {
        h.press_within(Button::Down, TURN, &format!("mid-decode Next {i}"));
        h.emu.step_background();
    }
    for i in 0..12 {
        h.press_within(Button::Up, TURN, &format!("mid-decode Prev {i}"));
    }
    h.press_within(Button::Back, TURN, "exit mid-decode");
    assert_eq!(h.emu.activity(), "library");

    // Fully decoded: the same presses, now over the complete cache.
    h.press_within(Button::Confirm, OPEN, "reopen mid-decode");
    h.emu.run_background_to_idle();
    for i in 0..10 {
        h.press_within(Button::Down, TURN, &format!("decoded Next {i}"));
    }
    for i in 0..10 {
        h.press_within(Button::Up, TURN, &format!("decoded Prev {i}"));
    }
    h.press_within(Button::Back, TURN, "exit decoded");
}

#[test]
fn cold_deep_resume_turns_stay_within_the_storage_budget() {
    let store = MemoryStorage::new();
    store.seed("/book.epub", &multi_section_epub());
    read_deep_and_close(&store);
    wipe_cache(&store);

    // Cold open with a deep saved place: the restore decodes the place's
    // section out of order — one section, never the whole prefix.
    let mut h = BudgetEmu::boot(store);
    h.press_within(Button::Confirm, OPEN, "cold deep open");
    assert_eq!(h.emu.activity(), "reader");
    assert!(
        h.emu.has_background_work(),
        "backfill continues in background"
    );

    // The first Prev after a deep resume rebuilds page history — bounded by
    // design (~30 pages of reads), the turn that froze for minutes when it
    // was not.
    h.press_within(Button::Up, TURN, "first Prev after deep resume");
    h.press_within(Button::Up, TURN, "second Prev after deep resume");
    h.press_within(Button::Down, TURN, "Next after deep resume");
    h.press_within(Button::Down, TURN, "second Next after deep resume");
    h.press_within(Button::Back, TURN, "exit mid-restore");
    assert_eq!(h.emu.activity(), "library");
}

#[test]
fn complete_cache_without_a_page_map_turns_stay_within_the_storage_budget() {
    let store = MemoryStorage::new();
    store.seed("/book.epub", &multi_section_epub());
    read_deep_and_close(&store);
    // Complete block cache, deep saved place, but no page-map: the off-map
    // fallback must seek, not re-paginate the book at open.
    for path in store.paths() {
        if path.ends_with("/pages.idx") {
            store.delete(&path);
        }
    }

    let mut h = BudgetEmu::boot(store);
    h.press_within(Button::Confirm, OPEN, "open without page-map");
    assert_eq!(h.emu.activity(), "reader");

    h.press_within(Button::Up, TURN, "first Prev without page-map");
    h.press_within(Button::Down, TURN, "Next without page-map");
    h.press_within(Button::Back, TURN, "exit without page-map");
    assert_eq!(h.emu.activity(), "library");
}

/// Once the book is fully decoded and the background prefetch has warmed the
/// neighbouring pages, a page turn opens **no** `.fim` image files — on device
/// every image open is two FAT walks (~450 ms each measured), which made
/// turning onto an equation-dense page take a second. The pixels must arrive
/// via the off-turn prefetch slice, and the pages must still actually show
/// their images (zero opens with a placeholder would be a hollow pass).
#[test]
fn turning_onto_a_prefetched_image_page_opens_no_image_files() {
    use ferris_core::render::Element;

    // Short sections, an image leading each: every page carries at least one
    // image, so every turn would cost image opens without the prefetch.
    let tone = common::four_tone_png(44, 28);
    let filler = format!("<p>{}</p>", "A few lines of prose. ".repeat(10));
    let sections: Vec<(String, String)> = (0..6)
        .map(|i| (format!("S{i}"), format!("<img src=\"eq{i}.png\"/>{filler}")))
        .collect();
    let images: Vec<(String, &[u8])> = (0..6)
        .map(|i| (format!("eq{i}.png"), tone.as_slice()))
        .collect();
    let section_refs: Vec<(&str, &str)> = sections
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    let image_refs: Vec<(&str, &[u8])> = images.iter().map(|(n, b)| (n.as_str(), *b)).collect();
    let store = MemoryStorage::new();
    store.seed(
        "/book.epub",
        &common::epub_bytes_with_images(&section_refs, &image_refs),
    );

    let mut h = BudgetEmu::boot(store);
    h.emu.press(Button::Confirm);
    assert_eq!(h.emu.activity(), "reader");
    h.emu.run_background_to_idle(); // decode + page-map + neighbour prefetch

    let mut image_pages = 0;
    for i in 0..4 {
        h.take();
        h.emu.press(Button::Down);
        let used = h.take();
        assert_eq!(
            used.fim_opens, 0,
            "Next {i}: the turn re-opened image files instead of using the prefetch"
        );
        let page_images: Vec<bool> = h
            .emu
            .scene()
            .iter()
            .filter_map(|e| match e {
                Element::Image { data, .. } => Some(!data.is_missing()),
                _ => None,
            })
            .collect();
        if !page_images.is_empty() {
            image_pages += 1;
        }
        assert!(
            page_images.iter().all(|&loaded| loaded),
            "Next {i}: an image drew as a placeholder — prefetch never loaded it"
        );
        // The off-turn slice that warms the new neighbours (what the device
        // loop runs while the reader looks at the page).
        h.emu.run_background_to_idle();
    }
    assert!(
        image_pages >= 2,
        "fixture must actually page through image pages (saw {image_pages})"
    );

    // Prev at the same cadence: the prefetch peeks must not have wiped the
    // pager's Prev history — each Prev here is an O(1) history pop plus
    // already-prefetched pixels, so it opens no paths at all. A regression
    // to seek-based peeking makes every Prev pay the bounded history
    // rebuild (marker + section `len` probes, each a FAT scan on device).
    for i in 0..3 {
        h.take();
        h.emu.press(Button::Up);
        let used = h.take();
        assert_eq!(
            used.fim_opens, 0,
            "Prev {i}: the turn re-opened image files instead of using the prefetch"
        );
        assert!(
            used.opens <= 2,
            "Prev {i}: {} path-opens — the prefetch wiped the Prev history \
             and the press paid the rebuild",
            used.opens
        );
        let all_loaded = h.emu.scene().iter().all(|e| match e {
            Element::Image { data, .. } => !data.is_missing(),
            _ => true,
        });
        assert!(
            all_loaded,
            "Prev {i}: an image drew as a placeholder — prefetch never loaded it"
        );
        h.emu.run_background_to_idle();
    }
}

#[test]
fn reopen_with_a_leftover_out_of_order_run_and_no_place_stays_within_the_storage_budget() {
    let store = MemoryStorage::new();
    store.seed("/book.epub", &multi_section_epub());
    read_deep_and_close(&store);
    wipe_cache(&store);

    // Start a cold deep restore (marker now records an out-of-order run) and
    // close before it finishes.
    {
        let mut h = BudgetEmu::boot(store.clone());
        h.emu.press(Button::Confirm);
        assert_eq!(h.emu.activity(), "reader");
        assert!(h.emu.has_background_work(), "restore is mid-flight");
        h.emu.press(Button::Back);
    }
    // Forget the saved place: the reopen must schedule the backfill in the
    // background, not decode the rest of the book inside the open.
    store.delete(PROGRESS_PATH);

    let mut h = BudgetEmu::boot(store);
    h.press_within(Button::Confirm, OPEN, "reopen with leftover run, no place");
    assert_eq!(h.emu.activity(), "reader");
    h.press_within(Button::Down, TURN, "Next after leftover-run reopen");
    h.press_within(Button::Back, TURN, "exit after leftover-run reopen");
}
