//! Turning book files into the block records the reader pages.
//!
//! The reader understands one thing: a [`Document`](crate::doc::Document) — a
//! stream of blocks it pages one at a time, never holding a whole book in RAM.
//! A `.txt` is one such document; this module is the bridge for richer formats —
//! currently EPUB — decoding a book into a structured block cache on storage
//! ([`crate::doc::structured`]), which the reader pages through a
//! [`SectionedDocument`](crate::doc::structured::SectionedDocument).
//!
//! **Incremental & resumable.** The cache is one file *per spine section*
//! (`<CACHE_DIR>/<key>/N.fbk`), built in spine order. [`open_epub`] decodes
//! nothing itself — it opens the archive and hands back a [`Builder`]; the
//! reader drives [`Builder::step`] one bounded slice at a time in the
//! background, revealing the first page within the first few slices and the
//! rest while the user reads, so no event turn ever blocks on a decode. A
//! per-section file is atomic (rewritten whole), so closing mid-decode simply
//! stops — the next open resumes from the completion marker's section count,
//! re-decoding at most the one section that was in flight.
//!
//! All parsing (ZIP, XHTML, the OPF spine) lives here and in [`epub`]; rendering
//! stays entirely in the reader, which is unaware EPUB exists.

mod builder;
mod coro;
mod epub;
#[cfg(test)]
pub(crate) use epub::tests::build_epub as build_test_epub;
#[cfg(test)]
pub(crate) use epub::tests::{count_allocations, with_refused_layout, with_refused_next};
pub mod image;
mod inflate;

use builder::BuildPlan;
pub use builder::{Builder, RestoreWindow, Step};
pub use inflate::InflatePool;
pub mod pagemap;

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;

/// Whether a bounded worker has more slices to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    More,
    Done,
}

const _: () = assert!(core::mem::size_of::<StepState>() == core::mem::size_of::<bool>());

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use core::future::Future;
use core::task::{Context, Poll, Waker};

use ferris_hal::{AsyncStorage, Storage, StorageError};

use crate::doc::structured::{self, SectionOffset};
use crate::doc::Position;

/// Allocate and initialize the final `Box` in one fallible operation.
#[inline(always)]
pub(crate) fn try_boxed<T>(value: T) -> Option<Box<T>> {
    let boxed = allocator_api2::boxed::Box::try_new(value).ok()?;
    let ptr = allocator_api2::boxed::Box::into_raw(boxed);
    // SAFETY: allocator-api2's `Global` and alloc's `Box` use the same global
    // allocator and `Layout<T>`; ownership transfers through the raw pointer.
    Some(unsafe { Box::from_raw(ptr) })
}

/// Allocate the final `Box` before constructing a large value into it.
#[inline(always)]
pub(crate) fn try_boxed_with<T>(init: impl FnOnce() -> T) -> Option<Box<T>> {
    let mut boxed = allocator_api2::boxed::Box::<T>::try_new_uninit().ok()?;
    // SAFETY: the allocation has `Layout<T>` and `init` writes its one value
    // before the box is assumed initialized. Ownership then transfers between
    // two global-allocator boxes through the raw pointer.
    unsafe {
        boxed.as_mut_ptr().write(init());
        let ptr = allocator_api2::boxed::Box::into_raw(boxed.assume_init());
        Some(Box::from_raw(ptr))
    }
}

/// Drive an **always-ready** future to completion synchronously — the bridge
/// for sync callers (the UI-turn open path, idle backfill, host tests) into
/// the async pipeline fns. Sound only for sync-backed storage (the blanket
/// [`ferris_hal::AsyncStorage`] impl never suspends); passing a genuinely
/// async backend through a sync path is a wiring bug this traps.
pub(crate) fn drive<F: Future>(f: F) -> F::Output {
    let mut f = core::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    match f.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => unreachable!("sync-backed storage future suspended"),
    }
}

/// The environment a decode machine captures at construction (#41): how the
/// pipeline's futures reach **storage and the inflate pool** across
/// suspensions. One lock guards both — a future locks per op-scope, holds
/// the guard across that op's awaits only, and never across a slice
/// boundary, so the UI's own storage access waits at most one op-scope, not
/// one slice. Bundling the pool under the same lock is what makes the
/// firmware deadlock-free by construction: there is exactly one lock, and
/// every party `await`s it (nobody spin-blocks the executor for something
/// another task holds).
///
/// Two families implement it: [`SyncEnv`] (host/emulator — an immediate
/// `RefCell` borrow over the same `MemStorage` the harness drives, keeping
/// tests deterministic) and the firmware's mutex-backed env over its async
/// SD stack.
pub trait DecodeEnv: Clone + 'static {
    type Stor: AsyncStorage + ?Sized;
    type Guard<'a>: DecodeGuard<Stor = Self::Stor>
    where
        Self: 'a;
    #[allow(async_fn_in_trait)]
    async fn lock(&self) -> Self::Guard<'_>;
}

/// One held decode environment: the storage backend and the session's
/// [`InflatePool`], borrowed together.
pub trait DecodeGuard {
    type Stor: AsyncStorage + ?Sized;
    fn parts(&mut self) -> (&mut Self::Stor, &mut InflatePool);
    /// The same storage as a **sync** `dyn Storage` view, for the image pixel
    /// decoders — they deliberately stay synchronous (their byte-readers
    /// touch storage hundreds of times a slice; async-ifying them would
    /// balloon every machine future), and both real backends carry a sync
    /// surface anyway (the host is sync-native, the firmware's async stack
    /// exposes a block-on shim over its own guard-held card).
    fn sync_parts(&mut self) -> (&mut dyn Storage, &mut InflatePool);
}

/// The object-safe face of a [`DecodeEnv`] for the activity layer: `dyn
/// Activity` dispatch cannot carry the env's generics, so machine
/// construction goes through this erased factory instead. It **never
/// locks** — it only clones the env into the machine futures (which lock
/// later, when polled) — so it is safe to call while the caller already
/// holds the env guard (the shell's normal state during a sync core call).
pub trait EnvFactory {
    /// [`open_epub`] with the factory's env captured into the build machine.
    fn open_epub(
        &self,
        epub_path: &str,
        storage: &mut dyn Storage,
        options: OpenOptions,
        pool: &mut InflatePool,
    ) -> Result<Prepared, EpubError>;

    /// [`pagemap::MapBuilder::new`] with the factory's env captured.
    #[allow(clippy::too_many_arguments)]
    fn map_builder(
        &self,
        cache_dir: String,
        marker: String,
        content_width: u32,
        page_height: u32,
        body_font: crate::typography::Font,
        storage: &mut dyn Storage,
    ) -> Option<pagemap::MapBuilder>;

    /// An owned clone for an activity to keep (the reader's decode-retry and
    /// page-map build run long after the constructing call returned).
    fn clone_box(&self) -> alloc::boxed::Box<dyn EnvFactory>;
}

impl<E: DecodeEnv> EnvFactory for E {
    fn open_epub(
        &self,
        epub_path: &str,
        storage: &mut dyn Storage,
        options: OpenOptions,
        pool: &mut InflatePool,
    ) -> Result<Prepared, EpubError> {
        open_epub(epub_path, storage, options, pool, self.clone())
    }

    fn map_builder(
        &self,
        cache_dir: String,
        marker: String,
        content_width: u32,
        page_height: u32,
        body_font: crate::typography::Font,
        storage: &mut dyn Storage,
    ) -> Option<pagemap::MapBuilder> {
        pagemap::MapBuilder::new(
            cache_dir,
            marker,
            content_width,
            page_height,
            body_font,
            storage,
            self.clone(),
        )
    }

    fn clone_box(&self) -> alloc::boxed::Box<dyn EnvFactory> {
        alloc::boxed::Box::new(self.clone())
    }
}

/// The host-side [`DecodeEnv`]: shared ownership of a sync storage plus the
/// pool, lent by immediate `RefCell` borrow. The harness holds a clone for
/// its own (sync) storage calls between slices; machines hold clones inside
/// their futures. Single-threaded by construction (`Rc`), like everything
/// host-side.
pub struct SyncEnv<S> {
    inner: alloc::rc::Rc<core::cell::RefCell<(S, InflatePool)>>,
}

impl<S> Clone for SyncEnv<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<S> SyncEnv<S> {
    pub fn new(storage: S) -> Self {
        Self {
            inner: alloc::rc::Rc::new(core::cell::RefCell::new((storage, InflatePool::new()))),
        }
    }

    /// Run `f` with the underlying storage and pool, synchronously — the
    /// harness/UI-side access for everything that isn't the pipeline.
    pub fn with_sync<T>(&self, f: impl FnOnce(&mut S, &mut InflatePool) -> T) -> T {
        let mut inner = self.inner.borrow_mut();
        let (storage, pool) = &mut *inner;
        f(storage, pool)
    }
}

impl<S: Storage + 'static> DecodeEnv for SyncEnv<S> {
    type Stor = S;
    type Guard<'a> = core::cell::RefMut<'a, (S, InflatePool)>;

    async fn lock(&self) -> Self::Guard<'_> {
        // Immediate: host machines only run inside a poll the harness
        // issues, and the harness never holds its borrow across one.
        self.inner.borrow_mut()
    }
}

impl<S: Storage + 'static> DecodeGuard for core::cell::RefMut<'_, (S, InflatePool)> {
    type Stor = S;

    fn parts(&mut self) -> (&mut S, &mut InflatePool) {
        let (storage, pool) = &mut **self;
        (storage, pool)
    }

    fn sync_parts(&mut self) -> (&mut dyn Storage, &mut InflatePool) {
        let (storage, pool) = &mut **self;
        (storage, pool)
    }
}

/// The harness side of [`SyncEnv`]: plain sync [`Storage`], so shells and
/// tests pass `&mut SyncEnv<..>` anywhere `&mut dyn Storage` is expected.
impl<S: Storage> Storage for SyncEnv<S> {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(ferris_hal::DirEntry<'_>),
    ) -> Result<(), StorageError> {
        self.inner.borrow_mut().0.read_dir(path, visit)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.inner.borrow_mut().0.read_file(path, buf)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.inner.borrow_mut().0.read_at(path, offset, buf)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        self.inner.borrow_mut().0.len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.inner.borrow_mut().0.write_file(path, bytes)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.inner.borrow_mut().0.append_file(path, bytes)
    }

    fn write_at(&mut self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.inner.borrow_mut().0.write_at(path, offset, bytes)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        self.inner.borrow_mut().0.create_dir(path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        self.inner.borrow_mut().0.remove_file(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        self.inner.borrow_mut().0.exists(path)
    }
}

use crate::state_paths::{CACHE_DIR, FERRIS_DIR};

pub use epub::{backfill_image, Backfill, BookMeta, EpubError, Toc, TocEntry, ZipError};

/// Load an EPUB table of contents on demand. Normal book opening never calls
/// this, so navigation support adds no archive I/O to TTFR.
pub fn load_toc(
    epub_path: &str,
    storage: &mut dyn Storage,
    pool: &mut InflatePool,
) -> Result<Toc, EpubError> {
    epub::read_toc(epub_path, storage, pool)
}

/// A prepared EPUB: where its block cache lives, plus the remaining background
/// decode work. `build` is `None` when the whole book is already cached (a
/// reused cache, or a book fully decoded during [`open_epub`]).
pub struct Prepared {
    /// Directory holding the per-section cache files (`<CACHE_DIR>/<key>`).
    pub cache_dir: String,
    /// The completion marker (`<CACHE_DIR>/<key>.don`), recording how many
    /// sections are decoded.
    pub marker: String,
    /// Same-format target fragment exposed while its canonical section rebuilds.
    pub(crate) fragment: Option<TargetFragment>,
    /// Resumable decoder for the not-yet-cached sections, or `None` if complete.
    pub build: Option<Builder>,
    /// Title/author from the OPF metadata — also persisted as the `.met`
    /// sidecar so list screens can label the book without opening it.
    pub meta: BookMeta,
}

/// Temporary record stream beginning at a saved section-local offset. It is
/// never recorded in the completion marker; only the constructing reader may
/// page it while the canonical section rebuilds in the background.
#[derive(Clone)]
pub(crate) struct TargetFragment {
    pub section: usize,
    pub start: u64,
    pub path: String,
}

/// Whether an EPUB open may reuse its existing cache.
#[derive(Clone, Copy)]
pub enum CachePolicy {
    /// Reuse a valid cache or resume its in-progress build.
    Reuse,
    /// Ignore any cache and rebuild from the beginning.
    Rebuild,
}

/// How a saved section-local position may be restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetMode {
    /// Decode the canonical section stream before trusting its offsets.
    Canonical,
    /// A current progress stamp permits a temporary stream from the target.
    FastFragment,
}

/// A saved section-local place together with the restore policy it permits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreTarget {
    pub position: SectionOffset,
    pub mode: TargetMode,
}

