//! A persisted **page-map**: the list of page-start [`Position`]s for a book at
//! one geometry and font size, cached on storage so re-opening a book read far
//! into resumes at once.
//!
//! Without it, [`Pager::resume`] rebuilds the Prev history by re-laying every
//! page from the start of the book to the saved place — `O(pages)` of SD reads,
//! seconds on a long book. The boundaries never move for a given
//! (content, width, height, font), so they are worth computing once and keeping:
//! this module builds the full list in the background after a book finishes
//! decoding ([`MapBuilder`]), persists it next to the block cache, and hands it
//! back on the next open so [`Pager::resume_from_starts`] can seed the history
//! without any re-layout.
//!
//! **Validity.** The map lives in the book's cache directory (keyed by the EPUB's
//! path and length), and its header stamps the [`CACHE_FORMAT`], the reading font
//! size, the page geometry, and the block cache's generation. A load that
//! disagrees on any of these — a re-decode under a new format, a font-size
//! change, a card moved between devices, or a cache rewritten by the
//! disable-cache iteration workflow — is rejected, and the reader rebuilds a
//! fresh map for how it is now reading. So a stale map can never mis-resume; at
//! worst it is ignored and regenerated.
//!
//! [`CACHE_FORMAT`]: super::CACHE_FORMAT
//! [`Pager::resume`]: crate::doc::paginate::Pager::resume
//! [`Pager::resume_from_starts`]: crate::doc::paginate::Pager::resume_from_starts

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use super::coro::{Io, Polled, StepMachine};
use super::CACHE_FORMAT;
use crate::doc::paginate::Pager;
use crate::doc::structured::SectionedDocument;
use crate::doc::Position;
use crate::typography::Font;

/// On-disk layout version of the page-map file. Bump on any change to the header
/// or entry encoding below, **or to anything pagination measures** — the map
/// records page starts, so a text-metric change strands header-valid maps with
/// boundaries the current wrap would never produce. Independent of
/// [`CACHE_FORMAT`] (the block cache), which the header also stamps. (v1 had no
/// cache-length stamp; a v1 map could go stale undetected when the block cache
/// was re-decoded by different code under the same `CACHE_FORMAT` — the
/// disable-cache decoder-iteration workflow — and then mis-resume. v2 maps
/// predate the reading-face supplement fonts: General Punctuation and Greek
/// measured 0 at wrap time, so any book carrying them paginated differently.
/// v3 maps store flat global byte offsets; v4 positions are section-encoded
/// (see [`crate::doc::structured::SECTION_POS_TAG`]), so a v3 map's starts
/// address nothing under the current documents and it must rebuild. v4 maps
/// validated the cache by statting every section file; v5 uses the generation
/// already persisted in the completion marker instead.)
const PAGEMAP_FORMAT: u8 = 5;

/// Fixed header size: two format bytes, the font-size index, a reserved byte, the
/// two `u16` geometry fields, the `u32` entry count, and the `u32` block-cache
/// generation the map was built from.
const HEADER_BYTES: usize = 1 + 1 + 1 + 1 + 2 + 2 + 4 + 4;

/// Bytes per page-start entry: a `u64` block offset and a `u32` within-block
/// offset, little-endian.
const ENTRY_BYTES: usize = 8 + 4;

/// Most page starts a map holds. A cap so building never grows an unbounded
/// vector on the device: ~2500-page books fit; anything longer skips the map and
/// keeps the (correct, slower) plain resume.
///
/// ponytail: in-RAM build bounded here (~49 KB at the cap, under the decode-time
/// deflate peak). Stream entries to the file in chunks if books past this ever
/// need mapping.
const MAX_MAP_PAGES: usize = 4096;

/// Page starts advanced per background build step — bounded so a build slice
/// stays short and input keeps flowing, the same interleaving the decode uses.
const PAGES_PER_STEP: usize = 8;

/// The (geometry, font) key a map is valid for. A load whose stored key differs
/// from the reader's current one is rejected — the boundaries would be wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapKey {
    pub content_width: u16,
    pub page_height: u16,
    /// The reading size, as [`ReadSize::index`](crate::typography::ReadSize::index).
    pub font_size: u8,
}

/// A loaded page-map: every page start of the book, in reading order.
pub struct PageMap {
    starts: Vec<Position>,
}

