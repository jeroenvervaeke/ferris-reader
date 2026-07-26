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

mod coro;
mod epub;
#[cfg(test)]
pub(crate) use epub::tests::{count_allocations, with_refused_layout, with_refused_next};
pub mod image;
mod inflate;

pub use inflate::InflatePool;
pub mod pagemap;

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use core::future::Future;
use core::task::{Context, Poll, Waker};

use ferris_hal::{AsyncStorage, Storage, StorageError};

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
    #[allow(clippy::too_many_arguments)]
    fn open_epub(
        &self,
        epub_path: &str,
        storage: &mut dyn Storage,
        force: bool,
        image_width: u32,
        target: Option<(usize, u64)>,
        fast_target: bool,
        index_images: bool,
        window: RestoreWindow,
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
        force: bool,
        image_width: u32,
        target: Option<(usize, u64)>,
        fast_target: bool,
        index_images: bool,
        window: RestoreWindow,
        pool: &mut InflatePool,
    ) -> Result<Prepared, EpubError> {
        open_epub_with_fast_target(
            epub_path,
            storage,
            force,
            image_width,
            target,
            fast_target,
            index_images,
            window,
            pool,
            self.clone(),
        )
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

/// Prepare the EPUB at `epub_path` for reading: reuse a complete cache, resume a
/// partial one, or start a fresh build. The open itself decodes nothing — the
/// returned [`Builder`] is stepped in the caller's background slices, and its
/// first slices reveal the first page (#48). `force` (the "disable cache" debug
/// setting) ignores any existing cache and re-decodes from the start.
/// `image_width` is the widest the build stores an image's pixels (the reader's
/// content width — wider sources are downscaled at decode time, not on every
/// render).
///
/// `target` is the saved reading place as `(section, local byte offset)`, if
/// one exists past the decoded set: the build then decodes **that section
/// first, out of order** (recorded in the marker as an extra run), covers
/// `window` — roughly that many pages after and before the place, so the
/// reader's immediate Next and Prev both hit decoded content — then continues
/// forward to the end of the book and backfills the remaining earlier sections
/// last. A deeply-read book restores in one section's decode time instead of
/// the whole prefix's. The local offset anchors the window and orders the
/// target section's image decodes (the saved page's pictures first); it never
/// changes what is decoded.
#[allow(clippy::too_many_arguments)] // mirrors the erased EnvFactory signature
pub fn open_epub<E: DecodeEnv>(
    epub_path: &str,
    storage: &mut dyn Storage,
    force: bool,
    image_width: u32,
    target: Option<(usize, u64)>,
    window: RestoreWindow,
    pool: &mut inflate::InflatePool,
    env: E,
) -> Result<Prepared, EpubError> {
    open_epub_with_fast_target(
        epub_path,
        storage,
        force,
        image_width,
        target,
        false,
        true,
        window,
        pool,
        env,
    )
}

#[allow(clippy::too_many_arguments)] // mirrors the erased EnvFactory signature
fn open_epub_with_fast_target<E: DecodeEnv>(
    epub_path: &str,
    storage: &mut dyn Storage,
    force: bool,
    image_width: u32,
    target: Option<(usize, u64)>,
    fast_target: bool,
    index_images: bool,
    window: RestoreWindow,
    pool: &mut inflate::InflatePool,
    env: E,
) -> Result<Prepared, EpubError> {
    crate::profile_scope!("book.open_epub");
    let len = storage.len(epub_path)?;
    let key = cache_key(epub_path, len);
    let dir = cache_dir(&key);
    let marker = cache_file(&key, "don");
    let met = cache_file(&key, "met");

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
    let fast_target = fast_target && fragment_allowed;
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
    let epub = if index_images {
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
            fast_target,
            window,
        },
        !force,
        image_width,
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

/// One bounded outcome of [`Builder::step`].
#[derive(Debug, Clone, Copy)]
pub struct Step {
    /// This step wrote content bytes to a section file (a flush). The reader's
    /// background loop uses it to land the first page of *content* — an empty
    /// section (e.g. an image-only cover) does not count, so the reader never
    /// settles on a blank page.
    pub revealed: bool,
    /// The whole book is now decoded (no more work).
    pub finished: bool,
}

/// One queued image decode: where its raw bytes live, its `.fim` path, and
/// the section-local byte offset of the record referencing it (what the
/// target-page priority rotation sorts by). Just names — the front job's live
/// decoder state is a local of [`run_build`], built when the job reaches the
/// front.
struct ImageJob {
    id: u32,
    width: u16,
    height: u16,
    source: JobSource,
    path: String,
    at: u64,
}

/// Where a queued image's raw bytes come from: a resolved archive entry, or —
/// for a `data:` image (#55) — the payload's spill file in the cache
/// directory, written while the emitter streamed it.
enum JobSource {
    Entry(epub::ImageEntry),
    Data { path: String, len: u64 },
}

/// A `data:` image payload being spilled to the cache directory, ahead of
/// knowing its content id (the id needs the full payload). One is in flight
/// at most — the emitter streams payloads serially and stops at a drain
/// point when each completes.
struct DataSpill {
    path: String,
    written: u64,
    /// A write failed: keep draining (the emitter's protocol needs the bytes
    /// consumed) but drop the image at completion.
    failed: bool,
}

/// A completed `data:` payload's source file, closed against the emitter's
/// completion signal and waiting for its pending-image entry — which can
/// arrive a few build steps later, when the paragraph holding an *inline*
/// image finally flushes its record.
struct DataFile {
    id: u32,
    len: u64,
    path: String,
}

/// Most closed `data:` source files held while their pending entries are in
/// flight. A record holds at most [`MAX_INLINE_IMAGES`](crate::doc) inline
/// slots before it splits, so the genuine backlog is small; past the cap the
/// oldest is dropped (its image tombstones — pathological markup only).
const MAX_DATA_FILES: usize = 8;

/// How much of the book around a restored place decodes ahead of the far
/// tail: the reader's very next moves after landing are a page turn (or two
/// back), so the sections holding roughly this many pages on either side of
/// the place decode right after the place's own section — *before* the rest of
/// the book. Pages are estimated at [`APPROX_PAGE_BYTES`] of cache records; a
/// window only ever rounds up to whole sections (a section decodes whole).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreWindow {
    /// Pages *before* the restored place kept ready for immediate Prev.
    pub pages_before: u16,
    /// Pages *after* the restored place kept ready for immediate Next.
    pub pages_after: u16,
}

impl Default for RestoreWindow {
    fn default() -> Self {
        Self {
            pages_before: 2,
            pages_after: 5,
        }
    }
}

/// Rough cache-record bytes per rendered page (~20 lines of prose plus record
/// overhead at the default reading size) — the estimate that converts a
/// [`RestoreWindow`]'s page counts into byte budgets. Only steers decode
/// *order*, so being off by a factor costs nothing but a slightly wider or
/// narrower head start.
const APPROX_PAGE_BYTES: usize = 1024;

/// A resumable EPUB decoder: streams spine sections to per-section cache files,
/// one bounded slice ([`step`](Builder::step)) at a time, so the shell can
/// interleave it with the UI. Cheap to hold; drop it to stop decoding.
///
/// **Decode order.** Sequentially from section 0 by default. With a `target`
/// (a saved reading place past the decoded set), the target's section decodes
/// **first**; the build then covers the [`RestoreWindow`] — forward until
/// roughly `pages_after` pages past the place are durable, then *backward*
/// section by section until roughly `pages_before` pages precede it — so the
/// reader's immediate Next *and* Prev both hit decoded content. Only then does
/// it march forward to the last section and finally backfill the remaining
/// earlier ones. The out-of-order part stays one contiguous run `(start, len)`
/// in the marker (the backward step grows it downward), so an interrupted
/// build resumes without re-decoding any of it.
///
/// **Shape.** The decode itself is the [`run_build`] `async fn` — the compiler
/// generates the continuation state that a hand-rolled `step()` dispatcher
/// used to carry — driven one bounded slice per [`step`](Builder::step) by a
/// [`coro::StepMachine`]. This facade holds only what the reader observes
/// between slices: the last slice's schedule snapshot (yielded by the future
/// alongside each [`Step`]), plus what the eager open needs before the first
/// poll.
pub struct Builder {
    machine: coro::StepMachine<BuildYield, Result<BuildYield, EpubError>>,
    marker: String,
    reuse_images: bool,
    total: usize,
    /// Fully-cached contiguous prefix (sections `0..complete`), as of the last
    /// slice (state only changes inside a slice, so this is exact between
    /// steps — the same moments the old live fields were read).
    complete: usize,
    /// The out-of-order run of cached sections `(start, len)` beyond the
    /// prefix, as of the last slice.
    run: Option<(usize, usize)>,
    /// `(image id, slices spent)` of the in-flight image job as of the last
    /// slice — the `status` debug line's runaway-decode detector.
    image: (u32, u32),
    /// `(consumed, total)` compressed bytes of the section streaming as of
    /// the last slice — see [`section_progress`](Self::section_progress).
    section_bytes: (u64, u64),
    /// Whether the cursor section had nothing cached at construction — the
    /// eager-open signal, fixed before the first poll.
    fresh_start: bool,
    /// Reader-side view of the temporary target stream, fixed at construction.
    fragment: Option<TargetFragment>,
    /// The fast scan reached the source section's real tail, so a short saved
    /// last page is complete even though the canonical second pass is pending.
    fragment_complete: bool,
}

/// What each bounded slice of [`run_build`] yields: the slice outcome the
/// caller of [`Builder::step`] sees, plus the schedule snapshot the facade
/// serves [`progress`](Builder::progress) / [`is_decoded`](Builder::is_decoded)
/// from between slices.
struct BuildYield {
    step: Step,
    complete: usize,
    run: Option<(usize, usize)>,
    /// `(image id, slices spent on it)` for the in-flight image job — the
    /// `status` debug line's view into a decode that stops progressing (a
    /// runaway single-image decode stalls exactly here).
    image: (u32, u32),
    /// `(consumed, total)` compressed bytes of the section currently
    /// streaming — what moves the "Restoring your place" percentage, which
    /// section-count progress leaves at 0 for the whole single-section wait.
    section_bytes: (u64, u64),
    fragment_complete: bool,
}

/// The build schedule: which sections are durable and which one decodes next.
/// Plain synchronous bookkeeping (it is what the marker persists and resumes),
/// separate from the decode continuation the compiler generates in
/// [`run_build`].
struct Schedule {
    total: usize,
    /// Fully-cached contiguous prefix (sections `0..complete`).
    complete: usize,
    /// The out-of-order run of cached sections `(start, len)` beyond the
    /// prefix, if a targeted decode started one. Absorbed into `complete` when
    /// the backfill reaches `start`.
    run: Option<(usize, usize)>,
    /// The section currently being decoded.
    cursor: usize,
    /// The saved place steering this build: `(section, local offset)`. Fixed at
    /// open; only orders work (which section first, which images first), never
    /// what is decoded.
    target: Option<(usize, u64)>,
    /// How many pages around the place decode ahead of the far tail.
    window: RestoreWindow,
    /// Remaining `(after, before)` byte budgets of the restore window, once the
    /// target section is durable (`None` until then, and for untargeted
    /// builds). `<= 0` means that side of the window is covered.
    window_budgets: Option<(i64, i64)>,
}

/// The decode's working state, owned by the [`run_build`] future: the schedule
/// plus everything about the in-flight section. The interleaving that used to
/// be hand-carried continuation fields (which phase the section is in, which
/// image job is live) is now [`run_build`]'s control flow.
struct Run {
    epub: epub::Epub,
    section_path: SectionPath,
    marker: String,
    sched: Schedule,
    section: Option<epub::SectionText>,
    /// Whether the current section's file has been created (truncating any
    /// leftover partial) — the first write truncates, the rest append.
    section_written: bool,
    /// Bytes already flushed to the current section's file — the section-local
    /// offset where the next flush lands, so a queued image job can record
    /// where in the section its record lives.
    section_flushed: u64,
    /// Same-format target scan/fragment, removed when the canonical second pass
    /// begins. Its `target` is also the canonical logical offset accumulated
    /// in `section_flushed` while prefix records are discarded.
    fast: Option<FastRestore>,
    /// The current section's text has fully pumped (image drain may remain).
    text_done: bool,
    /// The current section's image queue has been target-rotated (at most once).
    jobs_rotated: bool,
    records: alloc::vec::Vec<u8>,
    /// Widest stored image (the reader's content width) — see [`open_epub`].
    image_width: u32,
    /// Whether an existing decoded pixel file may satisfy this build. Forced
    /// rebuilds deliberately re-decode images too, so repeated cold benchmark
    /// runs cannot become image-warm after their first sample.
    reuse_images: bool,
    /// Complete `.fim` files persisted once per book. A valid empty manifest
    /// makes cold absence a memory lookup instead of one FAT walk per image.
    image_manifest: image::Manifest,
    /// Image decodes queued for the in-flight section, oldest first. Their
    /// records are already spliced (dimensions probed from the headers), but a
    /// queued job is just the entry/file names — its decoder state (inflate
    /// windows, row buffers) is built only when it reaches the front, so a
    /// figure-dense section queues strings, not windows, on the 256 KB heap.
    /// Each background step advances one bounded slice of the front job; the
    /// section's completion marker is not committed until the queue drains.
    image_jobs: alloc::collections::VecDeque<ImageJob>,
    /// Dims of images already resolved this session, by id. Books re-reference
    /// the same pictures across sections (decorations, repeated figures), and
    /// on the device every on-disk probe still costs a FAT walk to the bucket —
    /// this makes each unique image pay that at most once per session.
    resolved_images: alloc::vec::Vec<(u32, u16, u16)>,
    /// Image slots awaiting a dimension probe — inline entries *and* block-level
    /// figures — as `(id-field offset, record start, raw href)` in `records`.
    /// Each is a zeroed placeholder already written into its record;
    /// [`resolve_probe`](Run::resolve_probe) probes one per slice (a probe costs
    /// a directory scan on device, so an equation- or chart-dense chunk must not
    /// burst dozens into one slice) and patches the dimensions in place. A
    /// record with any unresolved slot is held back from flushing; a slot whose
    /// probe fails stays a zeroed tombstone the reader skips.
    pending_probes: alloc::collections::VecDeque<(usize, usize, String)>,
    /// The in-flight image job's id and how many slices it has consumed —
    /// surfaced through [`BuildYield`] to the `status` debug line.
    job_id: u32,
    job_steps: u32,
    /// Bit `n` set = `.fim` bucket directory `n` ([`image::bucket_dir`]) was
    /// already created this session, so queueing further images for it skips
    /// the `create_dir` (a directory scan on device).
    created_buckets: u16,
    /// The `data:` image payload currently spilling to the cache directory
    /// (#55), if any — its bytes arrive from the emitter in bounded hops.
    data_spill: Option<DataSpill>,
    /// Names the next spill file (`d<counter>.src` in the cache directory).
    /// Restarts at zero each build; a resumed build overwrites the same names,
    /// so stale spills never accumulate past one build's worth.
    data_counter: u32,
    /// Completed `data:` payload files awaiting their pending-image entries
    /// (see [`DataFile`]); bounded at [`MAX_DATA_FILES`].
    data_files: alloc::vec::Vec<DataFile>,
    fragment_complete: bool,
}

/// What steers a [`Builder`]'s schedule: the decoded set to resume from, and
/// the saved place (plus its restore window) to prioritise, if any.
struct BuildPlan {
    resume: CacheState,
    target: Option<(usize, u64)>,
    fast_target: bool,
    window: RestoreWindow,
}

struct FastRestore {
    target: u64,
    path: String,
}

enum FastScan {
    Seeking,
    Ready,
    Invalid,
}

impl Builder {
    #[allow(clippy::too_many_arguments)] // construction wiring, one call site
    fn new<E: DecodeEnv>(
        epub: epub::Epub,
        files: CacheFiles,
        total: usize,
        plan: BuildPlan,
        reuse_images: bool,
        image_width: u32,
        image_manifest: image::Manifest,
        storage: &mut dyn Storage,
        records: alloc::vec::Vec<u8>,
        env: E,
    ) -> Result<Self, EpubError> {
        let CacheFiles { dir, marker } = files;
        let fast_target = plan.fast_target;
        let sched = Schedule::new(total, plan, &dir, storage);
        let (complete, run) = (sched.complete, sched.run);
        let fresh_start = sched.cursor_is_fresh_start();
        let fragment = fast_target
            .then_some(sched.target)
            .flatten()
            // Inside the first ordinary flush, a second file can only add FAT
            // work; the canonical stream reaches the bookmark just as soon.
            .filter(|&(section, local)| {
                fresh_start && section == sched.cursor && local >= FLUSH_BYTES as u64
            })
            .map(|(section, start)| TargetFragment {
                section,
                start,
                path: target_fragment_file(&dir, section),
            });
        let mut section_path =
            SectionPath::from_dir(dir, total.saturating_sub(1)).ok_or(EpubError::OutOfMemory)?;
        // Never expose bytes left by an interrupted fast pass. The fragment is
        // session-only and the completion marker deliberately says nothing
        // about it.
        if let Some(fragment) = &fragment {
            storage.write_file(&fragment.path, b"")?;
        }
        // A fresh start's cursor file may hold stale bytes from an older build
        // (a force re-decode, a format-bump rebuild, a replaced run). The
        // in-flight frontier is readable as it grows, and the open decodes
        // nothing (#48) — so without this truncate the reader could page a
        // dead cache's leftovers before the build's first flush replaces them.
        if fresh_start && fragment.is_none() {
            storage.write_file(section_path.set(sched.cursor), b"")?;
        }
        let run_state = Run {
            epub,
            section_path,
            marker: marker.clone(),
            sched,
            section: None,
            section_written: false,
            section_flushed: 0,
            fast: fragment.as_ref().map(|fragment| FastRestore {
                target: fragment.start,
                path: fragment.path.clone(),
            }),
            text_done: false,
            jobs_rotated: false,
            records,
            image_width,
            reuse_images,
            image_manifest,
            image_jobs: alloc::collections::VecDeque::new(),
            resolved_images: alloc::vec::Vec::new(),
            pending_probes: alloc::collections::VecDeque::new(),
            created_buckets: 0,
            job_id: 0,
            job_steps: 0,
            data_spill: None,
            data_counter: 0,
            data_files: alloc::vec::Vec::new(),
            fragment_complete: false,
        };
        let machine =
            coro::StepMachine::new(move |io| run_build(io, env, run_state)).ok_or_else(|| {
                // The build machine's future is KBs of pipeline state; at the
                // decode-retry trough it may not fit right now. Surfaced as
                // OOM, the backoff retries when the heap breathes.
                inflate::mark(37);
                EpubError::OutOfMemory
            })?;
        Ok(Self {
            machine,
            marker,
            reuse_images,
            total,
            complete,
            run,
            image: (0, 0),
            section_bytes: (0, 1),
            fresh_start,
            fragment,
            fragment_complete: false,
        })
    }

    /// Advance the decode by one bounded slice (one inflate block). Completing a
    /// section writes its cache file and bumps the marker *after* the bytes are
    /// durable, so the marker never over-counts.
    /// [`step`](Builder::step) with a real waker: `Pending` while the slice
    /// is suspended inside a storage op (the decode task's entry).
    pub fn poll_step(
        &mut self,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Result<Step, EpubError>> {
        crate::profile_scope!("build.poll");
        let polled = match self.machine.poll_slice(cx) {
            core::task::Poll::Ready(polled) => polled,
            core::task::Poll::Pending => return core::task::Poll::Pending,
        };
        core::task::Poll::Ready(self.absorb(polled))
    }

    /// Stop this build at its next bounded-slice boundary, returning all
    /// checked-out decode buffers before reporting completion.
    pub(crate) fn poll_cancel(&mut self, cx: &mut core::task::Context<'_>) -> core::task::Poll<()> {
        self.machine.cancel();
        loop {
            match self.machine.poll_slice(cx) {
                core::task::Poll::Pending => return core::task::Poll::Pending,
                core::task::Poll::Ready(coro::Polled::Yielded(_)) => continue,
                core::task::Poll::Ready(coro::Polled::Done(_) | coro::Polled::Idle) => {
                    return core::task::Poll::Ready(())
                }
            }
        }
    }

    pub fn step(&mut self) -> Result<Step, EpubError> {
        let polled = self.machine.step();
        self.absorb(polled)
    }

    fn absorb(
        &mut self,
        polled: coro::Polled<BuildYield, Result<BuildYield, EpubError>>,
    ) -> Result<Step, EpubError> {
        let yielded = match polled {
            coro::Polled::Yielded(y) | coro::Polled::Done(Ok(y)) => y,
            // The decode died mid-book. The caller drops the builder on the
            // first error (see the reader's background loop); the machine
            // stays idle if stepped again.
            coro::Polled::Done(Err(e)) => return Err(e),
            // Stepped after completion: nothing left, same answer as before.
            coro::Polled::Idle => {
                return Ok(Step {
                    revealed: false,
                    finished: true,
                })
            }
        };
        self.complete = yielded.complete;
        self.run = yielded.run;
        self.image = yielded.image;
        self.section_bytes = yielded.section_bytes;
        self.fragment_complete = yielded.fragment_complete;
        Ok(yielded.step)
    }

    /// Whether all spine sections are decoded.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.complete >= self.total
    }

    /// Decode progress as `(sections cached, total sections)` — the reader turns
    /// it into a "Decoding N%" hint so a large book's slow first decode reads as
    /// working rather than frozen. Granular to a spine section (chapter), so it
    /// steps as each finishes. Counts the out-of-order run alongside the prefix.
    #[must_use]
    pub fn progress(&self) -> (usize, usize) {
        let run_len = self.run.map_or(0, |(_, len)| len);
        (self.complete + run_len, self.total)
    }

    /// `(image id, slices spent)` of the in-flight image job — the `status`
    /// debug line's runaway-decode detector.
    #[must_use]
    pub fn image_debug(&self) -> (u32, u32) {
        self.image
    }

    /// Stop the target section's temporary early flushes once the reader has
    /// laid out one complete restored page.
    pub fn target_page_complete(&self) {
        self.machine.notify();
    }

    #[must_use]
    pub fn target_fragment_complete(&self) -> bool {
        self.fragment_complete
    }

    fn fragment(&self) -> Option<TargetFragment> {
        self.fragment.clone()
    }

    /// The streaming section's decode progress as `(consumed, total)`
    /// compressed bytes, as of the last slice. Byte-granular where
    /// [`progress`](Self::progress) is section-granular — the difference
    /// between a "Restoring your place" percentage that moves and one stuck
    /// at 0 while the single awaited section decodes.
    #[must_use]
    pub fn section_progress(&self) -> (u64, u64) {
        self.section_bytes
    }

    /// Whether the cache already holds section `section` in full.
    #[must_use]
    pub fn is_decoded(&self, section: usize) -> bool {
        section < self.complete
            || self
                .run
                .is_some_and(|(start, len)| section >= start && section < start + len)
    }

    /// Whether the cursor section had nothing cached yet at open — a fresh
    /// build at section 0, or a fresh out-of-order run at the target: the open
    /// should eagerly decode its first flush so the reader has a page to show.
    fn cursor_is_fresh_start(&self) -> bool {
        self.fresh_start
    }

    /// Persist the schedule (prefix count plus any out-of-order run) to the
    /// marker. Called once at the start of a fresh run — before the first
    /// slice, so the reader's document can address the run's frontier
    /// immediately. (Section completions inside [`run_build`] commit their own
    /// marker updates.)
    fn commit_marker(&self, storage: &mut dyn Storage) -> Result<(), StorageError> {
        drive(write_marker(
            &self.marker,
            self.complete,
            self.total,
            self.run,
            self.reuse_images,
            storage,
        ))
    }

    /// Drive [`step`](Builder::step) until the first content is readable — the
    /// first flush of the first section (several pages' worth), or the whole book
    /// if it is tiny. In production the reader reaches this state via its
    /// background slices (#48 — the open decodes nothing synchronously); tests
    /// use it to stand a book up to the same point in one call.
    #[cfg(test)]
    fn decode_first_page(&mut self) -> Result<(), EpubError> {
        loop {
            let step = self.step()?;
            if step.revealed || step.finished {
                return Ok(());
            }
        }
    }
}

impl Schedule {
    /// Derive the starting schedule from the persisted decode state and the
    /// saved place steering this build. `dir` is the cache directory the
    /// window-budget probes read.
    fn new(total: usize, plan: BuildPlan, dir: &str, storage: &mut dyn Storage) -> Self {
        let BuildPlan {
            resume,
            target,
            fast_target: _,
            window,
        } = plan;
        let complete = resume.complete.min(total);
        // Resume any recorded out-of-order run (clamped defensively — a marker
        // from a shrunk book must not seed a cursor past the end).
        let mut run = resume
            .extra
            .filter(|&(start, len)| start > complete && start + len <= total);
        // A saved place in a section the cache doesn't hold yet (and that the
        // schedule isn't already about to decode) starts a fresh run there,
        // replacing any stale one — its sections stay on disk and simply
        // re-decode when the backfill passes them.
        let target = target.filter(|&(section, _)| section < total);
        if let Some((section, _)) = target {
            let already = section < complete
                || run.is_some_and(|(start, len)| section >= start && section < start + len);
            let resumes_here = run.is_none() && section == complete;
            if !already && !resumes_here {
                run = Some((section, 0));
            }
        }
        let mut sched = Self {
            total,
            complete,
            run,
            cursor: 0,
            target,
            window,
            window_budgets: None,
        };
        // Derive where the (possibly resumed) schedule stands — including a
        // window left half-covered by an interrupted build.
        sched.cursor = drive(sched.schedule_next(dir, storage));
        sched
    }

    /// Whether all spine sections are decoded.
    fn is_finished(&self) -> bool {
        self.complete >= self.total
    }

    /// Whether the cache already holds section `section` in full.
    fn is_decoded(&self, section: usize) -> bool {
        section < self.complete
            || self
                .run
                .is_some_and(|(start, len)| section >= start && section < start + len)
    }

    /// Whether the cursor section has nothing cached yet — a fresh build at
    /// section 0, or a fresh out-of-order run at the target.
    fn cursor_is_fresh_start(&self) -> bool {
        !self.is_decoded(self.cursor)
            && (self.cursor == 0
                || self
                    .run
                    .is_some_and(|(start, len)| len == 0 && start == self.cursor))
    }

    /// Advance the schedule past the just-completed cursor section: record it
    /// in the run (appended at its end, or prepended below its start — the
    /// restore window's backward step) or in the prefix, charge it against the
    /// window budgets, absorb the run when the prefix meets it, and pick the
    /// next section to decode. `flushed` is how many record bytes the finished
    /// section holds — what it consumed of a window budget (tracked while
    /// flushing, so no storage probe); `dir` is the cache directory the budget
    /// probes read.
    async fn advance_cursor(
        &mut self,
        flushed: u64,
        dir: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) {
        let flushed = flushed as i64;
        match &mut self.run {
            Some((start, len)) if self.cursor == *start + *len => {
                *len += 1;
                if let Some((after, _)) = &mut self.window_budgets {
                    if *after > 0 {
                        *after -= flushed;
                    }
                }
            }
            Some((start, len)) if self.cursor + 1 == *start => {
                *start -= 1;
                *len += 1;
                if let Some((_, before)) = &mut self.window_budgets {
                    *before -= flushed;
                }
            }
            _ => {
                self.complete += 1;
            }
        }
        if let Some((start, len)) = self.run {
            if self.complete >= start {
                // The prefix met the run: everything through its end is now
                // contiguous.
                self.complete = self.complete.max(start + len);
                self.run = None;
            }
        }
        self.cursor = self.schedule_next(dir, storage).await;
    }

    /// The next section the schedule decodes, given the current decoded set:
    /// the target section itself (a fresh run), the forward window, the
    /// backward window, the forward march to the end, and finally the prefix
    /// backfill. Pure over the builder's state, so a resumed build derives the
    /// exact same order.
    async fn schedule_next(
        &mut self,
        dir: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> usize {
        let Some((start, len)) = self.run else {
            return self.complete; // sequential decode, or pure backfill
        };
        let run_end = start + len;
        // A run from a previous session with no saved place steering *this* one
        // (the bookmark was evicted or lost, or it points into the prefix): the
        // reader is at the book start, so the prefix must decode first — the
        // run's sections are skipped when the backfill absorbs them. Marching
        // the run first here left the open synchronously decoding away from
        // page 1 before it could show.
        let target_in_run = self.target.is_some_and(|(section, _)| {
            section >= start && (section < run_end || (len == 0 && section == start))
        });
        if !target_in_run {
            return self.complete;
        }
        if len == 0 {
            return start; // a fresh run: the target section comes first
        }
        self.ensure_window_budgets(dir, storage).await;
        let (after, before) = self.window_budgets.unwrap_or((0, 0));
        if after > 0 && run_end < self.total {
            return run_end;
        }
        if before > 0 && start > self.complete {
            // The backward step: the section just below the run. When that is
            // the prefix edge the bookkeeping's absorption unifies the two.
            return start - 1;
        }
        if run_end < self.total {
            return run_end;
        }
        self.complete
    }

    /// Initialise the restore-window budgets once the target section is
    /// durable: `pages × APPROX_PAGE_BYTES`, less what the run already covers
    /// on each side of the saved place — so a resumed build never re-widens a
    /// window it had already covered. A handful of `len` probes, run once.
    async fn ensure_window_budgets(
        &mut self,
        dir: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) {
        if self.window_budgets.is_some() {
            return;
        }
        let (Some((section, local)), Some((start, len))) = (self.target, self.run) else {
            return;
        };
        if section < start || section >= start + len {
            return; // the run doesn't cover the place (e.g. a stale marker run)
        }
        let page = APPROX_PAGE_BYTES as i64;
        let mut after = self.window.pages_after as i64 * page
            - (section_len(storage, dir, section).await - local as i64).max(0);
        for s in section + 1..start + len {
            after -= section_len(storage, dir, s).await;
        }
        let mut before = self.window.pages_before as i64 * page - local as i64;
        for s in start..section {
            before -= section_len(storage, dir, s).await;
        }
        self.window_budgets = Some((after, before));
    }
}

/// A cached section file's length in signed bytes (0 when absent) — the
/// window-budget probes' unit.
async fn section_len(storage: &mut (impl AsyncStorage + ?Sized), dir: &str, s: usize) -> i64 {
    storage.len(&section_file(dir, s)).await.unwrap_or(0) as i64
}

/// The decode pipeline, as one `async fn` the compiler turns into a resumable
/// state machine. Each `io.pause(...)` is a bounded-slice boundary — exactly
/// where the hand-rolled `step()` dispatcher used to return — so the caller of
/// [`Builder::step`] sees the same slices, the same I/O per slice, and the
/// same marker/resume semantics as before.
///
/// Per slice, in priority order (matching the old dispatcher):
/// - an image's dimension probe, inline or figure (one per slice — a probe is
///   a ~150 ms storage cost, so an equation- or chart-dense chunk must not
///   burst dozens into one slice);
/// - one bounded slice of the front image pixel decode (a failure abandons
///   that image — its partial `.fim` fails the reuse probe, so a later rebuild
///   retries; an image never fails a book);
/// - otherwise a text slice: flush the resolved backlog, pump one chunk,
///   splice/queue its images, flush if no image dims are pending (an
///   unresolved slot must never reach disk).
///
/// Completing a section writes its cache file and bumps the marker *after*
/// the bytes are durable, so the marker never over-counts.
async fn run_build<E: DecodeEnv>(
    io: coro::Io<BuildYield>,
    env: E,
    mut run: Run,
) -> Result<BuildYield, EpubError> {
    let result = run_build_inner(io, &env, &mut run).await;
    if result.is_err() {
        // The build is about to be dropped by its machine: give the section's
        // checked-out DEFLATE window back to the caller-owned pool first, so
        // a retry's rebuild reuses it instead of re-carving ~43 KB from a
        // first-fit-shattered heap.
        let mut g = env.lock().await;
        let (_storage, pool) = g.parts();
        if let Some(section) = run.section.take() {
            section.reclaim(pool);
        }
        // The record buffer goes back too, so the retry's rebuild reuses it.
        // Only on failure: a *finished* build has no rebuild coming, and
        // parking ~20 KB in the pool for the rest of the session would dent
        // the reading-time image budget instead.
        let records = core::mem::take(&mut run.records);
        pool.give_records(records);
    }
    match result {
        Ok(yielded) => Ok(yielded),
        Err(BuildStop::Error(error)) => Err(error),
        Err(BuildStop::Cancelled) => Ok(run.slice(false, true)),
    }
}

enum BuildStop {
    Error(EpubError),
    Cancelled,
}

impl From<EpubError> for BuildStop {
    fn from(error: EpubError) -> Self {
        Self::Error(error)
    }
}

impl From<StorageError> for BuildStop {
    fn from(error: StorageError) -> Self {
        Self::Error(error.into())
    }
}

async fn pause_build(io: coro::Io<BuildYield>, yielded: BuildYield) -> Result<(), BuildStop> {
    io.pause(yielded).await;
    if io.cancelled() {
        Err(BuildStop::Cancelled)
    } else {
        Ok(())
    }
}

async fn run_build_inner<E: DecodeEnv>(
    io: coro::Io<BuildYield>,
    env: &E,
    run: &mut Run,
) -> Result<BuildYield, BuildStop> {
    loop {
        if io.cancelled() {
            return Err(BuildStop::Cancelled);
        }
        // Decode the cursor section until it is durable in full, one bounded
        // slice at a time.
        let revealed = loop {
            // Image dimension probes (inline entries and figures) take
            // priority: one per slice. A held record's zeroed slots keep it
            // from flushing, so a tombstone only ever reaches disk when its
            // probe actually failed — never merely unresolved.
            while !run.pending_probes.is_empty() {
                {
                    let mut g = env.lock().await;
                    run.resolve_probe(&mut g).await;
                }
                let revealed = if run.target_flush_ready(io.notified()) {
                    let mut g = env.lock().await;
                    let (storage, _pool) = g.parts();
                    run.flush_records(storage).await?
                } else {
                    false
                };
                pause_build(io, run.slice(revealed, false)).await?;
            }
            // An image pixel decode in flight takes next priority: one bounded
            // slice each, so a multi-megabyte figure costs many short slices
            // instead of one input-starving monster. In the **target section**
            // the pixel decodes are instead held until its text has fully
            // pumped (the queue carries only names, not decoder state), then
            // run saved-page-first — so the words of the page being restored
            // to never wait behind a chapter's earlier figures. A finished
            // section's unflushed tail also goes first (`records` drains
            // below before the jobs run): the section's *words* must reveal
            // before its pictures start decoding, not after.
            while !run.image_jobs.is_empty()
                && !run.defer_images(io.notified())
                && (!run.text_done || run.records.is_empty())
            {
                // In the target section the queue is only complete once its
                // text has pumped and every dim probe has resolved (the probe
                // loop above drains first) — rotate to the saved page's first
                // figure before the first pixel decode, not earlier.
                if run.text_done {
                    run.rotate_jobs_to_target();
                }
                // The front job's decoder state lives here, across pauses,
                // while it decodes; a failed init abandons the job (costing
                // the slice, like any other slice).
                let front = {
                    let mut g = env.lock().await;
                    run.init_front_image(&mut g).await
                };
                let Some(mut build) = front else {
                    run.image_jobs.pop_front();
                    pause_build(io, run.quiet()).await?;
                    continue;
                };
                run.job_id = run.image_jobs.front().map_or(0, |job| job.id);
                run.job_steps = 0;
                loop {
                    let result = {
                        let mut g = env.lock().await;
                        let (storage, _pool) = g.sync_parts();
                        build.step(storage)
                    };
                    let more = matches!(result, Ok(true));
                    let complete = matches!(result, Ok(false));
                    run.job_steps = run.job_steps.saturating_add(1);
                    // The hostage cap: a healthy multi-megabyte chart costs a
                    // few hundred slices; an image still "in progress" after
                    // thousands is a decoder wedged on hostile input. Abandon
                    // it (the partial `.fim` reads as not-decoded — a
                    // placeholder), keep the book.
                    let hostage = run.job_steps > IMAGE_JOB_SLICE_CAP;
                    if complete {
                        let mut g = env.lock().await;
                        run.record_front_image(&mut g).await;
                    }
                    if !more || hostage {
                        run.image_jobs.pop_front();
                    }
                    if pause_build(io, run.quiet()).await.is_err() {
                        let mut g = env.lock().await;
                        let (_storage, pool) = g.parts();
                        build.reclaim(pool);
                        return Err(BuildStop::Cancelled);
                    }
                    if !more || hostage {
                        break;
                    }
                }
                // Done or abandoned either way: the job's windows go back to
                // the pool for the next image (or the next section open).
                {
                    let mut g = env.lock().await;
                    let (_storage, pool) = g.parts();
                    build.reclaim(pool);
                }
            }
            // The target fragment has enough canonical records for the saved
            // page plus its forward window. Restart this section from byte zero
            // now; the marker remains unadvanced until that second pass is
            // wholly durable.
            if run.fast_window_complete(io.notified()) {
                {
                    let mut g = env.lock().await;
                    let (_storage, pool) = g.parts();
                    run.restart_canonical(pool);
                }
                pause_build(io, run.quiet()).await?;
                continue;
            }
            // A text slice. `pending_probes` is empty here, so `records` holds
            // only resolved slots: flush the backlog *before* pumping more, so
            // it stays bounded even when every pump chunk queues fresh inline
            // slots (the post-pump flush below is skipped whenever this
            // slice's chunk queues any). A no-op at a fresh section.
            let mut revealed = false;
            if run.records.len() >= FLUSH_BYTES {
                let mut g = env.lock().await;
                let (storage, _pool) = g.parts();
                revealed |= run.flush_records(storage).await?;
            }
            // `text_done` guards the reopen: after the early drop above (the
            // reader released for the image drain) the finished section must
            // not be reopened and re-pumped.
            if run.section.is_none() && !run.text_done {
                let mut g = env.lock().await;
                let (storage, pool) = g.parts();
                run.open_section(storage, pool).await?;
            }
            let more = {
                let mut g = env.lock().await;
                let (storage, pool) = g.parts();
                run.pump(storage, pool).await?
            };
            // Splice a placeholder record for any figures and queue every
            // image slot (figure and inline) for its paced dimension probe —
            // before any flush, while the recorded offsets still address
            // this buffer. Also lands any drained `data:` payload bytes in
            // their spill file (#55).
            {
                let mut g = env.lock().await;
                run.embed_images(&mut g).await;
            }
            run.prune_fast_prefix_images();
            match run.discard_fast_prefix() {
                FastScan::Seeking => {
                    // No canonical prefix bytes or image work escape this slice.
                    if more {
                        pause_build(io, run.slice(false, false)).await?;
                        continue;
                    }
                    {
                        let mut g = env.lock().await;
                        let (_storage, pool) = g.parts();
                        run.restart_canonical(pool);
                    }
                    pause_build(io, run.quiet()).await?;
                    continue;
                }
                FastScan::Invalid => {
                    // The stamped offset is corrupt or no longer a record
                    // boundary. Fall back to the safe full-section pass.
                    {
                        let mut g = env.lock().await;
                        let (_storage, pool) = g.parts();
                        run.restart_canonical(pool);
                    }
                    pause_build(io, run.quiet()).await?;
                    continue;
                }
                FastScan::Ready => {}
            }
            if run.target_flush_ready(io.notified())
                || (run.pending_probes.is_empty() && run.records.len() >= FLUSH_BYTES)
            {
                let mut g = env.lock().await;
                let (storage, _pool) = g.parts();
                revealed |= run.flush_records(storage).await?;
            }
            if more {
                pause_build(io, run.slice(revealed, false)).await?;
                continue;
            }
            // Section text done: flush its tail (once inline dims are
            // resolved) and guarantee its file exists. `revealed` tracks
            // whether *content* was written, so an empty section (an
            // image-only cover, say) doesn't count as the first page — the
            // reader keeps sliding its landing until there is something to
            // read.
            run.text_done = true;
            if run.pending_probes.is_empty() {
                let mut g = env.lock().await;
                let (storage, pool) = g.parts();
                revealed |= run.flush_records(storage).await?;
                if !run.section_written {
                    storage
                        .write_file(run.section_path.set(run.sched.cursor), b"")
                        .await?;
                    run.section_written = true;
                }
                // The section's text is durable and no probe needs its base
                // any more — retire the reader NOW, before the image drain
                // below, returning its inflate window to the pool the image
                // decoders draw from. The queued jobs carry resolved archive
                // entry names, so none of them needs the section again.
                if let Some(section) = run.section.take() {
                    section.reclaim(pool);
                }
            }
            if !run.image_jobs.is_empty() || !run.pending_probes.is_empty() {
                // The section's image pixels are still decoding, or its image
                // dims are still resolving: hold the marker, so an
                // interrupted build re-decodes this section — and its
                // images — instead of trusting half-written `.fim`s or
                // unresolved records. (The pixel-decode loop above rotates the
                // queue to the saved page once every probe has resolved.)
                pause_build(io, run.slice(revealed, false)).await?;
                continue;
            }
            if run.fast.is_some() {
                // The target sits near the section tail and the fast pass
                // reached EOF before filling its nominal window. The fragment
                // is still useful; yield it, then rebuild canonically.
                run.fragment_complete = true;
                {
                    let mut g = env.lock().await;
                    let (_storage, pool) = g.parts();
                    run.restart_canonical(pool);
                }
                pause_build(io, run.slice(revealed, false)).await?;
                continue;
            }
            break revealed;
        };
        // Now the section is durable in full — commit the marker (bytes
        // before count). `text_done` resets so the next cursor section's
        // reopen (guarded above) fires.
        {
            let mut g = env.lock().await;
            let (storage, pool) = g.parts();
            if let Some(section) = run.section.take() {
                section.reclaim(pool);
            }
            run.text_done = false;
            // `data:` payload state never crosses sections: a spill truncated
            // by the section's end must not prefix the next section's first
            // payload, and unclaimed closed files are dead (their pendings
            // flushed with this section or never will).
            run.data_spill = None;
            run.data_files.clear();
            let flushed = run.section_flushed;
            run.sched
                .advance_cursor(flushed, run.section_path.dir(), storage)
                .await;
            run.commit_marker(storage).await?;
        }
        let finished = run.sched.is_finished();
        let yielded = run.slice(revealed, finished);
        if finished {
            return Ok(yielded);
        }
        pause_build(io, yielded).await?;
    }
}

impl Run {
    /// The yield for a slice that made no visible progress (an inline probe or
    /// an image slice).
    fn quiet(&self) -> BuildYield {
        self.slice(false, false)
    }

    /// The yield for a slice: the caller-visible [`Step`] plus the schedule
    /// snapshot the [`Builder`] facade serves its progress queries from.
    fn slice(&self, revealed: bool, finished: bool) -> BuildYield {
        BuildYield {
            step: Step { revealed, finished },
            complete: self.sched.complete,
            run: self.sched.run,
            image: (self.job_id, self.job_steps),
            // No reader streaming (between sections, image drain) reads as
            // complete: the text this percentage narrates is done then.
            section_bytes: self
                .section
                .as_ref()
                .and_then(|section| section.progress())
                .unwrap_or((1, 1)),
            fragment_complete: self.fragment_complete,
        }
    }

    /// Persist the schedule (prefix count plus any out-of-order run) to the
    /// marker. Called after a section's bytes are durable, so the marker never
    /// over-counts.
    async fn commit_marker(
        &self,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<(), StorageError> {
        write_marker(
            &self.marker,
            self.sched.complete,
            self.sched.total,
            self.sched.run,
            self.reuse_images,
            storage,
        )
        .await
    }

    /// Open the cursor section for decoding, resetting the per-section state.
    async fn open_section(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut inflate::InflatePool,
    ) -> Result<(), EpubError> {
        let fresh = self
            .epub
            .section_text(self.sched.cursor, storage, pool)
            .await?;
        self.section_written = false;
        self.section_flushed = 0;
        self.text_done = false;
        self.jobs_rotated = false;
        self.section = Some(fresh);
        Ok(())
    }

    /// Pump one bounded chunk of the open section's text into `records` — a
    /// cheap no-op once the section has finished (`Ok(false)`).
    async fn pump(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut inflate::InflatePool,
    ) -> Result<bool, EpubError> {
        let Some(section) = self.section.as_mut() else {
            return Ok(false);
        };
        section.pump(storage, pool, &mut self.records).await
    }

    /// Build the front image job's decoder state (resolving its archive entry
    /// and parsing its headers). `None` abandons the job — the record already
    /// flows without pixels, and the reader shows a placeholder.
    async fn init_front_image<G: DecodeGuard>(&mut self, g: &mut G) -> Option<image::ImageBuild> {
        // Every queued archive job already owns its verified byte locator. A
        // very large name index only competes with the pixel decoder now; later
        // sections refill requested names a batch at a time.
        self.epub.release_large_image_index();
        let job = self.image_jobs.front()?;
        let source = match &job.source {
            JobSource::Entry(entry) => self.epub.image_source(*entry),
            JobSource::Data { path, len } => image::Source::File {
                path: path.clone(),
                offset: 0,
                len: *len,
            },
        };
        let (storage, pool) = g.sync_parts();
        image::ImageBuild::new(source, storage, self.image_width, &job.path, pool).ok()
    }

    /// Advertise the front job only after its writer reported a complete
    /// `.fim`; failed or interrupted jobs never reach the manifest.
    async fn record_front_image<G: DecodeGuard>(&mut self, g: &mut G) {
        let Some(job) = self.image_jobs.front() else {
            return;
        };
        let (storage, _pool) = g.parts();
        if self.reuse_images {
            self.image_manifest
                .record(job.id, job.width, job.height, storage)
                .await;
        }
    }

    /// Whether image pixel decodes should wait: only while the **target
    /// section's** text is still pumping — every other section interleaves as
    /// before (its queue order already is document order).
    fn defer_images(&self, target_page_complete: bool) -> bool {
        !target_page_complete
            && !self.text_done
            && self
                .sched
                .target
                .is_some_and(|(section, _)| section == self.sched.cursor)
    }

    /// Drop every image operation whose containing record precedes the saved
    /// boundary. Figure placeholders are already spliced, so their fixed record
    /// lengths still contribute to the canonical offset.
    fn prune_fast_prefix_images(&mut self) {
        let Some(target) = self.fast.as_ref().map(|fast| fast.target) else {
            return;
        };
        if self.section_flushed >= target {
            return;
        }
        let base = self.section_flushed;
        self.pending_probes
            .retain(|&(_, record_at, _)| base + record_at as u64 >= target);
    }

    /// Count then discard complete canonical records before the target. The
    /// exact-boundary check is the last guard behind the persisted format stamp.
    fn discard_fast_prefix(&mut self) -> FastScan {
        let Some(target) = self.fast.as_ref().map(|fast| fast.target) else {
            return FastScan::Ready;
        };
        if self.section_flushed >= target {
            return FastScan::Ready;
        }
        let end = self.section_flushed + self.records.len() as u64;
        if end <= target {
            self.section_flushed = end;
            self.records.clear();
            return if end == target {
                FastScan::Ready
            } else {
                FastScan::Seeking
            };
        }
        let cut = (target - self.section_flushed) as usize;
        if !crate::doc::structured::record_boundary(&self.records, cut) {
            return FastScan::Invalid;
        }
        self.records.drain(..cut);
        for (off, record_at, _) in &mut self.pending_probes {
            *off -= cut;
            *record_at -= cut;
        }
        self.section_flushed = target;
        FastScan::Ready
    }

    fn fast_window_complete(&self, target_page_complete: bool) -> bool {
        let Some(fast) = &self.fast else {
            return false;
        };
        let after = u64::from(self.sched.window.pages_after) + 1;
        target_page_complete
            && self.section_flushed >= fast.target + after.saturating_mul(APPROX_PAGE_BYTES as u64)
            && self.records.is_empty()
            && self.pending_probes.is_empty()
            && self.image_jobs.is_empty()
    }

    fn restart_canonical(&mut self, pool: &mut inflate::InflatePool) {
        if let Some(section) = self.section.take() {
            section.reclaim(pool);
        }
        self.fast = None;
        self.section_written = false;
        self.section_flushed = 0;
        self.text_done = false;
        self.jobs_rotated = false;
        self.records.clear();
        self.pending_probes.clear();
        self.image_jobs.clear();
        self.job_id = 0;
        self.job_steps = 0;
        self.data_spill = None;
        self.data_files.clear();
    }

    /// Complete record bytes that may be exposed while the target page is
    /// still being established. A record with an unresolved image slot and
    /// everything after it stay buffered until the probe runs.
    fn target_flush_ready(&self, target_page_complete: bool) -> bool {
        let Some((section, local)) = self.sched.target else {
            return false;
        };
        let safe = self.flush_len();
        if let Some(fast) = &self.fast {
            let after = u64::from(self.sched.window.pages_after) + 1;
            let end = fast.target + after.saturating_mul(APPROX_PAGE_BYTES as u64);
            return safe > 0
                && self.section_flushed >= fast.target
                && if target_page_complete {
                    self.section_flushed + safe as u64 >= end
                } else {
                    self.section_flushed + safe as u64 >= fast.target + APPROX_PAGE_BYTES as u64
                };
        }
        // Before the first normal flush there is no batch boundary to recover
        // from. Let that flush carry the target too, avoiding a split write and
        // a second pagination pass for short sections.
        if target_page_complete || !self.section_written || section != self.sched.cursor {
            return false;
        }
        safe > 0 && self.section_flushed + safe as u64 > local
    }

    fn flush_len(&self) -> usize {
        self.pending_probes
            .iter()
            .map(|&(_, record_at, _)| record_at)
            .min()
            .unwrap_or(self.records.len())
    }

    /// Rotate the current section's image queue so the first job at or past the
    /// target's local offset — the saved page's first picture — decodes first,
    /// the rest following in document order and the pre-target jobs wrapping to
    /// the back. Runs at most once per section, and only in the target section.
    fn rotate_jobs_to_target(&mut self) {
        if self.jobs_rotated {
            return;
        }
        self.jobs_rotated = true;
        let Some((section, local)) = self.sched.target else {
            return;
        };
        if section != self.sched.cursor {
            return;
        }
        let first_at_or_past = self.image_jobs.iter().position(|job| job.at >= local);
        if let Some(index) = first_at_or_past {
            self.image_jobs.rotate_left(index);
        }
    }

    /// Place the images the in-flight section's markup referenced since the last
    /// step: splice a placeholder [`Block::Image`](crate::doc::Block) record for
    /// each **figure** at its position, and queue every slot — figure and
    /// **inline** alike — for a paced dimension probe (see
    /// [`resolve_probe`](Run::resolve_probe)): a probe costs a directory scan on
    /// device, so a chart- or equation-dense chunk must never burst them into
    /// one slice. Wholly best-effort: an image that fails to resolve stays a
    /// zeroed tombstone the reader skips, and the prose flows on without it —
    /// an image never fails a book.
    async fn embed_images<G: DecodeGuard>(&mut self, g: &mut G) {
        // A payload dropped after handing bytes over: its spill is dead.
        // Reset before anything else so no fresh bytes land in it.
        if self
            .section
            .as_mut()
            .is_some_and(epub::SectionText::take_data_abandoned)
        {
            self.data_spill = None;
        }
        // A payload completed at this drain stop: land its final bytes and
        // close its file NOW, keyed by `(id, len)`. The pending-image entry
        // that will claim it can arrive several steps later (an inline
        // image's paragraph record flushes on its own schedule), by which
        // time the next payload's bytes are already streaming — the file
        // must be sealed before they land.
        if let Some((id, len)) = self
            .section
            .as_mut()
            .and_then(epub::SectionText::take_data_completed)
        {
            self.close_data_file(id, len, g).await;
        }
        let pending = self
            .section
            .as_mut()
            .map(epub::SectionText::take_images)
            .unwrap_or_default();
        // Figures splice new records; inline slots are already written into
        // their paragraph records and only need a deferred dim patch. Each
        // stays in ascending `at` order (document order). Reserved up front,
        // fallibly: an image-dense section carries hundreds of entries, and
        // the doubling growth this replaces was an infallible allocation at
        // the decode trough (#53's freeze class). On refusal the section's
        // images are dropped (tombstones) and the prose flows on.
        let mut figures: alloc::vec::Vec<(usize, String)> = alloc::vec::Vec::new();
        let mut inline: alloc::vec::Vec<(usize, usize, String)> = alloc::vec::Vec::new();
        if figures.try_reserve_exact(pending.len()).is_err()
            || inline.try_reserve_exact(pending.len()).is_err()
        {
            return;
        }
        for image in pending {
            // A completed `data:` image (#55): its drained payload bytes
            // become a source file next to the cache (or nothing, for a
            // repeat of an already-decoded payload), and its synthetic href
            // gains the file's path for the probe. `None` drops it — the
            // figure splices no record, an inline slot stays a tombstone.
            let href = if image.href.starts_with(epub::DATA_HREF_PREFIX) {
                match self.place_data_image(&image.href, g).await {
                    Some(href) => href,
                    None => continue,
                }
            } else {
                let Some(base) = self.section.as_ref().map(epub::SectionText::base) else {
                    continue;
                };
                let Some(href) = self.epub.image_name(base, &image.href) else {
                    continue;
                };
                href
            };
            if image.inline {
                inline.push((image.at, image.record_at, href));
            } else {
                figures.push((image.at, href));
            }
        }
        // Payload bytes with no completion this slice (a big image mid-
        // stream): spill them so the emitter's bounded buffer frees up.
        self.spill_data(g).await;
        // The names now match the ZIP exactly. If this batch fell beyond the
        // resident cap, replace unneeded index slots in one directory walk;
        // the paced probes below then do only their local-header reads.
        {
            let names = figures
                .iter()
                .map(|(_, name)| name.as_str())
                .chain(inline.iter().map(|(_, _, name)| name.as_str()))
                .filter(|name| !name.starts_with(epub::DATA_HREF_PREFIX));
            self.epub.prepare_images(names);
        }
        // Splice figures first; each insertion shifts the offsets of the inline
        // slots that follow it, so map every inline offset through the shifts.
        let shifts = self.splice_figures(figures);
        for (off, record_at, href) in inline {
            let shift: usize = shifts
                .iter()
                .filter(|&&(at, _)| at <= off)
                .map(|&(_, len)| len)
                .sum();
            if self.pending_probes.try_reserve(1).is_ok() {
                self.pending_probes
                    .push_back((off + shift, record_at + shift, href));
            }
            // On OOM the slot stays a zeroed tombstone — the image is dropped,
            // the prose keeps flowing.
        }
    }

    /// Splice a zeroed placeholder image record for each figure into `records`
    /// at its recorded boundary, in ascending order, queueing each slot for the
    /// paced probe that patches its dims in place. Returns
    /// `(boundary, inserted_len)` pairs so the caller can shift the offsets of
    /// inline slots that followed a splice. A figure whose record or queue slot
    /// cannot be reserved is dropped (no record / a tombstone), matching the
    /// best-effort contract.
    fn splice_figures(
        &mut self,
        figures: alloc::vec::Vec<(usize, String)>,
    ) -> alloc::vec::Vec<(usize, usize)> {
        let mut shifts = alloc::vec::Vec::new();
        if figures.is_empty() {
            return shifts;
        }
        // Fallible like every list in this pass — a hundred-figure section's
        // shift table must not become an infallible doubling at the trough.
        if shifts.try_reserve_exact(figures.len()).is_err() {
            return shifts; // keep the text; drop the figures (no offsets shift)
        }
        // Every placeholder record is byte-identical (zeroed id/dims), so
        // render it once and splice it in place, back to front — one small
        // tail shift per figure, and `records`' standing RECORD_CAPACITY
        // headroom absorbs the growth without allocating. The previous
        // implementation rebuilt the whole buffer into a fresh allocation on
        // every figure-bearing pump; that transient copy, raced against a
        // fragmented heap, was the out-of-memory that killed every
        // deep-restore decode of an image-dense section on device
        // (alloc_site=7).
        let placeholder = crate::doc::ImageRef {
            id: 0,
            width: 0,
            height: 0,
        };
        let mut record = alloc::vec::Vec::new();
        if crate::doc::structured::write_image(&mut record, placeholder).is_err() {
            return shifts; // keep the text; drop the figures (no offsets shift)
        }
        inflate::mark(7);
        if self
            .records
            .try_reserve(figures.len().saturating_mul(record.len()))
            .is_err()
        {
            return shifts; // keep the text; drop the figures (no offsets shift)
        }
        let original_len = self.records.len();
        // Back to front: each insertion at an *original* offset leaves every
        // lower offset untouched. A figure's final position still shifts by
        // the figures inserted before it — `rank * record.len()`, since the
        // records are identical — which is what the probe offset (the
        // patchable id sits 2 bytes into the record) must address.
        for (rank, (at, href)) in figures.into_iter().enumerate().rev() {
            let end = at.min(original_len);
            self.records.splice(end..end, record.iter().copied());
            shifts.push((end, record.len()));
            if self.pending_probes.try_reserve(1).is_ok() {
                // The href *moves* into the queue — its owned copy was made
                // once, bounded, at parse time (see the emitter's MAX_HREF).
                self.pending_probes.push_back((
                    end + rank * record.len() + 2,
                    end + rank * record.len(),
                    href,
                ));
            }
            // On OOM the probe slot stays unqueued and the placeholder a
            // zeroed tombstone — the image is dropped, the prose keeps
            // flowing.
        }
        shifts
    }

    /// Resolve one queued image slot — an inline entry or a figure record:
    /// probe its dimensions and patch them into its placeholder in `records`,
    /// enqueuing the pixel decode. A failed probe leaves the slot a zeroed
    /// tombstone the reader skips. One per step, so a probe burst can't stall
    /// the loop.
    async fn resolve_probe<G: DecodeGuard>(&mut self, g: &mut G) {
        let Some((off, _, href)) = self.pending_probes.pop_front() else {
            return;
        };
        let at = self.section_flushed + off as u64;
        if let Some(reference) = self.image_ref(&href, at, g).await {
            crate::doc::structured::patch_inline_dims(&mut self.records, off, reference);
        }
    }

    /// The [`ImageRef`](crate::doc::ImageRef) for `href`: reuse the already-
    /// decoded `.fim` in the cache directory (same image referenced twice, or a
    /// resumed build), else decode and persist it now. `at` is the section-local
    /// byte offset of the referencing record (the queue's priority key).
    async fn image_ref<G: DecodeGuard>(
        &mut self,
        href: &str,
        at: u64,
        g: &mut G,
    ) -> Option<crate::doc::ImageRef> {
        // Resolve the href to its id and byte source *without* touching
        // storage, so the session cache below can skip both on-device costs of
        // a repeated reference: the cache-dir probe and the archive's
        // central-directory scan. A `data:` image (#55) carries its
        // content-hash id and spill file in its synthetic href; a pathless one
        // (a repeated payload) can only resolve from the caches below.
        let data = parse_data_href(href);
        let id = data.map_or_else(|| fnv32(href.as_bytes()), |(id, _, _)| id);
        let data_source = data.and_then(|(_, len, spill)| {
            spill.map(|path| JobSource::Data {
                path: String::from(path),
                len,
            })
        });
        if let Some(&(_, width, height)) = self
            .resolved_images
            .iter()
            .find(|&&(known, _, _)| known == id)
        {
            return Some(crate::doc::ImageRef { id, width, height });
        }
        if self.reuse_images {
            if let Some((width, height)) = self.image_manifest.get(id) {
                return Some(crate::doc::ImageRef { id, width, height });
            }
        }
        let path = image::fim_path(self.section_path.dir(), id);
        let source = if data.is_some() {
            data_source? // nothing stored and no bytes: a tombstone
        } else {
            let (storage, _pool) = g.parts();
            JobSource::Entry(self.epub.image_entry(href, storage).await?)
        };
        // Probe the headers for the record's dimensions (no decoder state
        // built); the pixel decode runs later as bounded background slices,
        // one job's state alive at a time.
        let probe_source = match &source {
            JobSource::Entry(entry) => self.epub.image_source(*entry),
            JobSource::Data { path, len } => image::Source::File {
                path: path.clone(),
                offset: 0,
                len: *len,
            },
        };
        let (storage, pool) = g.sync_parts();
        let (width, height) =
            image::probe_dims(probe_source, storage, self.image_width, pool).ok()?;
        if self.image_jobs.try_reserve(1).is_err() {
            return None; // skip the image, keep the book
        }
        // The job's decode writes into the id's bucket directory — make sure it
        // exists (once per bucket per session; `create_dir` is succeed-if-exists,
        // so a resumed build just re-confirms).
        let bucket = 1u16 << (id & 0xF);
        if self.created_buckets & bucket == 0 {
            if storage
                .create_dir(&image::bucket_dir(self.section_path.dir(), id))
                .is_err()
            {
                return None; // skip the image, keep the book
            }
            self.created_buckets |= bucket;
        }
        // A forced rebuild may reveal this image record before its queued
        // decode runs. Invalidate the old pixels now, otherwise the reader can
        // briefly load yesterday's valid `.fim` and report an image-warm first
        // page even though this build is re-decoding it.
        if !self.reuse_images && storage.write_file(&path, b"").is_err() {
            return None;
        }
        self.image_jobs.push_back(ImageJob {
            id,
            width,
            height,
            source,
            path,
            at,
        });
        self.remember_image(id, width, height);
        Some(crate::doc::ImageRef { id, width, height })
    }

    /// Finish a completed `data:` image (#55): move its drained payload bytes
    /// to a source file next to the cache — the final hop of an in-flight
    /// spill, or the whole file for a payload that fit one buffer — and
    /// return its probe-ready href (`data:#<id>:<len>:<file>`). A payload
    /// identical to one already decoded goes pathless instead (no file, no
    /// job — the probe resolves from the session cache or the stored `.fim`).
    /// `None` drops the image: a placeholder tombstone, like any failed one.
    async fn place_data_image<G: DecodeGuard>(&mut self, href: &str, _g: &mut G) -> Option<String> {
        let (id, len, _) = parse_data_href(href)?;
        // The payload's file was closed when its completion drained (possibly
        // several steps ago); claim it.
        if let Some(at) = self
            .data_files
            .iter()
            .position(|f| f.id == id && f.len == len)
        {
            let file = self.data_files.swap_remove(at);
            // `<href>:<path>` — the probe parses the triple back out.
            let mut placed = String::new();
            placed
                .try_reserve_exact(href.len() + 1 + file.path.len())
                .ok()?;
            placed.push_str(href);
            placed.push(':');
            placed.push_str(&file.path);
            return Some(placed);
        }
        // No file: a repeated payload whose first copy already resolved (or
        // decoded to a stored `.fim`). Pathless — the probe answers from the
        // session cache or the stored file, and tombstones otherwise.
        let known = self
            .resolved_images
            .iter()
            .any(|&(known, _, _)| known == id)
            || (self.reuse_images && self.image_manifest.get(id).is_some());
        if known {
            let mut pathless = String::new();
            pathless.try_reserve_exact(href.len()).ok()?;
            pathless.push_str(href);
            return Some(pathless);
        }
        None
    }

    /// Seal the in-flight spill as the completed payload `(id, len)`'s source
    /// file: land the final buffered bytes, verify the byte count, and queue
    /// the file for the pending entry that will claim it. A payload already
    /// decoded (repeated icon) is discarded instead — for a small one that
    /// never spilled, that skips the SD writes entirely.
    async fn close_data_file<G: DecodeGuard>(&mut self, id: u32, len: u64, g: &mut G) {
        let known = self
            .resolved_images
            .iter()
            .any(|&(known, _, _)| known == id)
            || (self.reuse_images && self.image_manifest.get(id).is_some());
        if known {
            if let Some(section) = self.section.as_mut() {
                section.clear_data();
            }
            self.data_spill = None;
            return; // the pending resolves pathless from the caches
        }
        self.spill_data(g).await;
        let Some(spill) = self.data_spill.take() else {
            return; // nothing landed (empty payload): the pending tombstones
        };
        if spill.failed || spill.written != len {
            return; // bad file: the pending finds nothing and tombstones
        }
        if self.data_files.len() >= MAX_DATA_FILES {
            self.data_files.remove(0); // oldest tombstones (pathological)
        }
        if self.data_files.try_reserve(1).is_ok() {
            self.data_files.push(DataFile {
                id,
                len,
                path: spill.path,
            });
        }
    }

    /// Append the emitter's drained `data:` payload bytes to the in-flight
    /// spill file (created on the first hop), so the emitter's bounded buffer
    /// frees up for the next hop. A failed write poisons the spill — the
    /// bytes keep draining (the stream must advance) but the image is dropped
    /// at completion.
    async fn spill_data<G: DecodeGuard>(&mut self, g: &mut G) {
        let Some(section) = self.section.as_mut() else {
            return;
        };
        let bytes = section.data_bytes();
        if bytes.is_empty() {
            return;
        }
        let spill = match &mut self.data_spill {
            Some(spill) => spill,
            None => {
                let path = data_spill_path(self.section_path.dir(), self.data_counter);
                self.data_counter = self.data_counter.wrapping_add(1);
                self.data_spill.insert(DataSpill {
                    path,
                    written: 0,
                    failed: false,
                })
            }
        };
        if !spill.failed {
            let (storage, _pool) = g.parts();
            let wrote = if spill.written == 0 {
                // The first hop truncates: a stale spill from an interrupted
                // build under the same counter must not prefix this payload.
                storage.write_file(&spill.path, bytes).await
            } else {
                storage.append_file(&spill.path, bytes).await
            };
            match wrote {
                Ok(()) => spill.written += bytes.len() as u64,
                Err(_) => spill.failed = true,
            }
        }
        section.clear_data();
    }

    /// Record a resolved image's dims for the rest of the session (fallible
    /// growth: on OOM the next reference just re-probes storage).
    fn remember_image(&mut self, id: u32, width: u16, height: u16) {
        if self.resolved_images.try_reserve(1).is_ok() {
            self.resolved_images.push((id, width, height));
        }
    }

    /// Write the buffered records to the current section's file: the first write
    /// truncates (replacing any leftover partial from an interrupted build), the
    /// rest append. An unresolved image record and its tail remain buffered.
    /// Returns whether the reader's decoded frontier grew.
    async fn flush_records(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<bool, EpubError> {
        let flush_len = self.flush_len();
        if flush_len == 0 {
            return Ok(false);
        }
        let path = if let Some(fast) = &self.fast {
            fast.path.as_str()
        } else {
            self.section_path.set(self.sched.cursor)
        };
        let bytes = self.records.get(..flush_len).unwrap_or(&self.records);
        if self.section_written {
            storage.append_file(path, bytes).await?;
        } else {
            storage.write_file(path, bytes).await?;
            self.section_written = true;
        }
        let len = flush_len;
        self.section_flushed += len as u64;
        if len == self.records.len() {
            self.records.clear();
        } else {
            self.records.drain(..len);
            for (off, record_at, _) in &mut self.pending_probes {
                *off -= len;
                *record_at -= len;
            }
        }
        Ok(true)
    }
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
/// rebuild.)
///
/// The marker's optional trailing `<extra_start> <extra_len>` pair (an
/// out-of-order decode run) is **not** a format break: a marker without it
/// reads as "no run", so v6 caches stay valid and no bump is needed.
pub(crate) const CACHE_FORMAT: u8 = 11;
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
pub(crate) struct CacheState {
    /// Fully-cached contiguous prefix (sections `0..complete`).
    pub complete: usize,
    /// Total spine sections.
    pub total: usize,
    /// An out-of-order run of cached sections `(start, len)` beyond the
    /// prefix — a targeted decode's saved-place section and what it decoded
    /// forward from there.
    pub extra: Option<(usize, usize)>,
}

impl CacheState {
    /// Whether section `section` is fully decoded.
    pub fn decoded(&self, section: usize) -> bool {
        section < self.complete
            || self
                .extra
                .is_some_and(|(start, len)| section >= start && section < start + len)
    }

    /// The section the build is currently appending to (its file is pageable as
    /// it grows): the run's leading edge while the run is still marching to the
    /// end of the book, the prefix edge otherwise (sequential or backfill).
    pub fn in_flight(&self) -> usize {
        match self.extra {
            Some((start, len)) if start + len < self.total => start + len,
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
    let mut s = String::from(dir);
    s.push('/');
    s.push_str(&index.to_string());
    s.push_str(".fbk");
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
    let mut s = String::from(dir);
    s.push('/');
    s.push_str(&index.to_string());
    s.push_str(".frg");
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
            (start > complete && start.checked_add(len)? <= total).then_some((start, len))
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
    extra: Option<(usize, usize)>,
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
    if let Some((start, len)) = extra {
        write!(&mut body, " {start} {len}").map_err(|_| StorageError::Io)?;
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
fn cache_key(path: &str, len: u64) -> String {
    let mut hash = fnv32(path.as_bytes());
    for byte in len.to_le_bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let mut key = String::new();
    for shift in (0..8).rev() {
        let nibble = (hash >> (shift * 4)) & 0xf;
        // `nibble` is masked to 0..16, so `from_digit` always succeeds; the
        // fallback keeps it panic-free without an `expect`.
        key.push(char::from_digit(nibble, 16).unwrap_or('0'));
    }
    key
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
        let nibble = (counter >> (shift * 4)) & 0xF;
        // Masked to 0..16, so `from_digit` always succeeds.
        s.push(char::from_digit(nibble, 16).unwrap_or('0'));
    }
    s.push_str(".src");
    s
}

/// FNV-1a over `bytes` — the cache key's hash, shared with the per-image
/// `.fim` ids.
pub(crate) fn fnv32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5; // offset basis
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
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
        fn seed(&mut self, path: &str, bytes: &[u8]) {
            self.with_sync(|s, _| s.seed(path, bytes));
        }

        /// Snapshot of the file map (cloned — asserts only).
        fn files(&self) -> std::collections::BTreeMap<String, std::vec::Vec<u8>> {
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
    fn reveal_first_page(prepared: &mut Prepared, _storage: &mut SyncEnv<MemStorage>) {
        if let Some(builder) = &mut prepared.build {
            builder.decode_first_page().expect("first page");
            if builder.is_finished() {
                prepared.build = None;
            }
        }
    }

    /// Drive a prepared build to completion (the "read until the whole book is
    /// decoded" path).
    fn drain(prepared: &mut Prepared, _storage: &mut SyncEnv<MemStorage>) {
        if let Some(builder) = &mut prepared.build {
            while !builder.is_finished() {
                builder.step().expect("step");
            }
        }
        prepared.build = None;
    }

    /// Page the whole (decoded-so-far) cache back to a single string of block
    /// texts, one block per line.
    fn decoded(storage: &mut SyncEnv<MemStorage>, prepared: &Prepared) -> String {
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            true,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            true,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
    fn tiny_png() -> std::vec::Vec<u8> {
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
    fn decoded_blocks(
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
                    std::format!("{}x{} id={:08x}", image.width, image.height, image.id),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
        let id =
            u32::from_str_radix(blocks[1].1.rsplit_once("id=").expect("id").1, 16).expect("hex id");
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            true,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
        let id = u32::from_str_radix(
            images
                .first()
                .and_then(|(_, t)| t.rsplit_once("id="))
                .expect("id")
                .1,
            16,
        )
        .expect("hex id");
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
                        .map(|i| (i.at, i.image.id, i.image.width, i.image.height))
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
    fn noise_png(w: u32, h: u32) -> std::vec::Vec<u8> {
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
        let id = u32::from_str_radix(image.1.rsplit_once("id=").expect("id").1, 16).expect("hex");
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
    fn a_large_image_decodes_across_many_bounded_steps() {
        // The input-responsiveness contract: a multi-megabyte figure must cost
        // many short background steps, not one monster step (which starved
        // button input for seconds on device).
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>a</p><img src=\"big.png\"/><p>b</p>")],
                &[
                    ("dummy.png", &tiny_png()),
                    ("big.png", &noise_png(1200, 1600)),
                ],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            None,
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let builder = prepared.build.as_mut().expect("build in progress");
        let mut steps = 0u32;
        loop {
            let step = builder.step().expect("step");
            steps += 1;
            assert!(steps < 100_000, "must terminate");
            if step.finished {
                break;
            }
        }
        // The chart's raw stream is ~1.9 MB against an 8 KB-output slice bound:
        // it alone must account for hundreds of steps.
        assert!(steps > 100, "one bounded slice per step, got {steps} steps");
    }

    #[test]
    fn an_image_decode_interrupted_mid_slices_is_redone_on_resume() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>a</p><img src=\"big.png\"/><p>b</p>")],
                &[
                    ("dummy.png", &tiny_png()),
                    ("big.png", &noise_png(1200, 1600)),
                ],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            None,
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build in progress");
            // Step until the image's first batches hit storage, then stop —
            // a partial `.fim` with a valid header but missing rows.
            let mut guard = 0;
            while !storage.files().keys().any(|k| k.ends_with(".fim")) {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 10_000, "the image must start flushing");
            }
        }
        let fim_path = storage
            .files()
            .keys()
            .find(|k| k.ends_with(".fim"))
            .cloned()
            .expect("partial fim");
        assert_eq!(
            image::stored_dims(&fim_path, &mut storage),
            None,
            "a partial file must not pass the reuse probe"
        );
        assert_eq!(
            image::Manifest::load(&prepared.cache_dir, false, &mut storage).len(),
            0,
            "an interrupted .fim must not be advertised"
        );
        drop(prepared); // close mid-image; the marker never advanced

        let env = storage.clone();

        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            None,
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        assert_eq!(
            image::stored_dims(&fim_path, &mut storage),
            Some((480, 640)),
            "the resume re-decodes the interrupted image in full"
        );
        assert_eq!(
            image::Manifest::load(&reopened.cache_dir, false, &mut storage).len(),
            1,
            "only the completed replacement reaches the manifest"
        );
        let blocks = decoded_blocks(&mut storage, &reopened);
        assert!(
            blocks.iter().any(|(k, _)| k == "image"),
            "the image pages after the resume: {blocks:?}"
        );
    }

    #[test]
    fn marker_round_trips_with_and_without_an_extra_run() {
        let mut storage = SyncEnv::new(MemStorage::default());
        drive(write_marker(
            "/m.don",
            3,
            10,
            Some((6, 2)),
            true,
            &mut storage,
        ))
        .unwrap();
        assert_eq!(
            read_marker("/m.don", &mut storage),
            Some(CacheState {
                complete: 3,
                total: 10,
                extra: Some((6, 2)),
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
            extra: Some((4, 2)),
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
            extra: Some((4, 4)),
        };
        assert_eq!(backfilling.in_flight(), 2);
    }

    /// A four-section EPUB whose sections are labelled for order assertions.
    fn four_section_epub() -> std::vec::Vec<u8> {
        epub::tests::build_epub(&[
            ("zero", "<p>Section zero text.</p>"),
            ("one", "<p>Section one text.</p>"),
            ("two", "<p>Section two text.</p>"),
            ("three", "<p>Section three text.</p>"),
        ])
    }

    /// Which section cache files exist, by index.
    fn cached_sections(storage: &SyncEnv<MemStorage>, dir: &str) -> std::vec::Vec<usize> {
        let mut present: std::vec::Vec<usize> = (0..8)
            .filter(|&i| storage.files().contains_key(&section_file(dir, i)))
            .collect();
        present.sort_unstable();
        present
    }

    #[test]
    fn a_targeted_open_decodes_the_saved_section_first_then_forward_then_back() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &four_section_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((2, 0)),
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");

        // The open committed the run to the marker and truncated the fresh
        // cursor's file, but decoded nothing (#48); the first reveal decodes
        // the target section (and only it) so the reader lands there.
        let marker = storage
            .files()
            .get(&prepared.marker)
            .cloned()
            .expect("marker");
        assert_eq!(
            marker.as_slice(),
            std::format!("{CACHE_FORMAT} 0 4 2 0").as_bytes()
        );
        assert_eq!(cached_sections(&storage, &prepared.cache_dir), std::vec![2]);
        assert_eq!(
            storage
                .files()
                .get(&section_file(&prepared.cache_dir, 2))
                .map(|bytes| bytes.len()),
            Some(0),
            "the fresh cursor's file is truncated, not decoded"
        );
        reveal_first_page(&mut prepared, &mut storage);
        assert_eq!(cached_sections(&storage, &prepared.cache_dir), std::vec![2]);
        let marker = storage
            .files()
            .get(&prepared.marker)
            .cloned()
            .expect("marker");
        assert_eq!(
            marker.as_slice(),
            std::format!("{CACHE_FORMAT} 0 4 2 1").as_bytes()
        );

        // The build then continues forward (section 3) before backfilling 0–1.
        let builder = prepared.build.as_mut().expect("build in progress");
        while !storage
            .files()
            .contains_key(&section_file(&prepared.cache_dir, 3))
        {
            builder.step().expect("step");
        }
        assert_eq!(
            cached_sections(&storage, &prepared.cache_dir),
            std::vec![2, 3],
            "forward decode runs before the backfill"
        );
        drain(&mut prepared, &mut storage);
        assert_eq!(
            cached_sections(&storage, &prepared.cache_dir),
            std::vec![0, 1, 2, 3]
        );
        assert_eq!(
            storage
                .files()
                .get(&prepared.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 4 4").as_bytes(),
            "the finished backfill absorbs the run"
        );
        let full = decoded(&mut storage, &prepared);
        for text in ["zero", "one", "two", "three"] {
            assert!(full.contains(text), "{text} missing from {full:?}");
        }
    }

    /// A six-section EPUB whose sections are ~3 KB each — big enough that one
    /// section exhausts the default window's 2-page backward budget and two
    /// exhaust the 5-page forward budget.
    fn six_chunky_sections_epub() -> std::vec::Vec<u8> {
        let filler = "Chunky section filler sentence with several words. ".repeat(60);
        let bodies: std::vec::Vec<String> = (0..6)
            .map(|i| std::format!("<p>S{i}. {filler}</p>"))
            .collect();
        let sections: std::vec::Vec<(&str, &str)> =
            bodies.iter().map(|b| ("s", b.as_str())).collect();
        epub::tests::build_epub(&sections)
    }

    /// Step `prepared`'s build to completion, recording each section index the
    /// moment its cache file first appears — the decode order.
    fn decode_order(
        prepared: &mut Prepared,
        storage: &mut SyncEnv<MemStorage>,
    ) -> std::vec::Vec<usize> {
        let mut order: std::vec::Vec<usize> = cached_sections(storage, &prepared.cache_dir);
        if let Some(builder) = prepared.build.as_mut() {
            let mut guard = 0;
            while !builder.is_finished() {
                builder.step().expect("step");
                for section in cached_sections(storage, &prepared.cache_dir) {
                    if !order.contains(&section) {
                        order.push(section);
                    }
                }
                guard += 1;
                assert!(guard < 200_000, "must terminate");
            }
        }
        prepared.build = None;
        order
    }

    #[test]
    fn the_restore_window_covers_neighbours_before_the_far_tail() {
        // Default window (2 pages back, 5 forward), place at the start of
        // section 3 of six ~3 KB sections: the forward budget covers section 4,
        // the backward budget pulls section 2 in *before* the far tail — so
        // immediate Next and Prev both hit decoded content. Then the forward
        // march (5) and the backfill (0, 1).
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((3, 0)),
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        assert_eq!(
            decode_order(&mut prepared, &mut storage),
            std::vec![3, 4, 2, 5, 0, 1]
        );
        assert_eq!(
            storage
                .files()
                .get(&prepared.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
    }

    #[test]
    fn the_restore_window_is_configurable() {
        // A backward-only window wide enough for the whole prefix: the build
        // walks backward from the place to the book start before going forward.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((3, 0)),
            RestoreWindow {
                pages_before: 50,
                pages_after: 0,
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        assert_eq!(
            decode_order(&mut prepared, &mut storage),
            std::vec![3, 2, 1, 0, 4, 5]
        );
        assert_eq!(
            storage
                .files()
                .get(&prepared.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
    }

    #[test]
    fn an_interrupted_window_build_resumes_without_redoing_the_covered_part() {
        // Interrupt right after the backward step decoded section 2 (marker run
        // `2 2` = sections 2–3); the reopened build must keep both and finish
        // the rest of the schedule.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((3, 0)),
            RestoreWindow {
                pages_before: 2,
                pages_after: 0,
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build");
            let mut guard = 0;
            while read_marker(&prepared.marker, &mut storage)
                .and_then(|m| m.extra)
                .is_none_or(|(start, _)| start > 2)
            {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 200_000, "section 2 must prepend");
            }
        }
        let covered: std::vec::Vec<_> = [2usize, 3]
            .iter()
            .map(|&s| {
                storage
                    .files()
                    .get(&section_file(&prepared.cache_dir, s))
                    .cloned()
                    .expect("covered section")
            })
            .collect();
        drop(prepared);

        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((3, 0)),
            RestoreWindow {
                pages_before: 2,
                pages_after: 0,
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        for (i, &s) in [2usize, 3].iter().enumerate() {
            assert_eq!(
                storage.files().get(&section_file(&reopened.cache_dir, s)),
                covered.get(i),
                "resumed build must not re-decode covered section {s}"
            );
        }
        assert_eq!(
            storage
                .files()
                .get(&reopened.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
    }

    #[test]
    fn a_leftover_run_with_no_saved_place_backfills_the_start_first() {
        // Reopening a book whose marker still holds an out-of-order run when
        // the bookmark is gone (evicted / torn progress write): the reader sits
        // at page 1, so section 0 must decode first — marching the run's tail
        // first left the open synchronously decoding the rest of the book
        // before any page showed.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        // First session: a targeted open revealing only its target section,
        // leaving the run unabsorbed.
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((3, 0)),
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        reveal_first_page(&mut prepared, &mut storage);
        let cache_dir = prepared.cache_dir.clone();
        drop(prepared); // close mid-build, marker keeps the run

        // Second session: no saved place. The first reveal after the reopen
        // must produce section 0 — not resume the leftover run.
        let stale_run_bytes = storage
            .files()
            .get(&section_file(&cache_dir, 3))
            .cloned()
            .expect("session 1 flushed its target section");
        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            None,
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        reveal_first_page(&mut reopened, &mut storage);
        assert!(
            storage.files().contains_key(&section_file(&cache_dir, 0)),
            "section 0 flushes on the first reveal, so page 1 shows first"
        );
        assert_eq!(
            storage.files().get(&section_file(&cache_dir, 3)),
            Some(&stale_run_bytes),
            "the open must not march the stale run before the start"
        );
        assert!(
            !storage.files().contains_key(&section_file(&cache_dir, 5)),
            "the book's tail must not decode before the start"
        );
        drain(&mut reopened, &mut storage);
        assert_eq!(
            storage
                .files()
                .get(&reopened.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
        let full = decoded(&mut storage, &reopened);
        assert!(full.contains("S0."), "{full:.60?}");
    }

    #[test]
    fn an_interrupted_targeted_build_resumes_without_redoing_the_run() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &four_section_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((2, 0)),
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build in progress");
            // Step until the run holds section 2 committed (marker extra len 1).
            let mut guard = 0;
            while read_marker(&prepared.marker, &mut storage)
                .and_then(|m| m.extra)
                .is_none_or(|(_, len)| len < 1)
            {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 10_000, "section 2 must commit");
            }
        }
        let section2 = section_file(&prepared.cache_dir, 2);
        let section2_bytes = storage.files().get(&section2).cloned().expect("section 2");
        drop(prepared); // close mid-build

        // Reopen with the same saved place: the run resumes at section 3 —
        // section 2 is not re-decoded.
        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((2, 0)),
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        assert_eq!(
            storage.files().get(&section2),
            Some(&section2_bytes),
            "the resumed run must not re-decode its committed section"
        );
        let full = decoded(&mut storage, &reopened);
        for text in ["zero", "one", "two", "three"] {
            assert!(full.contains(text), "{text} missing from {full:?}");
        }
    }

    #[test]
    fn a_target_already_decoded_starts_no_run() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &four_section_epub());
        // Decode sections 0–1 sequentially, then stop.
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            None,
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build");
            let mut guard = 0;
            while read_marker(&prepared.marker, &mut storage).map_or(0, |m| m.complete) < 2 {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 10_000);
            }
        }
        drop(prepared);

        // A saved place in already-cached section 1 resumes sequentially.
        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((1, 0)),
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        let marker = storage
            .files()
            .get(&reopened.marker)
            .cloned()
            .expect("marker");
        assert_eq!(
            marker.as_slice(),
            std::format!("{CACHE_FORMAT} 4 4").as_bytes(),
            "no run was ever recorded"
        );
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
            false,
            480,
            Some((0, 1_000)),
            RestoreWindow::default(),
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
                    u32::from_str_radix(id, 16).expect("hex"),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            Some((0, boundary)),
            RestoreWindow::default(),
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
            id: 0,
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
        let mut prepared = open_epub_with_fast_target(
            "/book.epub",
            &mut storage,
            false,
            480,
            Some((0, target)),
            true,
            true,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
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
            false,
            480,
            None,
            RestoreWindow::default(),
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let meta = book_meta("/book.epub", &mut storage).expect("sidecar");
        assert_eq!(meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(meta.author.as_deref(), Some("Ann Author"));
    }
}