impl RestoreTarget {
    #[must_use]
    pub const fn canonical(section: usize, local: u64) -> Self {
        Self {
            position: SectionOffset::new(section, local),
            mode: TargetMode::Canonical,
        }
    }

    #[must_use]
    pub const fn fast_fragment(section: usize, local: u64) -> Self {
        Self {
            position: SectionOffset::new(section, local),
            mode: TargetMode::FastFragment,
        }
    }
}

/// Policies that steer one EPUB open.
#[derive(Clone, Copy)]
pub struct OpenOptions {
    /// Whether to reuse or rebuild the decoded cache.
    pub cache: CachePolicy,
    /// Widest image pixels stored by the build.
    pub image_width: u32,
    /// Saved section-local place the build should reveal first.
    pub target: Option<RestoreTarget>,
    /// Whether opening the archive must index its images.
    pub index_images: bool,
    /// Content to decode around the target before continuing through the book.
    pub restore_window: RestoreWindow,
}

/// Prepare the EPUB at `epub_path` for reading: reuse a complete cache, resume a
/// partial one, or start a fresh build. The open itself decodes nothing — the
/// returned [`Builder`] is stepped in the caller's background slices, and its
/// first slices reveal the first page (#48). [`CachePolicy::Rebuild`] (the
/// "disable cache" debug setting) ignores any existing cache and re-decodes from
/// the start. [`OpenOptions::image_width`] is the widest the build stores an
/// image's pixels (the reader's content width — wider sources are downscaled at
/// decode time, not on every render).
///
/// [`OpenOptions::target`] is the saved reading place as `(section, local byte
/// offset)`, if one exists past the decoded set: the build then decodes **that
/// section first, out of order** (recorded in the marker as an extra run),
/// covers [`OpenOptions::restore_window`] — roughly that many pages after and
/// before the place, so the reader's immediate Next and Prev both hit decoded
/// content — then continues forward to the end of the book and backfills the
/// remaining earlier sections last. A deeply-read book restores in one
/// section's decode time instead of the whole prefix's. The local offset
/// anchors the window and orders the target section's image decodes (the saved
/// page's pictures first); it never changes what is decoded.
// Keep this large routine out of the erased factory shim: inlining added
// 34 ms to warm X3 TTFR in #125's paired device runs.
#[inline(never)]
pub fn open_epub<E: DecodeEnv>(
    epub_path: &str,
    storage: &mut dyn Storage,
    options: OpenOptions,
    pool: &mut inflate::InflatePool,
    env: E,
) -> Result<Prepared, EpubError> {
    crate::profile_scope!(BookOpenEpub);
    let force = matches!(options.cache, CachePolicy::Rebuild);
    let len = storage.len(epub_path)?;
    let key = cache_key(epub_path, len);
    let dir = cache_dir(&key);
    let marker = cache_file(&key, "don");
    let met = cache_file(&key, "met");
    let fast_target = options
        .target
        .is_some_and(|target| target.mode == TargetMode::FastFragment);

    let (read_state, fragment_allowed, image_manifest_valid) = if force {
        (None, fast_target, false)
    } else if fast_target {
        read_marker_for_target(&marker, storage)
    } else {
        let (state, images_valid) = read_marker_for_open(&marker, storage);
        (state, false, images_valid)
    };
    let marker_state = (!force).then_some(read_state).flatten();
    // A current progress stamp is sufficient when the cache was deleted, but
    // an on-card marker explicitly stamped by another format wins: its local
    // offsets must take the safe full-section rebuild/snap path.
    let target = options.target.map(|target| RestoreTarget {
        mode: if fast_target && fragment_allowed {
            TargetMode::FastFragment
        } else {
            TargetMode::Canonical
        },
        ..target
    });
    // Fully-cached fast path: reuse without decoding anything. The metadata
    // sidecar normally already exists (written when the cache was built); a
    // cache from firmware that predates it is backfilled here with a
    // metadata-only parse — best-effort, never a reason to fail the open.
    if let Some(m) = &marker_state {
        if m.complete >= m.total {
            let meta = read_meta_file(&met, storage).unwrap_or_else(|| {
                // Only a successful parse is recorded: a transient read error
                // must not cache "no metadata" forever — leaving the sidecar
                // missing retries on the next open instead.
                match epub::read_meta(epub_path, storage) {
                    Ok(meta) => {
                        let _ = write_meta_file(&met, &meta, storage);
                        meta
                    }
                    Err(_) => BookMeta::default(),
                }
            });
            return Ok(Prepared {
                cache_dir: dir,
                marker,
                fragment: None,
                build: None,
                meta,
            });
        }
    }
    let resume = marker_state.unwrap_or(CacheState {
        complete: 0,
        total: 0,
        extra: None,
    });

    storage.create_dir(FERRIS_DIR)?;
    storage.create_dir(CACHE_DIR)?;
    storage.create_dir(&dir)?;
    // Load or invalidate the manifest before opening the archive leaves sticky
    // FAT readers behind. Forced runs keep it memory-only and stamp their
    // marker invalid instead, so repeated cold benchmarks pay no extra SD walk.
    let image_manifest = if force {
        image::Manifest::empty(&dir)
    } else {
        image::Manifest::load(&dir, !image_manifest_valid, storage)
    };
    let epub = if options.index_images {
        drive(epub::Epub::open(epub_path, storage, pool))
    } else {
        drive(epub::Epub::open_unindexed(epub_path, storage, pool))
    }?;
    let meta = epub.meta().clone();
    let total = epub.section_count();
    // No page map may survive a cache rebuild: its positions index the cache
    // bytes this builder is about to replace.
    pagemap::invalidate(&dir, storage)?;
    // Persist the sidecar with the cache it belongs to. Best-effort (a failed
    // write only costs list labels); `force` — the decoder-iteration debug
    // toggle — rewrites it so metadata-parse changes show up too.
    if force || read_meta_file(&met, storage).is_none() {
        let _ = write_meta_file(&met, &meta, storage);
    }

    if resume.complete.min(total) >= total {
        // Nothing to decode (an empty book): record completion so later opens
        // take the fast path.
        drive(write_marker(&marker, total, total, None, !force, storage))?;
        return Ok(Prepared {
            cache_dir: dir,
            marker,
            fragment: None,
            build: None,
            meta,
        });
    }

    // The record buffer comes from the session pool, so a retry's rebuild
    // reuses it instead of asking a fragmented heap for a fresh contiguous
    // block (alloc_site=12 deterministically failed mid-book without this).
    let records = pool
        .take_records(RECORD_CAPACITY)
        .ok_or(EpubError::OutOfMemory)?;
    let builder = Builder::new(
        epub,
        CacheFiles {
            dir: dir.clone(),
            marker: marker.clone(),
        },
        total,
        BuildPlan {
            resume,
            target,
            window: options.restore_window,
        },
        !force,
        options.image_width,
        image_manifest,
        storage,
        records,
        env,
    )?;
    // A fresh run (nothing cached at the cursor yet) commits the marker now,
    // so the reader's document can address the run's frontier immediately.
    // Deliberately *no* decoding happens inside the open (#48): the first
    // page's decode — the first flush of the cursor section, the saved
    // place's section on a targeted open — runs as the caller's first
    // background slices, so the open turn stays bounded and input keeps
    // flowing while a cold book comes up.
    //
    // A `force` rebuild must *always* commit, even over a warm cache: the
    // on-card marker may still claim the book complete from an earlier run,
    // and anything that re-reads it before this rebuild finishes — the decode
    // retry after an error, a concurrent-session open — would trust the stale
    // "complete" and abandon the rebuild's remainder (observed on device: an
    // OOM-killed force rebuild "recovered" instantly by resurrecting
    // yesterday's marker, leaving truncated image files behind a marker that
    // vouched for them).
    if force || builder.cursor_is_fresh_start() {
        builder.commit_marker(storage)?;
    }
    let fragment = builder.fragment();
    let build = (!builder.is_finished()).then_some(builder);
    Ok(Prepared {
        cache_dir: dir,
        marker,
        fragment,
        build,
        meta,
    })
}

/// The persisted metadata for the book at `path`, if its cache has a sidecar —
/// a cheap read that never opens the archive, for list screens labelling many
/// books at once. `None` for a book never opened (or a non-EPUB).
pub fn book_meta(path: &str, storage: &mut dyn Storage) -> Option<BookMeta> {
    let len = storage.len(path).ok()?;
    read_meta_file(&cache_file(&cache_key(path, len), "met"), storage)
}

/// Persisted section-level decode progress for a normally reusable EPUB cache.
pub(crate) fn book_decode_percent(path: &str, storage: &mut dyn Storage) -> Option<u8> {
    let len = storage.len(path).ok()?;
    let marker = cache_file(&cache_key(path, len), "don");
    let (state, images_valid) = read_marker_any(&marker, storage)?;
    if !images_valid {
        return None;
    }
    if state.total == 0 {
        return Some(100);
    }
    let decoded = state
        .complete
        .saturating_add(state.extra.map_or(0, |run| run.len))
        .min(state.total);
    Some((decoded.saturating_mul(100) / state.total).min(100) as u8)
}

/// Reading progress for a saved place in a fully-decoded EPUB cache.
///
/// Older bookmarks did not persist a percentage. Sum the decoded section
/// sizes in one directory scan so list screens can still show their real
/// byte position without opening or paginating the book.
pub(crate) fn book_reading_percent(
    path: &str,
    position: Position,
    storage: &mut dyn Storage,
) -> Option<u8> {
    let place = structured::split_section_position(position.block)?;
    let len = storage.len(path).ok()?;
    let key = cache_key(path, len);
    let dir = cache_dir(&key);
    let marker = cache_file(&key, "don");
    let (state, images_valid) = read_marker_any(&marker, storage)?;
    if !images_valid
        || state.total == 0
        || state.complete != state.total
        || place.section >= state.total
    {
        return None;
    }

    let local = place.local.saturating_add(u64::from(position.within));
    let mut total = 0u64;
    let mut consumed = 0u64;
    storage
        .read_dir(&dir, &mut |entry| {
            if entry.is_dir {
                return;
            }
            let Some((stem, extension)) = entry.name.rsplit_once('.') else {
                return;
            };
            if !extension.eq_ignore_ascii_case("fbk") {
                return;
            }
            let Some(section) = stem.parse::<usize>().ok().filter(|&i| i < state.total) else {
                return;
            };
            total = total.saturating_add(entry.size);
            if section < place.section {
                consumed = consumed.saturating_add(entry.size);
            } else if section == place.section {
                consumed = consumed.saturating_add(local.min(entry.size));
            }
        })
        .ok()?;
    (total != 0).then(|| (consumed.saturating_mul(100) / total).min(100) as u8)
}

/// How many record bytes to accumulate before flushing to a section file.
/// The first flush opens the FAT path; later appends resume a closed write
/// context without another path or cluster walk. The 12 KB cap is now set by
/// the device heap and useful SD batching: the record buffer stands next to
/// the ~44 KB DEFLATE window and the image-phase buffers, and the emulator's
/// memory-budget test holds the
/// whole decode under the measured device ceiling — 14 KB text + 12 KB
/// pixels passed that budget yet OOM'd the real, fragmented heap, so the
/// budget is calibrated to what the device survives, not the other way round.
const FLUSH_BYTES: usize = 12288;

/// Capacity reserved up front for the record buffer: the flush threshold plus
/// headroom for one pump's worth of records past it, so the buffer never
/// regrows mid-build. The headroom is a full inflate chunk (8 KB) times the
/// worst-case record expansion (~1.3x — a run of tiny blocks adds a header
/// per few input bytes): 8 KB of headroom proved too small on device, where
/// one over-full pump forced a doubling regrow (a ~40 KB transient) against
/// the build's fragmented trough and errored the decode. Still a churn hint,
/// not a bound — the record encoder `try_reserve`s anything beyond it rather
/// than reallocating blindly, so exceeding it can't OOM-panic.
const RECORD_CAPACITY: usize = FLUSH_BYTES + 12288;

/// The cache locations a build writes: the book's section directory and its
/// completion marker file.
struct CacheFiles {
    dir: String,
    marker: String,
}

/// Pre-allocate the pool's session-lifetime blocks (DEFLATE window, decode
/// buffers, record buffer, and the spare JPEG build box) while the heap is
/// whole — see [`InflatePool::warm`] and [`image::warm_jpeg_build`]. Call when
/// a reading session begins.
///
/// The JPEG box costs ~4.4 KB standing even for a `.txt` or PNG-only book that
/// never uses it — a deliberate trade: warming it here is what keeps an
/// image-heavy book's pictures decoding at all (its 4.4 KB contiguous box has
/// no hole once the heap fragments; see [`image::warm_jpeg_build`]).
pub fn warm_pool(pool: &mut inflate::InflatePool) {
    pool.warm(RECORD_CAPACITY, epub::ZIP_IN_CHUNK, epub::ZIP_OUT_CHUNK);
    image::warm_jpeg_build(pool);
}