impl PageMap {
    /// Load and validate the map for `cache_dir`/`marker` under `key`. `None` if
    /// the file is missing, unreadable, malformed, or stamped for a different
    /// format, font size, geometry, or **cache generation** — the page starts
    /// are byte offsets into the decoded block cache, so a map built from a
    /// cache whose bytes have since been rewritten differently would resume
    /// onto shifted, wrong pages and then persist that wrong place as the
    /// bookmark. In every reject case the caller rebuilds.
    #[must_use]
    pub fn load(
        cache_dir: &str,
        marker: &str,
        key: MapKey,
        storage: &mut dyn Storage,
    ) -> Option<PageMap> {
        crate::profile_scope!("pagemap.load");
        let path = map_path(cache_dir);
        let len = storage.len(&path).ok()?;
        // A sane ceiling: a full header plus the entry cap. Anything larger is
        // foreign and rejected rather than allocated for.
        let max = HEADER_BYTES + MAX_MAP_PAGES * ENTRY_BYTES;
        if len < HEADER_BYTES as u64 || len > max as u64 {
            return None;
        }
        let mut buf = Vec::new();
        buf.try_reserve(len as usize).ok()?;
        buf.resize(len as usize, 0);
        let n = storage.read_file(&path, &mut buf).ok()?;
        let bytes = buf.get(..n)?;

        if *bytes.first()? != PAGEMAP_FORMAT || *bytes.get(1)? != CACHE_FORMAT {
            return None;
        }
        if *bytes.get(2)? != key.font_size {
            return None;
        }
        if u16_at(bytes, 4)? != key.content_width || u16_at(bytes, 6)? != key.page_height {
            return None;
        }
        let count = u32_at(bytes, 8)? as usize;
        if count > MAX_MAP_PAGES {
            // More entries than a build ever writes: corrupt or foreign. Rejecting
            // here also keeps `count * ENTRY_BYTES` below from overflowing `usize`
            // on the 32-bit device.
            return None;
        }
        let state = super::read_cache_state(marker, storage);
        if state.complete < state.total
            || state.generation == 0
            || u32_at(bytes, 12)? != state.generation
        {
            return None; // incomplete or rewritten since the map was built
        }
        let entries = bytes.get(HEADER_BYTES..HEADER_BYTES + count * ENTRY_BYTES)?;

        let mut starts = Vec::new();
        starts.try_reserve(count).ok()?;
        for chunk in entries.chunks_exact(ENTRY_BYTES) {
            let block = u64_at(chunk, 0)?;
            let within = u32_at(chunk, 8)?;
            starts.push(Position { block, within });
        }
        Some(PageMap { starts })
    }

    /// The page starts, in reading order — seed for
    /// [`Pager::resume_from_starts`](crate::doc::paginate::Pager::resume_from_starts).
    #[must_use]
    pub fn starts(&self) -> &[Position] {
        &self.starts
    }
}