/// The last big-allocation site stamped (see [`inflate::mark`]) — surfaced
/// through the reader's `status` debug line so an out-of-memory death names
/// its site.
pub(crate) fn last_big_alloc_site() -> u8 {
    inflate::last_marked()
}

/// The byte size that site asked for.
pub(crate) fn last_big_alloc_size() -> u32 {
    inflate::last_marked_size()
}

/// Background slices one image decode may consume before it is abandoned as
/// wedged (see the hostage cap in [`run_build`]). A multi-megabyte chart
/// costs a few hundred slices; this is an order of magnitude of headroom.
const IMAGE_JOB_SLICE_CAP: u32 = 8192;

/// The cache-format version, recorded in each cache's marker. Bump on any
/// incompatible change to the on-disk block format or the cache layout, so old
/// caches miss and rebuild. (v1 was a single flat `.fbk`; v2 is per-section
/// files under `<CACHE_DIR>/<key>/`; v3 emits styled inline runs — a v2 cache is
/// all-plain and must rebuild to show emphasis; v4 resolves CSS class / inline
/// `style` emphasis, so a v3 cache — which saw only semantic `<b>`/`<i>` tags —
/// must rebuild to pick up class-styled bold/italic; v5 decodes images into
/// `.fim` pixel files and emits image records, so a v4 cache — which dropped
/// `<img>` tags entirely — must rebuild for its pictures to appear; v6 flows a
/// mid-paragraph `<img>` inside its paragraph as an inline image (an equation on
/// the text baseline) rather than splitting the prose around it, adding the
/// `inline_count` + inline-image table to the text payload — a v5 cache splits
/// paragraphs around every inline image and must rebuild to read continuously;
/// v7 buckets the `.fim` pixel files into 16 subdirectories
/// ([`image::bucket_dir`]) so a chart-heavy book's hundreds of images never
/// pile into one FAT directory — a v6 cache's flat `.fim`s sit at paths the
/// bucketed lookups never touch and must rebuild; v9 adds table row, stacked
/// cell, caption, and boundary records, so older flattened XHTML must rebuild;
/// v10 adds list-item markers, nesting, and boundaries, so flattened lists must
/// rebuild; v13 preserves image `alt` fallbacks beside the pixel cache, so older
/// image tombstones must rebuild; v14 omits non-linear spine items and honors
/// manifest fallbacks, so older caches must rebuild with the corrected flow.)
///
/// The marker's optional trailing `<extra_start> <extra_len>` pair (an
/// out-of-order decode run) is **not** a format break: a marker without it
/// reads as "no run", so v6 caches stay valid and no bump is needed.
pub(crate) const CACHE_FORMAT: u8 = 14;
const FORCED_CACHE_FORMAT: u8 = CACHE_FORMAT | 0x80;

/// Upper bound on the marker's size — it holds
/// `"<format> <complete> <total> [<extra_start> <extra_len>]"`, five small
/// integers at most.
const MARKER_CAP: usize = 48;

/// The decoded-set a marker records, plus which section is currently in
/// flight — everything [`SectionedDocument`] needs to know what is readable.
///
/// [`SectionedDocument`]: crate::doc::structured::SectionedDocument
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SectionRun {
    pub start: usize,
    pub len: usize,
}

impl SectionRun {
    #[must_use]
    pub const fn new(start: usize, len: usize) -> Self {
        Self { start, len }
    }

    #[must_use]
    pub fn end(self) -> usize {
        self.start + self.len
    }

    #[must_use]
    pub fn contains(self, section: usize) -> bool {
        section >= self.start && section < self.end()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheState {
    /// Fully-cached contiguous prefix (sections `0..complete`).
    pub complete: usize,
    /// Total spine sections.
    pub total: usize,
    /// An out-of-order run of cached sections `(start, len)` beyond the
    /// prefix — a targeted decode's saved-place section and what it decoded
    /// forward from there.
    pub extra: Option<SectionRun>,
}

impl CacheState {
    /// Whether section `section` is fully decoded.
    pub fn decoded(&self, section: usize) -> bool {
        section < self.complete || self.extra.is_some_and(|run| run.contains(section))
    }

    /// The section the build is currently appending to (its file is pageable as
    /// it grows): the run's leading edge while the run is still marching to the
    /// end of the book, the prefix edge otherwise (sequential or backfill).
    pub fn in_flight(&self) -> usize {
        match self.extra {
            Some(run) if run.end() < self.total => run.end(),
            _ => self.complete,
        }
    }

    /// Whether section `section` has readable content (decoded, or the growing
    /// in-flight frontier).
    pub fn readable(&self, section: usize) -> bool {
        self.decoded(section) || section == self.in_flight()
    }
}

/// The decoded-set recorded in `marker` — zeroed (nothing decoded) if the
/// marker is missing, unreadable, or from an incompatible format. Shared with
/// [`SectionedDocument`](crate::doc::structured::SectionedDocument), which reads
/// it to learn how far a background build has progressed.
pub(crate) fn read_cache_state(marker: &str, storage: &mut dyn Storage) -> CacheState {
    read_marker_any(marker, storage)
        .map(|(state, _)| state)
        .unwrap_or(CacheState {
            complete: 0,
            total: 0,
            extra: None,
        })
}

/// The cache file path for section `index` within `dir` (`<dir>/<index>.fbk`).
/// Shared with the reader/document so both agree on the layout.
pub(crate) fn section_file(dir: &str, index: usize) -> String {
    use core::fmt::Write as _;
    let mut s = String::from(dir);
    // Format the index straight into the path — no temporary `to_string`
    // allocation (this runs per section probe on the resume path).
    let _ = write!(s, "/{index}.fbk");
    s
}

/// One section-cache path allocation, reserved before page turns/decode slices
/// and rewritten in place as the current section changes.
pub(crate) struct SectionPath {
    path: String,
}

impl SectionPath {
    pub(crate) fn from_dir(mut dir: String, max_index: usize) -> Option<Self> {
        let suffix_len = 1 + decimal_digits(max_index) + 4;
        dir.try_reserve_exact(suffix_len).ok()?;
        dir.push('/');
        Some(Self { path: dir })
    }

    pub(crate) fn set(&mut self, index: usize) -> &str {
        use core::fmt::Write as _;

        let suffix = self.path.rfind('/').map_or(0, |at| at + 1);
        self.path.truncate(suffix);
        // `String`'s formatter is infallible; the suffix capacity was reserved.
        let _ = write!(self.path, "{index}.fbk");
        &self.path
    }

    pub(crate) fn dir(&self) -> &str {
        let end = self.path.rfind('/').unwrap_or(self.path.len());
        self.path.get(..end).unwrap_or_default()
    }
}

fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn target_fragment_file(dir: &str, index: usize) -> String {
    use core::fmt::Write as _;
    let mut s = String::from(dir);
    let _ = write!(s, "/{index}.frg");
    s
}

/// Byte cap for the metadata sidecar read: two lines, each bounded by the OPF
/// parser's capture limit (256 bytes) — anything longer is foreign garbage.
const META_FILE_CAP: usize = 600;

/// Parse the metadata sidecar (`"<title>\n<author>\n"`, a blank line = none).
/// `None` when the file is missing or unreadable — the caller then backfills
/// it. A book with no declared metadata still has a (blank) sidecar, so its
/// absence always means "never extracted", never "nothing to extract".
fn read_meta_file(path: &str, storage: &mut dyn Storage) -> Option<BookMeta> {
    let mut buf = [0u8; META_FILE_CAP];
    let n = storage.read_file(path, &mut buf).ok()?;
    let text = core::str::from_utf8(buf.get(..n)?).ok()?;
    let mut lines = text.lines();
    let mut field = || {
        lines
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };
    Some(BookMeta {
        title: field(),
        author: field(),
    })
}

/// Write the metadata sidecar next to the completion marker. Best-effort at
/// the call sites: a failed write only costs list labels, never the open.
fn write_meta_file(
    path: &str,
    meta: &BookMeta,
    storage: &mut dyn Storage,
) -> Result<(), StorageError> {
    let mut body = String::from(meta.title.as_deref().unwrap_or(""));
    body.push('\n');
    body.push_str(meta.author.as_deref().unwrap_or(""));
    body.push('\n');
    storage.write_file(path, body.as_bytes())
}

/// Parse a normal marker for tests. A forced marker remains readable to the
/// active document through [`read_cache_state`] but returns `None` here, just
/// as it does to the next ordinary open.
#[cfg(test)]
fn read_marker(marker: &str, storage: &mut dyn Storage) -> Option<CacheState> {
    read_marker_any(marker, storage).and_then(|(state, images_valid)| images_valid.then_some(state))
}

fn read_marker_any(marker: &str, storage: &mut dyn Storage) -> Option<(CacheState, bool)> {
    let mut buf = [0u8; MARKER_CAP];
    let n = storage.read_file(marker, &mut buf).ok()?;
    parse_marker(buf.get(..n).unwrap_or(&[]))
}

fn parse_marker(bytes: &[u8]) -> Option<(CacheState, bool)> {
    let text = core::str::from_utf8(bytes).ok()?;
    let mut parts = text.split_whitespace();
    let format: u8 = parts.next()?.parse().ok()?;
    let images_valid = match format {
        CACHE_FORMAT => true,
        FORCED_CACHE_FORMAT => false,
        _ => return None,
    };
    let complete: usize = parts.next()?.parse().ok()?;
    let total: usize = parts.next()?.parse().ok()?;
    let extra = match (parts.next(), parts.next(), parts.next()) {
        (Some(start), Some(len), None) => {
            let start: usize = start.parse().ok()?;
            let len: usize = len.parse().ok()?;
            (start > complete && start.checked_add(len)? <= total)
                .then_some(SectionRun::new(start, len))
        }
        (None, None, None) => None,
        _ => return None,
    };
    Some((
        CacheState {
            complete,
            total,
            extra,
        },
        images_valid,
    ))
}

fn read_marker_for_open(marker: &str, storage: &mut dyn Storage) -> (Option<CacheState>, bool) {
    match read_marker_any(marker, storage) {
        Some((state, true)) => (Some(state), true),
        Some((_, false)) => (None, false),
        None => (None, true),
    }
}

fn read_marker_for_target(
    marker: &str,
    storage: &mut dyn Storage,
) -> (Option<CacheState>, bool, bool) {
    let mut buf = [0u8; MARKER_CAP];
    match storage.read_file(marker, &mut buf) {
        Err(StorageError::NotFound) => (None, true, true),
        Err(_) => (None, false, true),
        Ok(n) => match parse_marker(buf.get(..n).unwrap_or(&[])) {
            Some((state, true)) => (Some(state), true, true),
            Some((_, false)) => (None, false, false),
            None => (None, false, true),
        },
    }
}

/// Stamp the marker with the section counts and any out-of-order run. Forced
/// builds use a distinct format byte: their active reader can consume it, but
/// a later ordinary open rebuilds instead of trusting a possibly interrupted
/// `.fim` plus stale manifest.
async fn write_marker(
    marker: &str,
    complete: usize,
    total: usize,
    extra: Option<SectionRun>,
    images_valid: bool,
    storage: &mut (impl AsyncStorage + ?Sized),
) -> Result<(), StorageError> {
    use core::fmt::Write as _;

    let mut body = heapless::String::<MARKER_CAP>::new();
    let format = if images_valid {
        CACHE_FORMAT
    } else {
        FORCED_CACHE_FORMAT
    };
    write!(&mut body, "{format} {complete} {total}").map_err(|_| StorageError::Io)?;
    if let Some(run) = extra {
        write!(&mut body, " {} {}", run.start, run.len).map_err(|_| StorageError::Io)?;
    }
    storage.write_file(marker, body.as_bytes()).await
}

/// The per-book cache directory (`<CACHE_DIR>/<key>`).
fn cache_dir(key: &str) -> String {
    let mut s = String::from(CACHE_DIR);
    s.push('/');
    s.push_str(key);
    s
}

/// A cache file path directly under [`CACHE_DIR`] (`<CACHE_DIR>/<key>.<ext>`) —
/// used for the marker.
fn cache_file(key: &str, ext: &str) -> String {
    let mut s = String::from(CACHE_DIR);
    s.push('/');
    s.push_str(key);
    s.push('.');
    s.push_str(ext);
    s
}

/// An 8-hex-char cache key from the EPUB's path and length — 8.3-clean for the
/// SD FAT filesystem. The length guards against a different file swapped in
/// under the same name. (The cache-format version lives in the marker — see
/// [`CACHE_FORMAT`].)
///
/// ponytail: 32-bit FNV over path+len. Collisions are astronomically unlikely
/// for a personal library; widen the key if a huge shared library ever needs
/// it, and add a content sample if same-length edits must invalidate.
fn cache_key(path: &str, len: u64) -> heapless::String<8> {
    let mut hash = fnv32(path.as_bytes());
    for byte in len.to_le_bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    // Exactly 8 hex chars: an inline buffer, not a heap allocation per open.
    let mut key = heapless::String::new();
    for shift in (0..8).rev() {
        let _ = key.push(hex_digit(hash >> (shift * 4)));
    }
    key
}

/// The lowercase hex digit of `value`'s low nibble — the one digit-formatter
/// shared by the cache-key, data-spill, and image-bucket name builders (the
/// mask keeps it total; the fallback is unreachable and panic-free).
pub(crate) fn hex_digit(value: u32) -> char {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    HEX.get((value & 0xF) as usize).map_or('0', |&b| b as char)
}

/// Parse a `data:` image's synthetic href (see `epub::xhtml::data_href`):
/// `data:#<id, 8 hex>:<decoded len>[:<source file path>]`. The path is absent
/// until the builder lands the payload bytes (and stays absent for a repeated
/// payload that resolves from the caches).
fn parse_data_href(href: &str) -> Option<(u32, u64, Option<&str>)> {
    let rest = href.strip_prefix(epub::DATA_HREF_PREFIX)?;
    let (id_hex, rest) = rest.split_at_checked(8)?;
    let id = u32::from_str_radix(id_hex, 16).ok()?;
    let rest = rest.strip_prefix(':')?;
    let (len_text, path) = match rest.find(':') {
        Some(colon) => (rest.get(..colon)?, rest.get(colon + 1..)),
        None => (rest, None),
    };
    let len = len_text.parse::<u64>().ok()?;
    Some((id, len, path.filter(|path| !path.is_empty())))
}

/// The spill/source file of the `counter`-th `data:` image payload of a build:
/// `d<7 hex>.src` in the cache directory — 8.3-clean for the SD card's FAT,
/// like the `.fim` names. Counters restart per build, so a rebuild overwrites
/// the same names instead of accumulating files.
fn data_spill_path(dir: &str, counter: u32) -> String {
    let mut s = String::from(dir);
    s.push_str("/d");
    for shift in (0..7).rev() {
        s.push(hex_digit(counter >> (shift * 4)));
    }
    s.push_str(".src");
    s
}

/// FNV-1a over `bytes` — the cache key's hash and the source of per-image ids.
/// Image ids reserve their top bit for `alt` metadata.
pub(crate) fn fnv32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5; // offset basis
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
pub(super) mod tests {
    extern crate std;

    use std::string::String;

    use super::*;
    use crate::doc::structured::SectionedDocument;
    use crate::doc::Document;
    use crate::test_support::{CountingStorage, MemStorage, StorageOps};

    /// Test passthroughs so the env-owned storage keeps the old call shapes:
    /// clones of a [`SyncEnv`] alias one store, so the machines' writes are
    /// visible to the test's own reads.
    impl SyncEnv<MemStorage> {
        pub(super) fn seed(&mut self, path: &str, bytes: &[u8]) {
            self.with_sync(|s, _| s.seed(path, bytes));
        }

        /// Snapshot of the file map (cloned — asserts only).
        pub(super) fn files(&self) -> std::collections::BTreeMap<String, std::vec::Vec<u8>> {
            self.with_sync(|s, _| s.files.clone())
        }

        fn remove_file(&mut self, path: &str) {
            self.with_sync(|s, _| s.files.remove(path));
        }
    }

    impl SyncEnv<CountingStorage> {
        fn take(&mut self) -> StorageOps {
            self.with_sync(|s, _| s.take())
        }
    }

    #[test]
    fn repeated_canonical_flush_paths_reuse_the_open_time_allocation() {
        let mut path =
            SectionPath::from_dir(String::from("/ferris/cache/89abcdef"), usize::MAX).unwrap();

        let ((), allocations) = count_allocations(|| {
            for section in [21, 21, 22, usize::MAX] {
                let rendered = path.set(section);
                assert!(rendered.starts_with("/ferris/cache/89abcdef/"));
                assert!(rendered.ends_with(".fbk"));
            }
        });

        assert_eq!(allocations, 0);
        assert_eq!(
            path.set(21),
            "/ferris/cache/89abcdef/21.fbk",
            "rewriting a larger index must preserve exact addressing"
        );
    }

    /// A real EPUB fixture with two spine sections.
    fn sample_epub() -> std::vec::Vec<u8> {
        epub::tests::build_epub(&[
            (
                "one",
                "<h1>Chapter One</h1><p>The first paragraph of text.</p>",
            ),
            ("two", "<p>The second chapter, with an &amp; entity.</p>"),
        ])
    }

    /// Drive a prepared build to the first content reveal — what the reader's
    /// first background slices do after the sliced open (#48), which decodes
    /// nothing itself.
    pub(super) fn reveal_first_page(prepared: &mut Prepared, _storage: &mut SyncEnv<MemStorage>) {
        if let Some(builder) = &mut prepared.build {
            builder.decode_first_page().expect("first page");
            if builder.is_finished() {
                prepared.build = None;
            }
        }
    }

    /// Drive a prepared build to completion (the "read until the whole book is
    /// decoded" path).
    pub(super) fn drain(prepared: &mut Prepared, _storage: &mut SyncEnv<MemStorage>) {
        if let Some(builder) = &mut prepared.build {
            while !builder.is_finished() {
                builder.step().expect("step");
            }
        }
        prepared.build = None;
    }

    /// Page the whole (decoded-so-far) cache back to a single string of block
    /// texts, one block per line.
    pub(super) fn decoded(storage: &mut SyncEnv<MemStorage>, prepared: &Prepared) -> String {
        let mut doc =
            SectionedDocument::new(prepared.cache_dir.clone(), prepared.marker.clone(), storage);
        let mut out = String::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, storage, &mut buf).expect("decode") {
            if let Some(text) = read.block.text() {
                for run in &text.runs {
                    out.push_str(run.text);
                }
            }
            out.push('\n');
            at = read.next;
        }
        out
    }

    #[test]
    fn decodes_first_section_on_open_then_the_rest_on_demand() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &sample_epub());

        // A fresh open decodes nothing itself (#48 — the open turn stays
        // bounded); the first background slices reveal section 0 (the first
        // chapter) — enough to page — with a builder held for the rest.
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        assert!(prepared.build.is_some(), "the whole book remains to decode");
        assert_eq!(
            decoded(&mut storage, &prepared),
            "",
            "the open itself must decode nothing"
        );
        reveal_first_page(&mut prepared, &mut storage);
        let after_open = decoded(&mut storage, &prepared);
        assert!(
            after_open.contains("Chapter One"),
            "the first slices reveal the first section: {after_open:?}"
        );
        assert!(
            !after_open.contains("second chapter"),
            "second section not decoded yet: {after_open:?}"
        );

        // Draining the builder decodes the rest.
        drain(&mut prepared, &mut storage);
        let full = decoded(&mut storage, &prepared);
        assert!(full.contains("Chapter One"));
        assert!(full.contains("The second chapter, with an & entity."));
    }

    #[test]
    fn a_complete_cache_is_reused_without_rebuilding() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &sample_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        // Reopening a fully-decoded book needs no builder and re-reads nothing.
        let env = storage.clone();
        let reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        assert!(reopened.build.is_none(), "complete cache reused");
        let full = decoded(&mut storage, &reopened);
        assert!(full.contains("Chapter One"));
        assert!(full.contains("The second chapter, with an & entity."));
    }

    #[test]
    fn a_reopen_resumes_from_the_marker_without_re_decoding_done_sections() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &sample_epub());

        // Open + decode section 0 only (leave the builder mid-book), then "close"
        // by dropping the prepared build.
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        reveal_first_page(&mut prepared, &mut storage);
        assert!(prepared.build.is_some());
        let section0_path = section_file(&prepared.cache_dir, 0);
        let section0_before = storage
            .files()
            .get(&section0_path)
            .cloned()
            .expect("section 0");
        drop(prepared); // close mid-decode

        // Reopen: resumes from the marker (section 1), leaving section 0 untouched.
        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        assert!(reopened.build.is_some(), "still has section 1 to decode");
        assert_eq!(
            storage.files().get(&section0_path),
            Some(&section0_before),
            "resume must not re-decode an already-cached section"
        );
        drain(&mut reopened, &mut storage);
        let full = decoded(&mut storage, &reopened);
        assert!(full.contains("Chapter One"));
        assert!(full.contains("The second chapter, with an & entity."));
    }

    #[test]
    fn force_re_decodes_from_the_start() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &sample_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        // `force` ignores the complete cache and rebuilds from section 0.
        let env = storage.clone();
        let mut forced = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Rebuild,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("forced");
        assert!(forced.build.is_some(), "force re-decodes, so work remains");
        drain(&mut forced, &mut storage);
        let full = decoded(&mut storage, &forced);
        assert!(full.contains("Chapter One"));
    }

    #[test]
    fn a_force_open_invalidates_a_complete_marker_before_decoding() {
        // A force rebuild over a fully-cached book: the old marker still says
        // "complete", and anything re-reading it mid-rebuild (the decode
        // retry after an error, most importantly) must not trust it — it
        // vouches for files the rebuild is about to truncate.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &sample_epub());
        let env = storage.clone();
        let mut first = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut first, &mut storage);
        let marker = first.marker.clone();
        let key = pagemap::MapKey {
            content_width: 480,
            page_height: 700,
            font_size: 2,
        };
        pagemap::save(
            &first.cache_dir,
            key,
            &[crate::doc::Position::default()],
            &mut storage,
        )
        .expect("page map");
        let done = read_cache_state(&marker, &mut storage);
        assert!(done.complete >= done.total, "fully cached");
        assert!(
            pagemap::PageMap::load(&first.cache_dir, key, &mut storage).is_some(),
            "page map exists before rebuild"
        );

        let env = storage.clone();

        let forced = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Rebuild,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("force open");
        assert!(forced.build.is_some());
        let state = read_cache_state(&marker, &mut storage);
        assert!(
            state.complete < state.total,
            "the stale complete marker must be invalidated at open, \
             not first at the rebuild's first section commit: {state:?}"
        );
        assert!(
            pagemap::PageMap::load(&first.cache_dir, key, &mut storage).is_none(),
            "a rebuild removes the stale page map"
        );
    }

    #[test]
    fn a_stale_format_marker_forces_a_fresh_build() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &sample_epub());
        let marker = cache_file(
            &cache_key(
                "/book.epub",
                Storage::len(&mut storage, "/book.epub").unwrap(),
            ),
            "don",
        );
        // A marker from an older cache format (v1 stored just the version).
        storage.seed(&marker, b"1");

        let env = storage.clone();

        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        // Rebuilt from scratch: builder present, marker re-stamped at the current
        // format.
        assert!(prepared.build.is_some());
        drain(&mut prepared, &mut storage);
        assert!(decoded(&mut storage, &prepared).contains("Chapter One"));
        let restamped = storage.files().get(&marker).cloned().expect("marker");
        assert!(
            restamped.starts_with(std::format!("{CACHE_FORMAT} ").as_bytes()),
            "marker re-stamped at the current format: {restamped:?}"
        );
    }

    #[test]
    fn the_in_flight_section_is_pageable_before_it_finishes() {
        // A tiny cover section, then a large body section that needs several
        // flushes to decode — so the reader can page into it while it is still
        // decoding (the "second page after the cover" case).
        let mut storage = SyncEnv::new(MemStorage::default());
        let big = std::format!("<p>{}</p>", "Frontier sentence. ".repeat(2000));
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[("cover", "<p>Cover page.</p>"), ("body", &big)]),
        );

        let env = storage.clone();

        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        // First reveal: the cover (the sliced open's first landing).
        reveal_first_page(&mut prepared, &mut storage);
        let builder = prepared
            .build
            .as_mut()
            .expect("body section still to decode");
        // Flush the first part of the in-flight body section.
        loop {
            let step = builder.step().expect("step");
            if step.revealed {
                break;
            }
        }
        // The big body section is nowhere near finished after one flush.
        assert!(!prepared.build.as_ref().unwrap().is_finished());

        // The partially-written body section is already pageable — its decoded
        // prefix shows without waiting for the whole section.
        let text = decoded(&mut storage, &prepared);
        assert!(text.contains("Cover page."), "{text:.40?}");
        assert!(
            text.contains("Frontier sentence"),
            "the in-flight section's decoded prefix must page: {text:.60?}"
        );
    }

    #[test]
    fn repeated_section_appends_reuse_the_first_path_walk() {
        let mut storage = SyncEnv::new(CountingStorage::default());
        let big = std::format!("<p>{}</p>", "Batch-sized sentence. ".repeat(4000));
        storage.with_sync(|s, _| {
            s.inner
                .seed("/book.epub", &epub::tests::build_epub(&[("body", &big)]));
        });
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        storage.take();
        drain_counting(&mut prepared, &mut storage);

        let writes = storage.take();
        assert!(
            writes.append_calls >= 2,
            "fixture must require several flushes"
        );
        assert_eq!(
            writes.append_opens, 0,
            "only the section's first write may walk its FAT path"
        );
    }

    #[test]
    fn an_empty_first_section_is_skipped_so_the_first_page_has_content() {
        // An image-only cover decodes to an empty section; the first reveal
        // (the reader's landing after the sliced open) must skip past it and
        // decode into the first section that has text, so the reader never
        // settles on a blank "· Decoding… ·" page.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[
                ("cover", ""),
                ("body", "<p>Real reading content here.</p>"),
            ]),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        reveal_first_page(&mut prepared, &mut storage);
        let text = decoded(&mut storage, &prepared);
        assert!(
            text.contains("Real reading content here."),
            "the first reveal must decode past the empty cover: {text:?}"
        );
    }

    #[test]
    fn handles_an_empty_middle_section() {
        // A section whose XHTML has no prose decodes to an empty section file;
        // paging must cross it seamlessly (the SectionedDocument skips it).
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[
                ("one", "<p>Alpha.</p>"),
                ("two", ""),
                ("three", "<p>Gamma.</p>"),
            ]),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);
        // The empty section's file exists but is zero bytes.
        let empty = section_file(&prepared.cache_dir, 1);
        assert_eq!(
            storage.files().get(&empty).map(|bytes| bytes.len()),
            Some(0)
        );
        let text = decoded(&mut storage, &prepared);
        assert!(text.contains("Alpha."), "{text:?}");
        assert!(text.contains("Gamma."), "{text:?}");
    }

    /// A 4×2 8-bit grayscale PNG: top row black, bottom row white.
    pub(super) fn tiny_png() -> std::vec::Vec<u8> {
        let raw = [0u8, 0, 0, 0, 0, 0u8, 255, 255, 255, 255];
        let mut out = std::vec::Vec::new();
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']);
        let chunk = |out: &mut std::vec::Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0; 4]);
        };
        let mut ihdr = std::vec::Vec::new();
        ihdr.extend_from_slice(&4u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(
            &mut out,
            b"IDAT",
            &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
        );
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// Every decoded block of the cache, flattened to `(kind, text)`.
    pub(super) fn decoded_blocks(
        storage: &mut SyncEnv<MemStorage>,
        prepared: &Prepared,
    ) -> std::vec::Vec<(String, String)> {
        let mut doc =
            SectionedDocument::new(prepared.cache_dir.clone(), prepared.marker.clone(), storage);
        let mut out = std::vec::Vec::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, storage, &mut buf).expect("decode") {
            let (kind, text) = match &read.block {
                crate::doc::Block::Paragraph(t) => {
                    ("p", t.runs.iter().map(|r| r.text).collect::<String>())
                }
                crate::doc::Block::Image(image) => (
                    "image",
                    std::format!("{}x{} id={:08x}", image.width, image.height, image.id.raw()),
                ),
                _ => ("other", String::new()),
            };
            out.push((kind.to_string(), text));
            at = read.next;
        }
        out
    }

    #[test]
    fn an_epub_image_becomes_a_record_between_its_paragraphs_and_a_fim_file() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>before</p><img src=\"pic.png\"/><p>after</p>")],
                &[("pic.png", &png)],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks(&mut storage, &prepared);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[0], ("p".to_string(), "before".to_string()));
        assert_eq!(blocks[1].0, "image");
        assert!(
            blocks[1].1.starts_with("4x2 "),
            "stored at source size: {}",
            blocks[1].1
        );
        assert_eq!(blocks[2], ("p".to_string(), "after".to_string()));

        // The pixel file exists in the cache directory and loads.
        let files_snapshot = storage.files();
        let fims: std::vec::Vec<&String> = files_snapshot
            .keys()
            .filter(|k| k.ends_with(".fim"))
            .collect();
        assert_eq!(fims.len(), 1, "{fims:?}");
        let id = crate::doc::ImageId::from_raw(
            u32::from_str_radix(blocks[1].1.rsplit_once("id=").expect("id").1, 16).expect("hex id"),
        );
        let image =
            image::load(&prepared.cache_dir, id, usize::MAX, &mut storage).expect("fim loads");
        assert_eq!((image.width(), image.height()), (4, 2));
        assert_eq!(image.level(0, 0), 0, "top row black");
        assert_eq!(image.level(0, 1), 3, "bottom row white");
    }

    #[test]
    fn a_force_open_redecodes_an_existing_image() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>before</p><img src=\"pic.png\"/>")],
                &[("pic.png", &png)],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let snapshot = storage.files();
        let fim = snapshot
            .keys()
            .find(|path| path.ends_with(".fim"))
            .expect("decoded image")
            .clone();
        let original = snapshot.get(&fim).expect("pixels").clone();
        let mut stale = original.clone();
        *stale.last_mut().expect("pixel payload") ^= 0xff;
        storage.seed(&fim, &stale);

        let env = storage.clone();
        let mut forced = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Rebuild,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("forced open");
        reveal_first_page(&mut forced, &mut storage);
        assert!(
            image::stored_dims(&fim, &mut storage).is_none(),
            "the old pixels must be invalid before the forced page is revealed"
        );
        drain(&mut forced, &mut storage);

        assert_eq!(
            storage.files().get(&fim),
            Some(&original),
            "a forced build must replace, not reuse, the old pixel file"
        );
    }

    /// Standard padded base64, for embedding fixture payloads as `data:` URIs.
    fn base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk.first().copied().unwrap_or(0),
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let idx = [
                b[0] >> 2,
                (b[0] << 4 | b[1] >> 4) & 0x3F,
                (b[1] << 2 | b[2] >> 6) & 0x3F,
                b[2] & 0x3F,
            ];
            for (i, &v) in idx.iter().enumerate() {
                if i <= chunk.len() {
                    out.push(ALPHABET[v as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn a_data_uri_image_decodes_to_a_record_a_source_file_and_a_fim() {
        // #55: a base64-embedded PNG (figure position) must reach the glass
        // like a path-referenced one — payload spilled to a `.src` next to
        // the cache, probed, and pixel-decoded to a `.fim`. A second,
        // identical payload shares the id and decodes nothing new.
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        let uri = std::format!("data:image/png;base64,{}", base64(&png));
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[(
                "s",
                &std::format!(
                    "<p>before</p><img src=\"{uri}\"/><p>mid</p><img src=\"{uri}\"/><p>after</p>"
                ),
            )]),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks(&mut storage, &prepared);
        let images: std::vec::Vec<&(String, String)> =
            blocks.iter().filter(|(k, _)| k == "image").collect();
        assert_eq!(images.len(), 2, "{blocks:?}");
        assert!(
            images.iter().all(|(_, text)| text.starts_with("4x2 ")),
            "decoded at source size: {images:?}"
        );
        assert_eq!(
            images.first().map(|(_, t)| t),
            images.get(1).map(|(_, t)| t),
            "identical payloads share one id"
        );
        let prose: std::vec::Vec<&str> = blocks
            .iter()
            .filter(|(k, _)| k == "p")
            .map(|(_, t)| t.as_str())
            .collect();
        assert_eq!(prose, ["before", "mid", "after"], "prose is untouched");

        // The pixels are real: the `.fim` loads with the PNG's tones.
        let id = crate::doc::ImageId::from_raw(
            u32::from_str_radix(
                images
                    .first()
                    .and_then(|(_, t)| t.rsplit_once("id="))
                    .expect("id")
                    .1,
                16,
            )
            .expect("hex id"),
        );
        let image =
            image::load(&prepared.cache_dir, id, usize::MAX, &mut storage).expect("fim loads");
        assert_eq!((image.width(), image.height()), (4, 2));
        assert_eq!(image.level(0, 0), 0, "top row black");
        assert_eq!(image.level(0, 1), 3, "bottom row white");

        // Exactly one payload source file was written (the duplicate resolved
        // from the session cache), holding exactly the decoded PNG bytes.
        let files_snapshot = storage.files();
        let sources: std::vec::Vec<&String> = files_snapshot
            .keys()
            .filter(|k| k.ends_with(".src"))
            .collect();
        assert_eq!(sources.len(), 1, "{sources:?}");
        let spilled = files_snapshot
            .get(sources.first().copied().expect("one .src"))
            .expect("spill bytes");
        assert_eq!(
            spilled, &png,
            "the spill is the decoded payload, byte-exact"
        );
        // And only one `.fim` (one decode) exists.
        let fims = files_snapshot
            .keys()
            .filter(|k| k.ends_with(".fim"))
            .count();
        assert_eq!(fims, 1);
    }

    #[test]
    fn an_inline_data_uri_between_two_data_figures_resolves_its_dims() {
        // Regression (#55, found on device): an inline data image's pending
        // entry surfaces only when its paragraph record is written. Without
        // the forced continues-split at completion, that pending reached the
        // builder one drain stop late — paired with the *next* payload's
        // bytes — so the spill mixed two images, the length check failed, and
        // the inline slot stayed a zeroed tombstone (the exact on-glass gap).
        let mut storage = SyncEnv::new(MemStorage::default());
        // Three *distinct* payloads (different bytes → different ids), so no
        // slot can accidentally resolve via the dedup path if pairing breaks.
        let first = std::format!("data:image/png;base64,{}", base64(&tiny_png()));
        let inline = std::format!("data:image/png;base64,{}", base64(&noise_png(8, 4)));
        let last = std::format!("data:image/png;base64,{}", base64(&noise_png(12, 6)));
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[(
                "s",
                &std::format!(
                    "<img src=\"{first}\"/><p>in <img src=\"{inline}\"/> line</p><img src=\"{last}\"/>"
                ),
            )]),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks_inline(&mut storage, &prepared);
        let inline: std::vec::Vec<_> = blocks
            .iter()
            .flat_map(|(_, _, inline)| inline.iter().copied())
            .collect();
        assert_eq!(inline.len(), 1, "one inline slot: {blocks:?}");
        let (_, id, width, height) = inline.first().copied().expect("inline slot");
        assert!(
            id != 0 && width == 8 && height == 4,
            "inline data image resolved, not a tombstone: {blocks:?}"
        );
        let figures = blocks.iter().filter(|(k, _, _)| k == "image").count();
        assert_eq!(figures, 2, "both figures resolve too: {blocks:?}");
    }

    #[test]
    fn the_same_image_referenced_twice_is_decoded_once() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[
                    ("one", "<p>a</p><img src=\"pic.png\"/>"),
                    ("two", "<img src=\"pic.png\"/><p>b</p>"),
                ],
                &[("pic.png", &png)],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks(&mut storage, &prepared);
        let images: std::vec::Vec<_> = blocks.iter().filter(|(k, _)| k == "image").collect();
        assert_eq!(images.len(), 2, "both references page: {blocks:?}");
        assert_eq!(images[0], images[1], "same id and dims");
        let fims = storage
            .files()
            .keys()
            .filter(|k| k.ends_with(".fim"))
            .count();
        assert_eq!(fims, 1, "one pixel file for both references");
    }

    #[test]
    fn a_missing_or_undecodable_image_is_skipped_without_failing_the_book() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[(
                    "s",
                    "<p>start</p><img src=\"gone.png\"/>\
                     <img src=\"bad.jpg\"/><p>end</p>",
                )],
                // `bad.jpg` exists but is not a decodable image.
                &[("bad.jpg", b"\xFF\xD8not really a jpeg")],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks(&mut storage, &prepared);
        // A figure whose probe fails stays a zeroed tombstone record (its
        // placeholder was spliced before the paced probe could tell — see
        // `splice_figures`); the paginator lays a zero-dim image out as
        // nothing, so the page reads as text only.
        assert_eq!(
            blocks,
            std::vec![
                ("p".to_string(), "start".to_string()),
                ("image".to_string(), "0x0 id=00000000".to_string()),
                ("image".to_string(), "0x0 id=00000000".to_string()),
                ("p".to_string(), "end".to_string()),
            ],
            "text flows on around the zeroed tombstones"
        );
        assert_eq!(
            storage
                .files()
                .keys()
                .filter(|k| k.ends_with(".fim"))
                .count(),
            0
        );
    }

    /// One decoded block flattened for asserting: kind, text, and its inline
    /// images as `(at, id, width, height)`.
    type DecodedBlock = (String, String, std::vec::Vec<(u32, u32, u16, u16)>);

    /// Every decoded block, flattened — so inline-image resolution can be
    /// asserted alongside block structure.
    fn decoded_blocks_inline(
        storage: &mut dyn Storage,
        prepared: &Prepared,
    ) -> std::vec::Vec<DecodedBlock> {
        let mut doc =
            SectionedDocument::new(prepared.cache_dir.clone(), prepared.marker.clone(), storage);
        let mut out = std::vec::Vec::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, storage, &mut buf).expect("decode") {
            let (kind, text, inline) = match &read.block {
                crate::doc::Block::Paragraph(t) => (
                    "p",
                    t.runs.iter().map(|r| r.text).collect::<String>(),
                    t.inline_images()
                        .iter()
                        .map(|i| (i.at, i.image.id.raw(), i.image.width, i.image.height))
                        .collect(),
                ),
                crate::doc::Block::Image(image) => (
                    "image",
                    std::format!("{}x{}", image.width, image.height),
                    std::vec::Vec::new(),
                ),
                _ => ("other", String::new(), std::vec::Vec::new()),
            };
            out.push((kind.to_string(), text, inline));
            at = read.next;
        }
        out
    }

    #[test]
    fn a_mid_paragraph_image_flows_inline_in_the_cache() {
        // The `<img>` stays inside its paragraph (one block, a sentinel where
        // the image goes) rather than splitting the prose into three blocks —
        // and its dimensions resolve into the inline table.
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>before<img src=\"pic.png\">after</p>")],
                &[("pic.png", &png)],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks_inline(&mut storage, &prepared);
        assert_eq!(blocks.len(), 1, "one paragraph, not split: {blocks:?}");
        assert_eq!(blocks[0].0, "p");
        assert_eq!(blocks[0].1, "before\u{FFFC}after");
        assert_eq!(blocks[0].2.len(), 1, "one resolved inline image");
        let (at, _id, w, h) = blocks[0].2[0];
        assert_eq!(at, "before".len() as u32, "anchored at the sentinel");
        assert_eq!((w, h), (4, 2), "resolved to the source size");
        assert_eq!(
            storage
                .files()
                .keys()
                .filter(|k| k.ends_with(".fim"))
                .count(),
            1
        );
    }

    #[test]
    fn a_figure_before_an_inline_paragraph_both_resolve() {
        // The figure splices a record *before* the paragraph, shifting the
        // inline slot's byte offset. The builder must patch the shifted slot —
        // an off-by-one here would corrupt the paragraph record.
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<img src=\"fig.png\"><p>a<img src=\"inl.png\">b</p>")],
                &[("fig.png", &png), ("inl.png", &png)],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks_inline(&mut storage, &prepared);
        assert_eq!(blocks.len(), 2, "a figure then a paragraph: {blocks:?}");
        assert_eq!(blocks[0].0, "image", "the figure is its own record");
        assert_eq!(blocks[1].0, "p");
        assert_eq!(blocks[1].1, "a\u{FFFC}b", "paragraph intact, not corrupted");
        assert_eq!(blocks[1].2.len(), 1, "the inline slot resolved");
        assert_eq!(blocks[1].2[0].0, 1, "anchored after 'a'");
        assert_eq!((blocks[1].2[0].2, blocks[1].2[0].3), (4, 2));
    }

    #[test]
    fn an_undecodable_inline_image_is_a_tombstone() {
        // A mid-paragraph image that fails to decode leaves the paragraph whole
        // with no resolved inline entry — the sentinel is an invisible gap, the
        // prose flows on, and no pixel file is written.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>a<img src=\"bad.jpg\">b</p>")],
                &[("bad.jpg", b"\xFF\xD8not really a jpeg")],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks_inline(&mut storage, &prepared);
        assert_eq!(blocks.len(), 1, "paragraph not split: {blocks:?}");
        assert_eq!(blocks[0].1, "a\u{FFFC}b");
        assert!(blocks[0].2.is_empty(), "the failed image is a tombstone");
        assert_eq!(
            storage
                .files()
                .keys()
                .filter(|k| k.ends_with(".fim"))
                .count(),
            0
        );
    }

    #[test]
    fn inline_image_probes_stay_within_the_per_step_io_budget() {
        // Pacing: an equation-dense paragraph must probe at most one inline image
        // per step. Each probe is a couple of FAT directory scans on device, so
        // bursting eight of them into the paragraph's flush step would freeze the
        // loop; the budget below catches that. The dense paragraph lives in a
        // later section so the *builder* decodes it (the open only reveals the
        // small first section).
        const MAX_OPENS_PER_STEP: u64 = 12;
        let png = tiny_png();
        let names: std::vec::Vec<String> = (0..8).map(|i| std::format!("e{i}.png")).collect();
        let mut body = std::string::String::from("<p>");
        for (i, name) in names.iter().enumerate() {
            body.push_str(&std::format!("w{i}<img src=\"{name}\">"));
        }
        body.push_str("z</p>");
        let images: std::vec::Vec<(&str, &[u8])> =
            names.iter().map(|n| (n.as_str(), png.as_slice())).collect();
        let epub = epub::tests::build_epub_with_images(
            &[("cover", "<p>cover</p>"), ("dense", &body)],
            &images,
        );

        let mut storage = SyncEnv::new(CountingStorage::default());
        storage.with_sync(|s, _| s.inner.seed("/book.epub", &epub));
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        storage.take(); // the open has its own budget, asserted elsewhere
        let builder = prepared
            .build
            .as_mut()
            .expect("the dense section still decodes");
        let mut worst_opens = 0u64;
        let mut steps = 0u32;
        loop {
            let step = builder.step().expect("step");
            worst_opens = worst_opens.max(storage.take().opens);
            steps += 1;
            assert!(steps < 100_000, "must terminate");
            if step.finished {
                break;
            }
        }
        assert!(
            worst_opens <= MAX_OPENS_PER_STEP,
            "a step performed {worst_opens} path-opens (budget {MAX_OPENS_PER_STEP}) — \
             inline-image probes are not paced one per step"
        );
        // Every inline image still resolved.
        let blocks = decoded_blocks_inline(&mut storage, &prepared);
        let inline_total: usize = blocks.iter().map(|b| b.2.len()).sum();
        assert_eq!(inline_total, 8, "every inline image resolved: {blocks:?}");
    }

    /// A `w`×`h` 8-bit grayscale PNG of incompressible noise — a stand-in for
    /// the multi-megabyte charts real books carry.
    pub(super) fn noise_png(w: u32, h: u32) -> std::vec::Vec<u8> {
        let mut raw = std::vec::Vec::new();
        let mut lcg = 0x1234_5678u32;
        for _ in 0..h {
            raw.extend_from_slice(&[0u8]); // filter: None
            for _ in 0..w {
                lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                raw.push((lcg >> 24) as u8);
            }
        }
        let mut png = std::vec::Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']);
        let chunk = |out: &mut std::vec::Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0; 4]);
        };
        let mut ihdr = std::vec::Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(
            &mut png,
            b"IDAT",
            &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 1),
        );
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn a_multi_megabyte_deflated_chart_streams_through_the_build() {
        // Chart-heavy real books DEFLATE multi-MB PNGs inside the ZIP; the
        // decode must stream them (never buffer compressed or raw whole) and
        // still produce the scaled record. Regression: a 1 MiB buffered-entry
        // cap used to skip these images silently.
        let png = noise_png(1200, 1600);
        assert!(png.len() > 1024 * 1024, "fixture must exceed the old cap");

        let mut storage = SyncEnv::new(MemStorage::default());
        let small = tiny_png();
        // `build_zip` DEFLATEs odd entries; the dummy first image parks the
        // big one on an odd index so it takes the streamed-inflate path.
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>a</p><img src=\"big.png\"/><p>b</p>")],
                &[("dummy.png", &small), ("big.png", &png)],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks(&mut storage, &prepared);
        let image = blocks
            .iter()
            .find(|(k, _)| k == "image")
            .unwrap_or_else(|| panic!("big chart must produce a record: {blocks:?}"));
        assert!(
            image.1.starts_with("480x640 "),
            "scaled to the content width: {}",
            image.1
        );
        let id = crate::doc::ImageId::from_raw(
            u32::from_str_radix(image.1.rsplit_once("id=").expect("id").1, 16).expect("hex"),
        );
        let loaded =
            image::load(&prepared.cache_dir, id, usize::MAX, &mut storage).expect("fim loads");
        assert_eq!((loaded.width(), loaded.height()), (480, 640));
    }

    /// A book shaped like the ones that hurt on hardware: many tiny inline
    /// images (equations) plus multi-megabyte DEFLATEd charts. Image count is
    /// sized so the scan-cost guard discriminates layouts: flat, 120 `.fim`s
    /// in one directory put every late image op past ~130 scanned entries;
    /// bucketed they stay under the budget.
    fn hostile_image_epub() -> std::vec::Vec<u8> {
        let tiny = tiny_png();
        let chart = noise_png(1200, 1600);
        let mut dense = std::string::String::from("<p>intro</p>");
        for i in 0..120 {
            dense.push_str(&std::format!("<p>eq {i}</p><img src=\"t{i}.png\"/>"));
        }
        let mut images: std::vec::Vec<(std::string::String, &[u8])> = (0..120)
            .map(|i| (std::format!("t{i}.png"), tiny.as_slice()))
            .collect();
        images.push(("c1.png".to_string(), chart.as_slice()));
        images.push(("c2.png".to_string(), chart.as_slice()));
        let image_refs: std::vec::Vec<(&str, &[u8])> =
            images.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        epub::tests::build_epub_with_images(
            &[
                ("dense", &dense),
                (
                    "charts",
                    "<p>a</p><img src=\"c1.png\"/><p>b</p><img src=\"c2.png\"/><p>c</p>",
                ),
            ],
            &image_refs,
        )
    }

    /// Per-background-step storage I/O ceilings. On the device every *open*
    /// (path lookup) is a FAT directory scan costing ~100–200 ms, so opens per
    /// step is the direct proxy for how long a step blocks input — the bug
    /// class where whole-image decode steps froze the reader for seconds.
    /// Budgets carry headroom over the measured maxima (~2×); a regression
    /// that multiplies per-step I/O trips them long before hardware does.
    ///
    /// The `scanned` budget is the scan-*length* model on top of the open
    /// count: it is what pins the bucketed `.fim` layout (#36). Measured on
    /// this fixture: 44 entries worst-step bucketed, 130 flat — a change
    /// that piles the pixel files back into one directory fails it outright.
    #[test]
    fn background_steps_stay_within_the_storage_io_budget() {
        const MAX_OPENS_PER_STEP: u64 = 12;
        const MAX_OPS_PER_STEP: u64 = 40;
        const MAX_BYTES_PER_STEP: u64 = 192 * 1024;
        const MAX_SCANNED_PER_STEP: u64 = 88;

        let mut storage = SyncEnv::new(CountingStorage::default());
        storage.with_sync(|s, _| s.inner.seed("/book.epub", &hostile_image_epub()));
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        storage.take(); // the open has its own (coarser) budget below

        let builder = prepared.build.as_mut().expect("build in progress");
        let mut worst = StorageOps::default();
        let mut fim_probes = 0;
        let mut steps = 0u32;
        loop {
            let step = builder.step().expect("step");
            let used = storage.take();
            worst.ops = worst.ops.max(used.ops);
            worst.opens = worst.opens.max(used.opens);
            worst.bytes = worst.bytes.max(used.bytes);
            worst.scanned = worst.scanned.max(used.scanned);
            fim_probes += used.fim_probes;
            steps += 1;
            assert!(steps < 100_000, "must terminate");
            if step.finished {
                break;
            }
        }
        assert!(
            worst.opens <= MAX_OPENS_PER_STEP,
            "a step performed {} path-opens (budget {MAX_OPENS_PER_STEP}) — \
             each is a FAT directory scan on device",
            worst.opens
        );
        assert!(
            worst.ops <= MAX_OPS_PER_STEP,
            "a step performed {} storage ops (budget {MAX_OPS_PER_STEP})",
            worst.ops
        );
        assert!(
            worst.bytes <= MAX_BYTES_PER_STEP,
            "a step moved {} bytes (budget {MAX_BYTES_PER_STEP})",
            worst.bytes
        );
        assert!(
            worst.scanned <= MAX_SCANNED_PER_STEP,
            "a step scanned {} directory entries (budget {MAX_SCANNED_PER_STEP}) — \
             the flat pre-bucketing cache layout blows this: every op on a \
             `.fim` re-scanned a directory holding all of them",
            worst.scanned
        );
        assert_eq!(
            fim_probes, 0,
            "cold-cache metadata work must not grow with missing image count"
        );
    }

    /// The open itself is the archive walk only — it decodes nothing (#48), so
    /// its ceiling is tight: a regression that pulls a cover decode (or a
    /// per-image directory storm) back into the open trips it at once.
    /// Measured: 9 path-opens on this fixture.
    #[test]
    fn opening_a_chart_heavy_book_stays_within_the_storage_io_budget() {
        const MAX_OPENS_ON_OPEN: u64 = 20;

        let mut storage = SyncEnv::new(CountingStorage::default());
        storage.with_sync(|s, _| s.inner.seed("/book.epub", &hostile_image_epub()));
        let env = storage.clone();
        let _prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let used = storage.take();
        assert!(
            used.opens <= MAX_OPENS_ON_OPEN,
            "open performed {} path-opens (budget {MAX_OPENS_ON_OPEN})",
            used.opens
        );
    }

    #[test]
    fn a_resumed_build_reuses_the_decoded_image_of_a_committed_section() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[
                    ("one", "<p>a</p><img src=\"pic.png\"/>"),
                    ("two", "<p>b</p>"),
                ],
                &[("pic.png", &png)],
            ),
        );
        // Open, then drive the build until section 0 commits — which now
        // requires its image pixels to be fully written, not just its text.
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let marker = prepared.marker.clone();
        {
            let builder = prepared.build.as_mut().expect("build in progress");
            let mut guard = 0;
            while read_cache_state(&marker, &mut storage).complete < 1 {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 10_000, "section 0 must commit");
            }
        }
        let fim_path = storage
            .files()
            .keys()
            .find(|k| k.ends_with(".fim"))
            .cloned()
            .expect("image decoded before the section committed");
        let fim_before = storage.files().get(&fim_path).cloned().expect("fim");
        assert_eq!(
            image::Manifest::load(&prepared.cache_dir, false, &mut storage).len(),
            1,
            "the complete image is durable in the manifest"
        );
        drop(prepared); // close mid-book

        let env = storage.clone();

        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        assert_eq!(
            storage.files().get(&fim_path),
            Some(&fim_before),
            "resume must not re-decode the image of a committed section"
        );
        let blocks = decoded_blocks(&mut storage, &reopened);
        assert!(
            blocks.iter().any(|(k, _)| k == "image"),
            "the image still pages after the resume: {blocks:?}"
        );
    }

    #[test]
    fn a_partial_reopen_resolves_completed_images_without_fim_probes() {
        let png = tiny_png();
        let mut storage = SyncEnv::new(CountingStorage::default());
        storage.with_sync(|s, _| {
            s.inner.seed(
                "/book.epub",
                &epub::tests::build_epub_with_images(
                    &[
                        ("one", "<p>a</p><img src=\"pic.png\"/>"),
                        ("two", "<p>b</p><img src=\"pic.png\"/>"),
                    ],
                    &[("pic.png", &png)],
                ),
            );
        });
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let marker = prepared.marker.clone();
        while read_cache_state(&marker, &mut storage).complete < 1 {
            prepared
                .build
                .as_mut()
                .expect("partial build")
                .step()
                .expect("step");
        }
        drop(prepared);
        storage.take();

        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        while let Some(builder) = reopened.build.as_mut() {
            if builder.is_finished() {
                break;
            }
            builder.step().expect("step");
        }
        assert_eq!(
            storage.take().fim_probes,
            0,
            "the partial build must answer from its manifest"
        );
    }

    #[test]
    fn marker_round_trips_with_and_without_an_extra_run() {
        let mut storage = SyncEnv::new(MemStorage::default());
        drive(write_marker(
            "/m.don",
            3,
            10,
            Some(SectionRun::new(6, 2)),
            true,
            &mut storage,
        ))
        .unwrap();
        let mut marker = [0; MARKER_CAP];
        let n = Storage::read_file(&mut storage, "/m.don", &mut marker).unwrap();
        assert_eq!(
            marker.get(..n),
            Some(std::format!("{CACHE_FORMAT} 3 10 6 2").as_bytes()),
            "the typed run must not change the marker format"
        );
        assert_eq!(
            read_marker("/m.don", &mut storage),
            Some(CacheState {
                complete: 3,
                total: 10,
                extra: Some(SectionRun::new(6, 2)),
            })
        );
        drive(write_marker("/m.don", 10, 10, None, true, &mut storage)).unwrap();
        assert_eq!(
            read_marker("/m.don", &mut storage),
            Some(CacheState {
                complete: 10,
                total: 10,
                extra: None,
            })
        );

        drive(write_marker("/m.don", 3, 10, None, false, &mut storage)).unwrap();
        assert_eq!(
            read_marker("/m.don", &mut storage),
            None,
            "a normal open must rebuild after a forced run"
        );
        assert_eq!(
            read_cache_state("/m.don", &mut storage),
            CacheState {
                complete: 3,
                total: 10,
                extra: None,
            },
            "the active forced run must remain readable"
        );
        // The pre-run three-field marker still parses (no format break).
        storage.seed("/m.don", std::format!("{CACHE_FORMAT} 2 5").as_bytes());
        assert_eq!(
            read_marker("/m.don", &mut storage),
            Some(CacheState {
                complete: 2,
                total: 5,
                extra: None,
            })
        );
    }

    #[test]
    fn typed_restore_state_adds_no_storage_overhead() {
        assert_eq!(
            core::mem::size_of::<SectionRun>(),
            core::mem::size_of::<(usize, usize)>()
        );
        assert_eq!(
            core::mem::size_of::<SectionOffset>(),
            core::mem::size_of::<(usize, u64)>()
        );
        assert!(
            core::mem::size_of::<Option<RestoreTarget>>()
                <= core::mem::size_of::<(Option<(usize, u64)>, bool)>()
        );
    }

    #[test]
    fn a_nonsense_extra_run_is_dropped_but_the_prefix_is_kept() {
        let mut storage = SyncEnv::new(MemStorage::default());
        // Run overlapping the prefix, and one past the total: both dropped.
        for bad in [
            std::format!("{CACHE_FORMAT} 3 10 2 4"),
            std::format!("{CACHE_FORMAT} 3 10 8 5"),
        ] {
            storage.seed("/m.don", bad.as_bytes());
            assert_eq!(
                read_marker("/m.don", &mut storage),
                Some(CacheState {
                    complete: 3,
                    total: 10,
                    extra: None,
                }),
                "for marker {bad:?}"
            );
        }
    }

    #[test]
    fn marker_rejects_partial_or_trailing_fields() {
        let mut storage = SyncEnv::new(MemStorage::default());
        for bad in [
            std::format!("{CACHE_FORMAT} 3 10 6"),
            std::format!("{CACHE_FORMAT} 3 10 6 2 trailing"),
        ] {
            storage.seed("/m.don", bad.as_bytes());
            assert_eq!(
                read_marker("/m.don", &mut storage),
                None,
                "for marker {bad:?}"
            );
        }
    }

    #[test]
    fn cache_state_decoded_readable_and_in_flight_cover_the_run() {
        let state = CacheState {
            complete: 2,
            total: 8,
            extra: Some(SectionRun::new(4, 2)),
        };
        // Decoded: the prefix and the run, nothing else.
        for (section, decoded) in [
            (0, true),
            (1, true),
            (2, false),
            (3, false),
            (4, true),
            (5, true),
            (6, false),
        ] {
            assert_eq!(state.decoded(section), decoded, "section {section}");
        }
        // In-flight: the run's leading edge while it still marches forward…
        assert_eq!(state.in_flight(), 6);
        assert!(state.readable(6));
        assert!(
            !state.readable(2),
            "the backfill target is not readable yet"
        );
        // …and the prefix edge once the run has reached the end of the book.
        let backfilling = CacheState {
            complete: 2,
            total: 8,
            extra: Some(SectionRun::new(4, 4)),
        };
        assert_eq!(backfilling.in_flight(), 2);
    }

    #[test]
    fn target_section_images_decode_saved_page_first() {
        // Two figures in the target section — one early, one late. With the
        // saved place between them, the late figure (the one on the page being
        // restored) must reach its pixel decode first.
        let mut storage = SyncEnv::new(MemStorage::default());
        let png = tiny_png();
        let filler = "The quick brown fox jumps over the lazy dog. ".repeat(60);
        let body = std::format!(
            "<img src=\"early.png\"/><p>{filler}</p><img src=\"late.png\"/><p>tail</p>"
        );
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", &body)],
                &[("early.png", &png), ("late.png", &png)],
            ),
        );
        // Target: mid-section, past the filler's early records but before the
        // late figure — i.e. "the saved page shows the late figure".
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(0, 1_000)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let mut fims_in_order: std::vec::Vec<String> = std::vec::Vec::new();
        if let Some(builder) = prepared.build.as_mut() {
            let mut guard = 0;
            while !builder.is_finished() {
                builder.step().expect("step");
                for key in storage.files().keys() {
                    if key.ends_with(".fim") && !fims_in_order.iter().any(|k| k == key) {
                        fims_in_order.push(key.clone());
                    }
                }
                guard += 1;
                assert!(guard < 100_000, "must terminate");
            }
        }
        assert_eq!(fims_in_order.len(), 2, "both figures decoded");

        // Map each pixel file back to its document order: the late figure is
        // the second image record in the decoded cache.
        let blocks = decoded_blocks(&mut storage, &prepared);
        let ids: std::vec::Vec<String> = blocks
            .iter()
            .filter(|(kind, _)| kind == "image")
            .map(|(_, text)| {
                let id = text.rsplit_once("id=").expect("id").1;
                image::fim_path(
                    &prepared.cache_dir,
                    crate::doc::ImageId::from_raw(u32::from_str_radix(id, 16).expect("hex")),
                )
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert_eq!(
            fims_in_order.first(),
            ids.get(1),
            "the saved page's (late) figure decodes before the chapter's earlier one"
        );
    }

    #[test]
    fn target_page_flushes_before_the_next_batch_and_following_image_probe() {
        use crate::doc::paginate::Pager;
        use crate::doc::structured::section_position;
        use crate::doc::Position;
        use crate::typography::{Font, ReadSize};
        use std::boxed::Box;

        let prose = "The restored page needs enough ordinary prose to fill the panel before the following figure is measured. ";
        let mut body = String::new();
        for i in 0..320 {
            if i == 190 {
                body.push_str("<img src=\"after.png\"/>");
            }
            body.push_str(&std::format!("<p>Boundary paragraph {i}. {prose}</p>"));
        }
        let png = tiny_png();
        let epub = epub::tests::build_epub_with_images(
            &[("body", body.as_str())],
            &[("after.png", png.as_slice())],
        );

        // Learn the real first flush boundary from a normal decode. The figure
        // sits later in the same would-be second batch.
        let mut before_image = std::vec::Vec::new();
        for i in 0..190 {
            crate::doc::structured::write_paragraph(
                &mut before_image,
                &std::format!("Boundary paragraph {i}. {prose}"),
                &[],
                &[],
                false,
            )
            .unwrap();
        }
        let following_image = before_image.len() as u64;
        let mut baseline = SyncEnv::new(MemStorage::default());
        baseline.seed("/book.epub", &epub);
        let env = baseline.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut baseline,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open baseline");
        let section = section_file(&prepared.cache_dir, 0);
        while !prepared
            .build
            .as_mut()
            .expect("build")
            .step()
            .unwrap()
            .revealed
        {}
        let boundary = baseline.files().get(&section).expect("first flush").len() as u64;
        assert!(
            following_image < boundary + FLUSH_BYTES as u64,
            "the following image must precede the next normal flush"
        );
        drop(prepared);

        // Cold targeted decode: trial-layout each reveal exactly as the reader
        // does, then acknowledge the first complete page back to the builder.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &epub);
        let env = storage.clone();
        let mut restored = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(0, boundary)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open restore");
        let mut pager = Pager::open(
            Box::new(SectionedDocument::new(
                restored.cache_dir.clone(),
                restored.marker.clone(),
                &mut storage,
            )),
            480,
            650,
            Font::Reading(ReadSize::Large),
            &mut storage,
        );
        let position = Position {
            block: section_position(0, boundary),
            within: 0,
        };
        let builder = restored.build.as_mut().expect("targeted build");
        let revealed_at = loop {
            let step = builder.step().expect("step");
            if step.revealed {
                pager.seek(&mut storage, position);
                if pager.item_count() > 0 && !pager.at_end() {
                    builder.target_page_complete();
                    break storage.files().get(&section).expect("section").len() as u64;
                }
            }
        };

        assert!(
            revealed_at < boundary + FLUSH_BYTES as u64,
            "complete page must reveal before another full batch: {revealed_at}"
        );
        assert!(
            revealed_at <= following_image,
            "records after the complete page need not be flushed: {revealed_at} > {following_image}"
        );
        assert!(
            storage.with_sync(|s, _| s.dirs.iter().all(|path| {
                path == FERRIS_DIR || path == CACHE_DIR || path == &restored.cache_dir
            })),
            "the following image must not be probed before reveal"
        );
        let next_reveal = loop {
            if builder.step().unwrap().revealed {
                break storage.files().get(&section).unwrap().len() as u64;
            }
        };
        assert!(
            next_reveal - revealed_at >= FLUSH_BYTES as u64,
            "normal batching resumes after the page lands"
        );
    }

    #[test]
    fn target_fragment_skips_a_large_image_prefix_and_keeps_canonical_untrusted() {
        use crate::doc::paginate::Pager;
        use crate::doc::structured::section_position;
        use crate::doc::{ImageRef, Position};
        use crate::typography::{Font, ReadSize};
        use std::boxed::Box;

        const PREFIX_IMAGES: usize = 320;
        let prose =
            "A prefix paragraph whose encoded bytes count toward the saved canonical offset.";
        let mut body = String::new();
        let mut canonical_prefix = std::vec::Vec::new();
        let placeholder = ImageRef {
            id: crate::doc::ImageId::NONE,
            width: 0,
            height: 0,
        };
        let names: std::vec::Vec<String> = (0..PREFIX_IMAGES)
            .map(|i| std::format!("pre-{i}.png"))
            .collect();
        for (i, name) in names.iter().enumerate() {
            body.push_str(&std::format!(
                "<img src=\"{name}\"/><p>Prefix {i}. {prose}</p>"
            ));
            crate::doc::structured::write_image(&mut canonical_prefix, placeholder).unwrap();
            crate::doc::structured::write_paragraph(
                &mut canonical_prefix,
                &std::format!("Prefix {i}. {prose}"),
                &[],
                &[],
                false,
            )
            .unwrap();
        }
        let target = canonical_prefix.len() as u64;
        let target_prose = "Saved-page prose repeats enough times to fill the display before the canonical second pass reaches this offset. ".repeat(30);
        body.push_str(&std::format!(
            "<p>Target page. <img src=\"target.png\"/>{target_prose}</p>"
        ));
        body.push_str(&std::format!("<p>{target_prose}</p>"));
        let png = tiny_png();
        let mut images: std::vec::Vec<(&str, &[u8])> = names
            .iter()
            .map(|name| (name.as_str(), png.as_slice()))
            .collect();
        images.push(("target.png", png.as_slice()));
        let epub = epub::tests::build_epub_with_images(&[("large", body.as_str())], &images);

        let mut storage = SyncEnv::new(CountingStorage::default());
        storage.with_sync(|s, _| s.inner.seed("/book.epub", &epub));
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::fast_fragment(0, target)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open fast restore");
        let fragment = prepared.fragment.clone().expect("target fragment");
        let section = section_file(&prepared.cache_dir, 0);
        storage.take();

        let mut pager = Pager::open(
            Box::new(SectionedDocument::with_fragment(
                prepared.cache_dir.clone(),
                prepared.marker.clone(),
                prepared.fragment.clone(),
                &mut storage,
            )),
            480,
            650,
            Font::Reading(ReadSize::Large),
            &mut storage,
        );
        let saved = Position {
            block: section_position(0, target),
            within: 0,
        };
        let builder = prepared.build.as_mut().expect("build");
        loop {
            let step = builder.step().expect("fast slice");
            if step.revealed {
                pager.seek(&mut storage, saved);
                if pager.item_count() > 0 && !pager.at_end() {
                    builder.target_page_complete();
                    break;
                }
            }
        }

        let ops = storage.take();
        let (canonical_len, fragment_len, fim_files) = storage.with_sync(|s, _| {
            (
                s.inner.files.get(&section).map_or(0, std::vec::Vec::len),
                s.inner
                    .files
                    .get(&fragment.path)
                    .map_or(0, std::vec::Vec::len),
                s.inner
                    .files
                    .keys()
                    .filter(|path| path.ends_with(".fim"))
                    .count(),
            )
        });
        assert_eq!(
            canonical_len, 0,
            "partial canonical section stays untrusted"
        );
        assert!(fragment_len > 0 && fragment_len < target as usize / 4);
        assert_eq!(fim_files, 0, "no pre-target pixel job was allocated");
        assert!(
            ops.ops < PREFIX_IMAGES as u64,
            "{PREFIX_IMAGES} pre-target images caused {} storage operations",
            ops.ops
        );
        assert!(
            ops.bytes < epub.len() as u64 / 2,
            "fast landing moved {} bytes for a {}-byte archive",
            ops.bytes,
            epub.len()
        );

        let mut slices = 0;
        while !builder.is_decoded(0) {
            builder.step().expect("canonical slice");
            slices += 1;
            assert!(slices < 20_000, "canonical rebuild did not finish");
        }
        let canonical_len =
            storage.with_sync(|s, _| s.inner.files.get(&section).map_or(0, std::vec::Vec::len));
        assert!(
            canonical_len > target as usize,
            "canonical section replaces the fragment"
        );
        pager.seek(&mut storage, saved);
        assert!(pager.item_count() > 0, "same saved offset stays readable");
    }

    #[test]
    fn the_first_prev_after_a_cached_deep_resume_stays_within_an_io_budget() {
        use crate::doc::paginate::Pager;
        use crate::doc::structured::section_position;
        use crate::doc::Position;
        use crate::typography::{Font, ReadSize};

        // A fully-cached 30-section book, reopened at a place near its end with
        // no page-map (the post-format-bump first session). The first Prev
        // rebuilds page history — which must replay a *bounded* stretch, not
        // the whole book: the unbounded replay read every section from page 1
        // and froze the reader for minutes on device (seen on the X3).
        let filler = "A steady paragraph of plain prose for the budget test. ".repeat(20);
        let bodies: std::vec::Vec<String> = (0..30)
            .map(|n| {
                (0..7)
                    .map(|i| std::format!("<p>S{n}p{i}. {filler}</p>"))
                    .collect()
            })
            .collect();
        let sections: std::vec::Vec<(&str, &str)> =
            bodies.iter().map(|b| ("s", b.as_str())).collect();
        let mut storage = SyncEnv::new(CountingStorage::default());
        storage.with_sync(|s, _| {
            s.inner
                .seed("/book.epub", &epub::tests::build_epub(&sections))
        });
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain_counting(&mut prepared, &mut storage);
        let full_decode = storage.take();

        let doc = alloc::boxed::Box::new(SectionedDocument::new(
            prepared.cache_dir.clone(),
            prepared.marker.clone(),
            &mut storage,
        ));
        let mut pager = Pager::open(doc, 480, 700, Font::Reading(ReadSize::Large), &mut storage);
        pager.seek(
            &mut storage,
            Position {
                block: section_position(28, 0),
                within: 0,
            },
        );
        assert!(pager.item_count() > 0, "the deep seek lands");
        storage.take();

        assert!(pager.prev_page(&mut storage), "Prev turns the page");
        let prev = storage.take();
        // This fixture has page-sized paragraphs, so even windowed reads cost
        // roughly one 8 KB fill per page: the bounded walk reads ~0.3 MB, while
        // an unbounded whole-book replay reads ~1.9 MB. The ceilings sit ~2×
        // above the bounded cost — an unbounded regression blows through them
        // several times over. (`full_decode` pins the fixture at real size so
        // the gap can't silently shrink.)
        assert!(
            full_decode.bytes > 300_000,
            "fixture too small to distinguish bounded from unbounded: {} bytes",
            full_decode.bytes
        );
        assert!(
            prev.bytes < 700_000,
            "first Prev read {} bytes — an unbounded whole-book replay",
            prev.bytes
        );
        assert!(
            prev.opens < 200,
            "first Prev performed {} path-opens — must stay a bounded replay",
            prev.opens
        );
    }

    /// [`drain`] over a [`CountingStorage`] (the helper is typed to MemStorage).
    fn drain_counting(prepared: &mut Prepared, _storage: &mut SyncEnv<CountingStorage>) {
        if let Some(builder) = &mut prepared.build {
            while !builder.is_finished() {
                builder.step().expect("step");
            }
        }
        prepared.build = None;
    }

    #[test]
    fn a_broken_epub_errors_and_writes_no_marker() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/bad.epub", b"not an epub");
        let env = storage.clone();
        assert!(open_epub(
            "/bad.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .is_err());
        assert!(storage.files().keys().all(|k| !k.ends_with(".don")));
    }

    /// A titled EPUB fixture and its sidecar path on storage.
    fn seed_titled_epub(storage: &mut SyncEnv<MemStorage>) -> String {
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_titled(
                "The Sidecar Papers",
                "Ann Author",
                &[("s", "<p>Some body text.</p>")],
            ),
        );
        let len = Storage::len(&mut *storage, "/book.epub").expect("len");
        cache_file(&cache_key("/book.epub", len), "met")
    }

    #[test]
    fn open_carries_the_metadata_and_writes_the_sidecar() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let met = seed_titled_epub(&mut storage);

        let env = storage.clone();

        let prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        assert_eq!(prepared.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(prepared.meta.author.as_deref(), Some("Ann Author"));
        assert_eq!(
            storage.files().get(&met).map(|v| v.as_slice()),
            Some(b"The Sidecar Papers\nAnn Author\n".as_slice()),
            "sidecar written next to the marker"
        );
    }

    #[test]
    fn a_complete_cache_serves_meta_from_the_sidecar_without_the_archive() {
        let mut storage = SyncEnv::new(MemStorage::default());
        seed_titled_epub(&mut storage);
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);

        // Clobber the EPUB (same length, so the cache key still matches): a
        // fast-path reopen must not touch the archive, only the sidecar.
        let len = Storage::len(&mut storage, "/book.epub").expect("len") as usize;
        storage.seed("/book.epub", &std::vec![0u8; len]);
        let env = storage.clone();
        let reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        assert!(reopened.build.is_none(), "complete cache reused");
        assert_eq!(reopened.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(reopened.meta.author.as_deref(), Some("Ann Author"));
    }

    #[test]
    fn a_missing_sidecar_on_a_complete_cache_is_backfilled() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let met = seed_titled_epub(&mut storage);
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);
        // A cache built by firmware that predates the sidecar.
        storage.remove_file(&met);

        let env = storage.clone();

        let reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        assert!(reopened.build.is_none(), "cache still complete");
        assert_eq!(
            reopened.meta.title.as_deref(),
            Some("The Sidecar Papers"),
            "metadata re-parsed from the archive"
        );
        assert!(storage.files().contains_key(&met), "sidecar backfilled");
    }

    #[test]
    fn a_failed_backfill_parse_leaves_the_sidecar_missing_for_a_retry() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let met = seed_titled_epub(&mut storage);
        let original = storage.files().get("/book.epub").cloned().expect("epub");
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        drain(&mut prepared, &mut storage);
        storage.remove_file(&met);

        // The backfill parse fails (the archive is garbage of the same
        // length): the open still succeeds, but no blank sidecar is cached —
        // "no metadata" must never be recorded from a failed read.
        storage.seed("/book.epub", &std::vec![0u8; original.len()]);
        let env = storage.clone();
        let reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        assert!(reopened.build.is_none(), "cache still complete");
        assert_eq!(reopened.meta, BookMeta::default());
        assert!(
            !storage.files().contains_key(&met),
            "a failed parse must not cache a blank sidecar"
        );

        // Once the archive reads again, the next open backfills for real.
        storage.seed("/book.epub", &original);
        let env = storage.clone();
        let healed = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("heal");
        assert_eq!(healed.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert!(storage.files().contains_key(&met), "sidecar backfilled");
    }

    #[test]
    fn a_book_without_metadata_writes_a_blank_sidecar() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &sample_epub());
        let len = Storage::len(&mut storage, "/book.epub").expect("len");
        let met = cache_file(&cache_key("/book.epub", len), "met");

        let env = storage.clone();

        let prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        assert_eq!(prepared.meta, BookMeta::default());
        assert_eq!(
            storage.files().get(&met).map(|v| v.as_slice()),
            Some(b"\n\n".as_slice()),
            "blank sidecar recorded so later opens don't re-parse"
        );
    }

    #[test]
    fn book_meta_reads_the_sidecar_and_is_none_before_any_open() {
        let mut storage = SyncEnv::new(MemStorage::default());
        seed_titled_epub(&mut storage);
        assert_eq!(
            book_meta("/book.epub", &mut storage),
            None,
            "no sidecar before the first open"
        );

        let env = storage.clone();

        open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let meta = book_meta("/book.epub", &mut storage).expect("sidecar");
        assert_eq!(meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(meta.author.as_deref(), Some("Ann Author"));
    }
}