/// Serialise `starts` under `key` and write the map for `cache_dir`/`marker`,
/// replacing any existing one. Called once, when a background [`MapBuilder`]
/// completes — the block cache is fully decoded at that point.
pub fn save(
    cache_dir: &str,
    marker: &str,
    key: MapKey,
    starts: &[Position],
    storage: &mut dyn Storage,
) -> Result<(), StorageError> {
    let count = starts.len().min(u32::MAX as usize);
    let mut out = Vec::new();
    // Best-effort reservation; a failure just falls through to the writes, which
    // report their own storage error.
    let _ = out.try_reserve(HEADER_BYTES + count * ENTRY_BYTES);
    out.push(PAGEMAP_FORMAT);
    out.push(CACHE_FORMAT);
    out.push(key.font_size);
    out.push(0); // reserved
    out.extend_from_slice(&key.content_width.to_le_bytes());
    out.extend_from_slice(&key.page_height.to_le_bytes());
    out.extend_from_slice(&(count as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // token filled after entries
    for start in starts.iter().take(count) {
        out.extend_from_slice(&start.block.to_le_bytes());
        out.extend_from_slice(&start.within.to_le_bytes());
    }
    let generation = super::fnv32(&out) | 1; // zero means "cache changing"
    out.get_mut(12..16)
        .ok_or(StorageError::Io)?
        .copy_from_slice(&generation.to_le_bytes());
    storage.write_file(&map_path(cache_dir), &out)?;
    super::stamp_page_map_generation(marker, generation, storage)
}

/// Builds a book's page-map in the background: pages a private [`Pager`] over the
/// (fully decoded) block cache from start to end, recording each page start, a
/// bounded slice per [`step`](MapBuilder::step). Independent of the reader's own
/// pager, so it never disturbs the visible page.
///
/// The build itself is the [`run_map`] `async fn`, driven one slice per `step`
/// by a [`StepMachine`] — the same shape as the block-cache decode (see
/// [`super::Builder`]).
pub struct MapBuilder {
    machine: StepMachine<(), MapOutcome>,
    /// The finished build, once `step` has returned `true`.
    outcome: Option<MapOutcome>,
}

/// What a finished [`run_map`] hands back: the collected page starts, and
/// whether they cover the whole book (only then is the map worth persisting).
struct MapOutcome {
    starts: Vec<Position>,
    complete: bool,
}

impl MapBuilder {
    /// Start a build over the section cache at `cache_dir`/`marker`, at the given
    /// geometry and reading `body_font` — the exact parameters the reader's pager
    /// uses, so the boundaries match. `None` if the initial page-start vector
    /// can't be allocated.
    #[must_use]
    pub fn new(
        cache_dir: String,
        marker: String,
        content_width: u32,
        page_height: u32,
        body_font: Font,
        storage: &mut dyn Storage,
        env: impl crate::book::DecodeEnv,
    ) -> Option<MapBuilder> {
        let doc = Box::new(SectionedDocument::new(cache_dir, marker, storage));
        let pager = Pager::open(doc, content_width, page_height, body_font, storage);
        // A read failure laying out the very first page: don't start a build that
        // would only ever record a broken prefix.
        if pager.errored() {
            return None;
        }
        let mut starts = Vec::new();
        starts.try_reserve(PAGES_PER_STEP).ok()?;
        starts.push(pager.position()); // the first page
        Self::from_pager(pager, starts, env)
    }

    /// Wrap an already-open pager (and the page starts collected so far) in a
    /// build machine — the tail of [`new`](MapBuilder::new), separate so tests
    /// can drive a custom pager. `None` when the heap cannot hold the machine
    /// (the map is an accelerator; no map just means a slower next open).
    fn from_pager(
        pager: Pager,
        starts: Vec<Position>,
        env: impl crate::book::DecodeEnv,
    ) -> Option<MapBuilder> {
        Some(MapBuilder {
            machine: StepMachine::new(move |io| run_map(io, env, pager, starts))?,
            outcome: None,
        })
    }

    /// Advance the build by [`PAGES_PER_STEP`] pages. Returns whether the build has
    /// finished (reached the end of the book, overflowed the page cap, or hit a
    /// read error).
    /// [`step`](MapBuilder::step) with a real waker (the decode task's entry).
    pub fn poll_step(&mut self, cx: &mut core::task::Context<'_>) -> core::task::Poll<bool> {
        crate::profile_scope!("pagemap.poll");
        match self.machine.poll_slice(cx) {
            core::task::Poll::Ready(polled) => core::task::Poll::Ready(self.absorb(polled)),
            core::task::Poll::Pending => core::task::Poll::Pending,
        }
    }

    pub fn step(&mut self) -> bool {
        let polled = self.machine.step();
        self.absorb(polled)
    }

    fn absorb(&mut self, polled: Polled<(), MapOutcome>) -> bool {
        match polled {
            Polled::Yielded(()) => false,
            Polled::Done(outcome) => {
                self.outcome = Some(outcome);
                true
            }
            Polled::Idle => true,
        }
    }

    /// Whether the build finished with a full, correct map (reached the end within
    /// the cap, with no read error) — only then is it worth persisting.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.outcome
            .as_ref()
            .is_some_and(|outcome| outcome.complete)
    }

    /// The collected page starts. Empty until [`step`](MapBuilder::step) has
    /// returned `true` (the callers only read them then).
    #[must_use]
    pub fn starts(&self) -> &[Position] {
        self.outcome
            .as_ref()
            .map_or(&[], |outcome| outcome.starts.as_slice())
    }
}

/// The page-map build: record each page start until the end of the book, one
/// [`PAGES_PER_STEP`] slice per [`MapBuilder::step`]. An abandoned build
/// (overflow past [`MAX_MAP_PAGES`], a read error mid-book) still returns its
/// starts, flagged incomplete — a partial map would mis-resume, so only a
/// complete one is ever persisted.
async fn run_map<E: crate::book::DecodeEnv>(
    io: Io<()>,
    env: E,
    mut pager: Pager,
    mut starts: Vec<Position>,
) -> MapOutcome {
    use crate::book::DecodeGuard as _;
    loop {
        for _ in 0..PAGES_PER_STEP {
            let advanced = {
                let mut g = env.lock().await;
                let (storage, _pool) = g.sync_parts();
                pager.next_page(storage)
            };
            if !advanced {
                // End of the book — unless a read error ended the layout early,
                // in which case the map is only a truncated prefix.
                let complete = !pager.errored();
                return MapOutcome { starts, complete };
            }
            if pager.errored() {
                // The page turned but its layout hit a read error mid-block: the
                // start just reached is unreliable, so abandon the build.
                return MapOutcome {
                    starts,
                    complete: false,
                };
            }
            if starts.try_reserve(1).is_err() || starts.len() >= MAX_MAP_PAGES {
                // Overflowed the page cap: a partial map would mis-resume past
                // it, so the map is abandoned, leaving the plain resume.
                return MapOutcome {
                    starts,
                    complete: false,
                };
            }
            starts.push(pager.position());
        }
        io.pause(()).await;
    }
}

/// The page-map file path within a book's cache directory.
fn map_path(cache_dir: &str) -> String {
    let mut s = String::from(cache_dir);
    s.push_str("/pages.idx");
    s
}

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    match b.get(i..i + 2) {
        Some(&[a, c]) => Some(u16::from_le_bytes([a, c])),
        _ => None,
    }
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    match b.get(i..i + 4) {
        Some(&[a, c, d, e]) => Some(u32::from_le_bytes([a, c, d, e])),
        _ => None,
    }
}

fn u64_at(b: &[u8], i: usize) -> Option<u64> {
    match b.get(i..i + 8) {
        Some(&[a, c, d, e, f, g, h, j]) => Some(u64::from_le_bytes([a, c, d, e, f, g, h, j])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;
    use std::vec::Vec;

    use super::*;
    use crate::test_support::MemStorage;

    const KEY: MapKey = MapKey {
        content_width: 480,
        page_height: 700,
        font_size: 2,
    };

    fn positions(blocks: &[u64]) -> Vec<Position> {
        blocks
            .iter()
            .map(|&block| Position { block, within: 0 })
            .collect()
    }

    fn map_storage() -> MemStorage {
        let mut storage = MemStorage::default();
        storage.seed(
            "/cache/x.don",
            std::format!("{CACHE_FORMAT} 1 1 g0").as_bytes(),
        );
        storage
    }

    #[test]
    fn save_then_load_roundtrips_the_page_starts() {
        let mut storage = map_storage();
        let starts = positions(&[0, 100, 250, 4000]);
        save("/cache/x", "/cache/x.don", KEY, &starts, &mut storage).expect("save");

        let map = PageMap::load("/cache/x", "/cache/x.don", KEY, &mut storage).expect("load");
        assert_eq!(map.starts(), starts.as_slice());
    }

    #[test]
    fn load_rejects_a_different_font_size() {
        let mut storage = map_storage();
        save(
            "/cache/x",
            "/cache/x.don",
            KEY,
            &positions(&[0, 100]),
            &mut storage,
        )
        .expect("save");

        let other = MapKey {
            font_size: 3,
            ..KEY
        };
        assert!(
            PageMap::load("/cache/x", "/cache/x.don", other, &mut storage).is_none(),
            "a map for another size must not be reused"
        );
    }

    #[test]
    fn load_rejects_different_geometry() {
        let mut storage = map_storage();
        save(
            "/cache/x",
            "/cache/x.don",
            KEY,
            &positions(&[0, 100]),
            &mut storage,
        )
        .expect("save");

        let taller = MapKey {
            page_height: 900,
            ..KEY
        };
        assert!(PageMap::load("/cache/x", "/cache/x.don", taller, &mut storage).is_none());
        let wider = MapKey {
            content_width: 600,
            ..KEY
        };
        assert!(PageMap::load("/cache/x", "/cache/x.don", wider, &mut storage).is_none());
    }

    #[test]
    fn load_rejects_a_stale_pagemap_format() {
        let mut storage = map_storage();
        save(
            "/cache/x",
            "/cache/x.don",
            KEY,
            &positions(&[0, 100]),
            &mut storage,
        )
        .expect("save");
        // Corrupt the leading format byte to an older version.
        if let Some(bytes) = storage.files.get_mut(&map_path("/cache/x")) {
            if let Some(first) = bytes.first_mut() {
                *first = PAGEMAP_FORMAT.wrapping_sub(1);
            }
        }
        assert!(PageMap::load("/cache/x", "/cache/x.don", KEY, &mut storage).is_none());
    }

    #[test]
    fn load_is_none_when_missing() {
        let mut storage = map_storage();
        assert!(PageMap::load("/cache/none", "/cache/none.don", KEY, &mut storage).is_none());
    }

    #[test]
    fn load_rejects_a_map_built_from_a_rewritten_cache() {
        // Regression (seen on device): a map built against one decode of the
        // block cache, then the cache re-decoded by *different* code under the
        // same CACHE_FORMAT (the disable-cache iteration workflow) — the map's
        // byte-offset page starts now point at shifted content, and resuming
        // through it landed on wrong pages and re-saved the wrong bookmark. The
        // stamped cache generation must catch the rewrite and reject the map
        // without statting every section.
        let mut storage = MemStorage::default();
        let marker = std::format!("{CACHE_FORMAT} 2 2 g7");
        storage.seed("/cache/x.don", marker.as_bytes());
        save(
            "/cache/x",
            "/cache/x.don",
            KEY,
            &positions(&[0, 90]),
            &mut storage,
        )
        .expect("save");
        assert!(
            PageMap::load("/cache/x", "/cache/x.don", KEY, &mut storage).is_some(),
            "an untouched cache still loads"
        );

        // The "decoder iteration" starts a new cache generation.
        let generation = super::super::read_cache_state("/cache/x.don", &mut storage).generation;
        storage.seed(
            "/cache/x.don",
            std::format!("{CACHE_FORMAT} 2 2 g{}", generation.wrapping_add(1)).as_bytes(),
        );
        assert!(
            PageMap::load("/cache/x", "/cache/x.don", KEY, &mut storage).is_none(),
            "a rewritten cache must invalidate the persisted map"
        );
    }

    #[test]
    fn load_rejects_an_unstamped_cache() {
        let mut storage = map_storage();
        save(
            "/cache/x",
            "/cache/x.don",
            KEY,
            &positions(&[0, 90]),
            &mut storage,
        )
        .expect("save");

        storage.seed(
            "/cache/x.don",
            std::format!("{CACHE_FORMAT} 1 1 g0").as_bytes(),
        );
        assert!(PageMap::load("/cache/x", "/cache/x.don", KEY, &mut storage).is_none());
    }

    #[test]
    fn mid_block_within_offsets_survive_a_roundtrip() {
        let mut storage = map_storage();
        let starts = std::vec![
            Position {
                block: 0,
                within: 0
            },
            Position {
                block: 512,
                within: 37,
            },
        ];
        save("/cache/x", "/cache/x.don", KEY, &starts, &mut storage).expect("save");
        let map = PageMap::load("/cache/x", "/cache/x.don", KEY, &mut storage).expect("load");
        assert_eq!(map.starts(), starts.as_slice());
    }

    #[test]
    fn builder_records_the_same_page_starts_a_reader_would_page_through() {
        use crate::doc::paginate::Pager;
        use crate::doc::text::TextDocument;

        // Build a plain-text cache big enough to span several pages.
        let body: std::string::String = (0..60)
            .map(|i| std::format!("Paragraph {i} with a handful of words to wrap.\n\n"))
            .collect();
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        storage.with_sync(|s, _| s.seed("/b.txt", body.as_bytes()));
        let env = storage.clone();

        // The truth: page starts by paging a normal pager to the end.
        let width = 200;
        let height = 6 * Font::Body.line_advance();
        let mut truth = Pager::open(
            Box::new(TextDocument::new("/b.txt".to_string())),
            width,
            height,
            Font::Body,
            &mut storage,
        );
        let mut expected = std::vec![truth.position()];
        while truth.next_page(&mut storage) {
            expected.push(truth.position());
        }

        // The builder, driven over the same file, must record exactly those.
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let pager = Pager::open(doc, width, height, Font::Body, &mut storage);
        let mut builder =
            MapBuilder::from_pager(pager, std::vec![Position::default()], env.clone())
                .expect("test heap holds the machine");
        while !builder.step() {}
        assert!(builder.is_complete(), "a small book maps fully");
        assert_eq!(builder.starts(), expected.as_slice());
    }

    /// A [`Storage`] that serves the first `reads_left` `read_at` calls from an
    /// inner store, then fails every read — the "card pulled mid-build" case.
    struct FlakyStorage {
        inner: MemStorage,
        reads_left: usize,
        section_len_calls: usize,
    }

    impl ferris_hal::Storage for FlakyStorage {
        fn read_dir(
            &mut self,
            path: &str,
            visit: &mut dyn FnMut(ferris_hal::DirEntry<'_>),
        ) -> Result<(), StorageError> {
            self.inner.read_dir(path, visit)
        }
        fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
            self.inner.read_file(path, buf)
        }
        fn read_at(
            &mut self,
            path: &str,
            offset: u64,
            buf: &mut [u8],
        ) -> Result<usize, StorageError> {
            let Some(left) = self.reads_left.checked_sub(1) else {
                return Err(StorageError::Io);
            };
            self.reads_left = left;
            self.inner.read_at(path, offset, buf)
        }
        fn len(&mut self, path: &str) -> Result<u64, StorageError> {
            if path.ends_with(".fbk") {
                self.section_len_calls += 1;
            }
            self.inner.len(path)
        }
        fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
            self.inner.write_file(path, bytes)
        }
        fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
            self.inner.append_file(path, bytes)
        }
        fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
            self.inner.create_dir(path)
        }
        fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
            self.inner.remove_file(path)
        }
        fn exists(&mut self, path: &str) -> bool {
            self.inner.exists(path)
        }
    }

    #[test]
    fn load_does_not_stat_section_files() {
        let mut inner = MemStorage::default();
        inner.seed(
            "/cache/x.don",
            std::format!("{CACHE_FORMAT} 2 2 g3").as_bytes(),
        );
        save(
            "/cache/x",
            "/cache/x.don",
            KEY,
            &positions(&[0, 100]),
            &mut inner,
        )
        .expect("save");
        let mut storage = FlakyStorage {
            inner,
            reads_left: usize::MAX,
            section_len_calls: 0,
        };

        assert!(PageMap::load("/cache/x", "/cache/x.don", KEY, &mut storage).is_some());
        assert_eq!(storage.section_len_calls, 0);
    }

    #[test]
    fn a_build_interrupted_by_a_read_error_is_not_complete() {
        use crate::doc::paginate::Pager;
        use crate::doc::text::TextDocument;

        // A book of several pages, then a store that starts failing reads partway
        // through the build (the SD card pulled). The builder must finish "done"
        // but *not* complete, so the reader never persists the truncated prefix as
        // a full map (which would load fine forever and never rebuild).
        let body: std::string::String = (0..60)
            .map(|i| std::format!("Paragraph {i} with a handful of words to wrap.\n\n"))
            .collect();
        let mut inner = MemStorage::default();
        inner.seed("/b.txt", body.as_bytes());
        // Enough reads to lay out the first page (via Pager::open) and a few build
        // steps, then the card "vanishes" mid-build.
        let mut storage = crate::book::SyncEnv::new(FlakyStorage {
            inner,
            reads_left: 20,
            section_len_calls: 0,
        });
        let env = storage.clone();

        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let pager = Pager::open(
            doc,
            200,
            6 * Font::Body.line_advance(),
            Font::Body,
            &mut storage,
        );
        let mut builder =
            MapBuilder::from_pager(pager, std::vec![Position::default()], env.clone())
                .expect("test heap holds the machine");
        let mut guard = 0;
        while !builder.step() {
            guard += 1;
            assert!(guard < 10_000, "build must terminate on error");
        }
        assert!(
            builder.starts().len() > 1,
            "the build should have recorded some pages before the error (a real \
             mid-build interruption, not a failure to even open)"
        );
        assert!(
            !builder.is_complete(),
            "an error-truncated build must not be persisted as complete"
        );
    }
}
