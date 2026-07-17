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
//! (`<CACHE_DIR>/<key>/N.fbk`), built in spine order. [`open_epub`] decodes just
//! the first section (a page's worth) and hands back a [`Builder`] for the rest;
//! the reader drives [`Builder::step`] one bounded slice at a time in the
//! background while the user reads, so the first page appears without waiting for
//! the whole book. A per-section file is atomic (rewritten whole), so closing
//! mid-decode simply stops — the next open resumes from the completion marker's
//! section count, re-decoding at most the one section that was in flight.
//!
//! All parsing (ZIP, XHTML, the OPF spine) lives here and in [`epub`]; rendering
//! stays entirely in the reader, which is unaware EPUB exists.

mod epub;
pub mod image;
pub mod pagemap;

use alloc::string::{String, ToString};

use ferris_hal::{Storage, StorageError};

use crate::state_paths::{CACHE_DIR, FERRIS_DIR};

pub use epub::{BookMeta, EpubError};

/// A prepared EPUB: where its block cache lives, plus the remaining background
/// decode work. `build` is `None` when the whole book is already cached (a
/// reused cache, or a book fully decoded during [`open_epub`]).
pub struct Prepared {
    /// Directory holding the per-section cache files (`<CACHE_DIR>/<key>`).
    pub cache_dir: String,
    /// The completion marker (`<CACHE_DIR>/<key>.don`), recording how many
    /// sections are decoded.
    pub marker: String,
    /// Resumable decoder for the not-yet-cached sections, or `None` if complete.
    pub build: Option<Builder>,
    /// Title/author from the OPF metadata — also persisted as the `.met`
    /// sidecar so list screens can label the book without opening it.
    pub meta: BookMeta,
}

/// Prepare the EPUB at `epub_path` for reading: reuse a complete cache, resume a
/// partial one, or start a fresh build — decoding just the first section so the
/// reader can show a page at once. `force` (the "disable cache" debug setting)
/// ignores any existing cache and re-decodes from the start. `image_width` is
/// the widest the build stores an image's pixels (the reader's content width —
/// wider sources are downscaled at decode time, not on every render).
pub fn open_epub(
    epub_path: &str,
    storage: &mut dyn Storage,
    force: bool,
    image_width: u32,
) -> Result<Prepared, EpubError> {
    let len = storage.len(epub_path)?;
    let key = cache_key(epub_path, len);
    let dir = cache_dir(&key);
    let marker = cache_file(&key, "don");
    let met = cache_file(&key, "met");

    let marker_state = if force {
        None
    } else {
        read_marker(&marker, storage)
    };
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
                build: None,
                meta,
            });
        }
    }
    let resume_from = marker_state.map_or(0, |m| m.complete);

    let epub = epub::Epub::open(epub_path, storage)?;
    let meta = epub.meta().clone();
    let total = epub.section_count();
    storage.create_dir(FERRIS_DIR)?;
    storage.create_dir(CACHE_DIR)?;
    storage.create_dir(&dir)?;
    // Persist the sidecar with the cache it belongs to. Best-effort (a failed
    // write only costs list labels); `force` — the decoder-iteration debug
    // toggle — rewrites it so metadata-parse changes show up too.
    if force || read_meta_file(&met, storage).is_none() {
        let _ = write_meta_file(&met, &meta, storage);
    }

    let resume_from = resume_from.min(total);
    if resume_from >= total {
        // Nothing to decode (an empty book): record completion so later opens
        // take the fast path.
        write_marker(&marker, total, total, storage)?;
        return Ok(Prepared {
            cache_dir: dir,
            marker,
            build: None,
            meta,
        });
    }

    let mut builder = Builder::new(
        epub,
        dir.clone(),
        marker.clone(),
        total,
        resume_from,
        image_width,
    )?;
    // A fresh open decodes just enough for the first page (the first flush), so
    // the reader shows content at once even when the first section is one big
    // chapter — the rest, including the rest of that section, streams in the
    // background as a pageable frontier. A resume leaves sections
    // `0..resume_from` already cached (the saved place is within them).
    if resume_from == 0 {
        builder.decode_first_page(storage)?;
    }
    let build = (!builder.is_finished()).then_some(builder);
    Ok(Prepared {
        cache_dir: dir,
        marker,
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
    /// This step wrote content bytes to a section file (a flush). Used on open to
    /// decode just far enough for the first page of *content* — an empty section
    /// (e.g. an image-only cover) does not count, so the reader never opens on a
    /// blank page.
    pub revealed: bool,
    /// The whole book is now decoded (no more work).
    pub finished: bool,
}

/// One queued image decode: the resolved archive entry, its `.fim` path, and
/// — only while it is the front job — the live decoder state.
struct ImageJob {
    name: String,
    path: String,
    build: Option<image::ImageBuild>,
}

/// A resumable EPUB decoder: streams spine sections to per-section cache files,
/// one bounded slice ([`step`](Builder::step)) at a time, so the shell can
/// interleave it with the UI. Cheap to hold; drop it to stop decoding.
pub struct Builder {
    epub: epub::Epub,
    dir: String,
    marker: String,
    total: usize,
    /// Next spine section to decode; equals the number already fully cached.
    next: usize,
    section: Option<epub::SectionText>,
    /// Whether the current section's file has been created (truncating any
    /// leftover partial) — the first write truncates, the rest append.
    section_written: bool,
    records: alloc::vec::Vec<u8>,
    /// Widest stored image (the reader's content width) — see [`open_epub`].
    image_width: u32,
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
    /// on the device every on-disk probe costs a directory scan of the cache
    /// dir (~200 ms with hundreds of `.fim`s) — this makes each unique image
    /// pay that at most once per session.
    resolved_images: alloc::vec::Vec<(u32, u16, u16)>,
    /// Inline-image slots awaiting a dimension probe: `(id-field byte offset in
    /// `records`, raw href)`, in document order. Each is a placeholder already
    /// written into a paragraph record; [`resolve_inline`](Builder::resolve_inline)
    /// probes one per step (so a probe burst can't stall the loop) and patches
    /// its dimensions in place. A record with any unresolved slot is held back
    /// from flushing, so a zeroed tombstone never reaches disk.
    pending_inline: alloc::collections::VecDeque<(usize, String)>,
}

impl Builder {
    fn new(
        epub: epub::Epub,
        dir: String,
        marker: String,
        total: usize,
        next: usize,
        image_width: u32,
    ) -> Result<Self, EpubError> {
        let mut records = alloc::vec::Vec::new();
        records
            .try_reserve(RECORD_CAPACITY)
            .map_err(|_| EpubError::OutOfMemory)?;
        Ok(Self {
            epub,
            dir,
            marker,
            total,
            next,
            section: None,
            section_written: false,
            records,
            image_width,
            image_jobs: alloc::collections::VecDeque::new(),
            resolved_images: alloc::vec::Vec::new(),
            pending_inline: alloc::collections::VecDeque::new(),
        })
    }

    /// Whether all spine sections are decoded.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.next >= self.total
    }

    /// Decode progress as `(sections cached, total sections)` — the reader turns
    /// it into a "Decoding N%" hint so a large book's slow first decode reads as
    /// working rather than frozen. Granular to a spine section (chapter), so it
    /// steps as each finishes.
    #[must_use]
    pub fn progress(&self) -> (usize, usize) {
        (self.next, self.total)
    }

    /// Advance the decode by one bounded slice (one inflate block). Completing a
    /// section writes its cache file and bumps the marker *after* the bytes are
    /// durable, so the marker never over-counts.
    pub fn step(&mut self, storage: &mut dyn Storage) -> Result<Step, EpubError> {
        if self.next >= self.total {
            return Ok(Step {
                revealed: false,
                finished: true,
            });
        }
        // An inline image's dimensions take priority: probe one per step (a probe
        // is a ~150 ms storage cost) and patch its slot, so an equation-dense
        // paragraph can't burst dozens of probes into one loop iteration. A held
        // record's zeroed slots keep it from flushing, so a tombstone (below)
        // never reaches disk before its dims are known.
        if !self.pending_inline.is_empty() {
            self.resolve_inline(storage);
            return Ok(Step {
                revealed: false,
                finished: false,
            });
        }
        // An image pixel decode in flight takes next priority: advance it one
        // bounded slice and yield, so a multi-megabyte figure costs many short
        // steps instead of one input-starving monster step. A failure abandons
        // that image (its partial `.fim` fails the reuse probe, so a later
        // rebuild retries) — an image never fails a book.
        if !self.image_jobs.is_empty() {
            self.step_front_image(storage);
            return Ok(Step {
                revealed: false,
                finished: false,
            });
        }
        // Reaching here, `pending_inline` is empty: `records` holds only
        // resolved slots. Flush the resolved backlog *before* pumping more, so
        // it stays bounded even when every pump chunk queues fresh inline slots
        // (the flush after `embed_images` below is otherwise skipped whenever
        // this step's chunk queues any). Uses `self.next`/`section_written` of
        // the in-flight section; a no-op at a fresh section (records empty).
        let mut revealed = false;
        if self.records.len() >= FLUSH_BYTES {
            revealed |= self.flush_records(storage)?;
        }
        let section = if let Some(section) = self.section.as_mut() {
            section
        } else {
            let fresh = self.epub.section_text(self.next, storage)?;
            self.section_written = false;
            self.section.insert(fresh)
        };
        let more = section.pump(storage, &mut self.records)?;
        // Splice a record for (and enqueue the pixel decode of) any figures, and
        // queue any inline-image slots for dimension probing — before any flush,
        // while the recorded offsets still address this buffer.
        self.embed_images(storage);
        // Flush only when no inline dims are pending — a zeroed tombstone slot
        // must never reach disk. When this chunk queued inline slots the flush
        // waits: they drain over the next steps, then the pre-pump flush above
        // carries the resolved records to the frontier.
        if self.pending_inline.is_empty() && self.records.len() >= FLUSH_BYTES {
            revealed |= self.flush_records(storage)?;
        }
        if more {
            return Ok(Step {
                revealed,
                finished: false,
            });
        }
        // Section text done: flush its tail (once inline dims are resolved) and
        // guarantee its file exists. `revealed` tracks whether *content* was
        // written, so an empty section (an image-only cover, say) doesn't count
        // as the first page — the eager open keeps going until there is
        // something to read.
        if self.pending_inline.is_empty() {
            revealed |= self.flush_records(storage)?;
            if !self.section_written {
                storage.write_file(&section_file(&self.dir, self.next), b"")?;
                self.section_written = true;
            }
        }
        if !self.image_jobs.is_empty() || !self.pending_inline.is_empty() {
            // The section's image pixels are still decoding, or its inline dims
            // are still resolving: keep the section open (pumping a finished
            // section is a cheap no-op) and hold the marker, so an interrupted
            // build re-decodes this section — and its images — instead of
            // trusting half-written `.fim`s or unresolved records.
            return Ok(Step {
                revealed,
                finished: false,
            });
        }
        // Now the section is durable in full — commit the marker (bytes
        // before count).
        self.section = None;
        self.next += 1;
        write_marker(&self.marker, self.next, self.total, storage)?;
        Ok(Step {
            revealed,
            finished: self.next >= self.total,
        })
    }

    /// Drive [`step`](Builder::step) until the first content is readable — the
    /// first flush of the first section (several pages' worth), or the whole book
    /// if it is tiny. Used on open so the reader shows a page at once regardless
    /// of how the book is split into sections.
    fn decode_first_page(&mut self, storage: &mut dyn Storage) -> Result<(), EpubError> {
        loop {
            let step = self.step(storage)?;
            if step.revealed || step.finished {
                return Ok(());
            }
        }
    }

    /// Place the images the in-flight section's markup referenced since the last
    /// step: splice a block-level [`Block::Image`](crate::doc::Block) record for
    /// each **figure** at its position (probing dims now, decoding pixels in the
    /// background), and queue each **inline** slot for a paced dimension probe
    /// (see [`resolve_inline`](Builder::resolve_inline)). Wholly best-effort: an
    /// image that fails to decode contributes no record / a zeroed tombstone the
    /// reader skips, and the prose flows on without it — an image never fails a
    /// book.
    fn embed_images(&mut self, storage: &mut dyn Storage) {
        let Some(section) = &mut self.section else {
            return;
        };
        let pending = section.take_images();
        if pending.is_empty() {
            return;
        }
        let base = String::from(section.base());
        // Figures splice new variable-length records; inline slots are already
        // written into their paragraph records and only need a deferred dim
        // patch. Each stays in ascending `at` order (document order).
        let mut figures: alloc::vec::Vec<(usize, String)> = alloc::vec::Vec::new();
        let mut inline: alloc::vec::Vec<(usize, String)> = alloc::vec::Vec::new();
        for image in pending {
            if image.inline {
                inline.push((image.at, image.href));
            } else {
                figures.push((image.at, image.href));
            }
        }
        // Splice figures first; each insertion shifts the offsets of the inline
        // slots that follow it, so map every inline offset through the shifts.
        let shifts = self.splice_figures(&base, figures, storage);
        for (off, href) in inline {
            let shift: usize = shifts
                .iter()
                .filter(|&&(at, _)| at <= off)
                .map(|&(_, len)| len)
                .sum();
            if self.pending_inline.try_reserve(1).is_ok() {
                self.pending_inline.push_back((off + shift, href));
            }
            // On OOM the slot stays a zeroed tombstone — the image is dropped,
            // the prose keeps flowing.
        }
    }

    /// Splice a block-level image record for each figure into `records` at its
    /// recorded boundary, in ascending order. Returns `(boundary, inserted_len)`
    /// pairs so the caller can shift the offsets of inline slots that followed a
    /// splice. An image that fails to resolve contributes no record (and no
    /// shift), matching the best-effort contract.
    fn splice_figures(
        &mut self,
        base: &str,
        figures: alloc::vec::Vec<(usize, String)>,
        storage: &mut dyn Storage,
    ) -> alloc::vec::Vec<(usize, usize)> {
        let mut shifts = alloc::vec::Vec::new();
        if figures.is_empty() {
            return shifts;
        }
        let mut spliced = alloc::vec::Vec::new();
        if spliced
            .try_reserve(self.records.len() + figures.len() * 10)
            .is_err()
        {
            return shifts; // keep the text; drop the figures (no offsets shift)
        }
        let mut copied = 0usize;
        for (at, href) in figures {
            let end = at.min(self.records.len());
            if let Some(prefix) = self.records.get(copied..end) {
                spliced.extend_from_slice(prefix);
            }
            copied = end;
            let before = spliced.len();
            if let Some(reference) = self.image_ref(base, &href, storage) {
                // A reservation failure inside write_image only loses this image
                // record, matching the best-effort contract.
                let _ = crate::doc::structured::write_image(&mut spliced, reference);
            }
            let inserted = spliced.len() - before;
            if inserted > 0 {
                shifts.push((end, inserted));
            }
        }
        if let Some(tail) = self.records.get(copied..) {
            spliced.extend_from_slice(tail);
        }
        self.records = spliced;
        shifts
    }

    /// Resolve one queued inline-image slot: probe its dimensions and patch them
    /// into its placeholder in `records`, enqueuing the pixel decode. A failed
    /// probe leaves the slot a zeroed tombstone the reader skips. One per step,
    /// so a probe burst can't stall the loop.
    fn resolve_inline(&mut self, storage: &mut dyn Storage) {
        let Some((off, href)) = self.pending_inline.pop_front() else {
            return;
        };
        // The section is held open while inline slots are pending, so its base
        // for href resolution is available.
        let Some(base) = self.section.as_ref().map(|s| String::from(s.base())) else {
            return;
        };
        if let Some(reference) = self.image_ref(&base, &href, storage) {
            crate::doc::structured::patch_inline_dims(&mut self.records, off, reference);
        }
    }

    /// Advance the front image job one bounded slice — constructing its
    /// decoder state first if it just reached the front. Any failure drops
    /// the job (the prose already flows; the image renders as a placeholder).
    fn step_front_image(&mut self, storage: &mut dyn Storage) {
        let Some(job) = self.image_jobs.front_mut() else {
            return;
        };
        if job.build.is_none() {
            let built = self
                .epub
                .image_source(&job.name, storage)
                .and_then(|source| {
                    image::ImageBuild::new(source, storage, self.image_width, &job.path).ok()
                });
            match built {
                Some(build) => job.build = Some(build),
                None => {
                    self.image_jobs.pop_front();
                    return;
                }
            }
        }
        let done = match job.build.as_mut() {
            Some(build) => !matches!(build.step(storage), Ok(true)),
            None => true,
        };
        if done {
            self.image_jobs.pop_front();
        }
    }

    /// The [`ImageRef`](crate::doc::ImageRef) for `href`: reuse the already-
    /// decoded `.fim` in the cache directory (same image referenced twice, or a
    /// resumed build), else decode and persist it now.
    fn image_ref(
        &mut self,
        base: &str,
        href: &str,
        storage: &mut dyn Storage,
    ) -> Option<crate::doc::ImageRef> {
        // Resolve the href to its archive entry name *without* touching
        // storage, so the session cache below can skip both on-device costs of
        // a repeated reference: the cache-dir probe and the archive's
        // central-directory scan.
        let name = self.epub.image_name(base, href);
        // ponytail: 32-bit FNV of the entry name, like the cache key — a
        // collision between two images in one book would show the wrong
        // picture; widen if that ever bites.
        let id = fnv32(name.as_bytes());
        if let Some(&(_, width, height)) = self
            .resolved_images
            .iter()
            .find(|&&(known, _, _)| known == id)
        {
            return Some(crate::doc::ImageRef { id, width, height });
        }
        let path = image::fim_path(&self.dir, id);
        if let Some((width, height)) = image::stored_dims(&path, storage) {
            self.remember_image(id, width, height);
            return Some(crate::doc::ImageRef { id, width, height });
        }
        // Probe the headers for the record's dimensions (no decoder state
        // built); the pixel decode runs later as bounded background slices,
        // one job's state alive at a time.
        let source = self.epub.image_source(&name, storage)?;
        let (width, height) = image::probe_dims(source, storage, self.image_width).ok()?;
        if self.image_jobs.try_reserve(1).is_err() {
            return None; // skip the image, keep the book
        }
        self.image_jobs.push_back(ImageJob {
            name,
            path,
            build: None,
        });
        self.remember_image(id, width, height);
        Some(crate::doc::ImageRef { id, width, height })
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
    /// rest append. Returns whether anything was written (so the caller knows the
    /// section file — the reader's decoded frontier — grew).
    fn flush_records(&mut self, storage: &mut dyn Storage) -> Result<bool, EpubError> {
        if self.records.is_empty() {
            return Ok(false);
        }
        let path = section_file(&self.dir, self.next);
        if self.section_written {
            storage.append_file(&path, &self.records)?;
        } else {
            storage.write_file(&path, &self.records)?;
            self.section_written = true;
        }
        self.records.clear();
        Ok(true)
    }
}

// A `Builder` must be `Send`: it lives inside the reader activity, which the
// pager requires to be `Send` (so the emulator can drive the app from threads).
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Builder>();
};

/// How many record bytes to accumulate before flushing to a section file. Small
/// on purpose: it shares the heap with the ~44 KB DEFLATE window during a build.
const FLUSH_BYTES: usize = 8192;

/// Capacity reserved up front for the record buffer — a churn hint, not a bound:
/// the buffer flushes near `FLUSH_BYTES`, and the record encoder `try_reserve`s
/// anything beyond it rather than reallocating blindly, so exceeding it can't
/// OOM-panic.
const RECORD_CAPACITY: usize = 2 * FLUSH_BYTES;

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
/// paragraphs around every inline image and must rebuild to read continuously.)
const CACHE_FORMAT: u8 = 6;

/// Upper bound on the marker's size — it holds `"<format> <complete> <total>"`,
/// three small integers.
const MARKER_CAP: usize = 32;

/// The number of fully-cached spine sections recorded in `marker`, or 0 if the
/// marker is missing, unreadable, or from an incompatible format. Shared with
/// [`SectionedDocument`](crate::doc::structured::SectionedDocument), which reads
/// it to learn how far a background build has progressed.
pub(crate) fn cached_section_count(marker: &str, storage: &mut dyn Storage) -> usize {
    read_marker(marker, storage).map_or(0, |m| m.complete)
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

/// The completion marker's counts.
#[derive(Clone, Copy)]
struct MarkerState {
    complete: usize,
    total: usize,
}

/// Parse the marker (`"<format> <complete> <total>"`). `None` if missing,
/// unreadable, malformed, or written by a different [`CACHE_FORMAT`] — the
/// caller then rebuilds.
fn read_marker(marker: &str, storage: &mut dyn Storage) -> Option<MarkerState> {
    let mut buf = [0u8; MARKER_CAP];
    let n = storage.read_file(marker, &mut buf).ok()?;
    let text = core::str::from_utf8(buf.get(..n).unwrap_or(&[])).ok()?;
    let mut parts = text.split_whitespace();
    let format: u8 = parts.next()?.parse().ok()?;
    if format != CACHE_FORMAT {
        return None;
    }
    let complete: usize = parts.next()?.parse().ok()?;
    let total: usize = parts.next()?.parse().ok()?;
    Some(MarkerState { complete, total })
}

/// Stamp the marker with the current format and section counts.
fn write_marker(
    marker: &str,
    complete: usize,
    total: usize,
    storage: &mut dyn Storage,
) -> Result<(), StorageError> {
    let mut body = CACHE_FORMAT.to_string();
    body.push(' ');
    body.push_str(&complete.to_string());
    body.push(' ');
    body.push_str(&total.to_string());
    storage.write_file(marker, body.as_bytes())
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

/// FNV-1a over `bytes` — the cache key's hash, shared with the per-image
/// `.fim` ids.
fn fnv32(bytes: &[u8]) -> u32 {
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

    /// Drive a prepared build to completion (the "read until the whole book is
    /// decoded" path).
    fn drain(prepared: &mut Prepared, storage: &mut MemStorage) {
        if let Some(builder) = &mut prepared.build {
            while !builder.is_finished() {
                builder.step(storage).expect("step");
            }
        }
        prepared.build = None;
    }

    /// Page the whole (decoded-so-far) cache back to a single string of block
    /// texts, one block per line.
    fn decoded(storage: &mut MemStorage, prepared: &Prepared) -> String {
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
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());

        // A fresh open decodes only section 0 (the first chapter) — enough to
        // page — and hands back a builder for the rest.
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        assert!(prepared.build.is_some(), "more sections remain to decode");
        let after_open = decoded(&mut storage, &prepared);
        assert!(
            after_open.contains("Chapter One"),
            "first section pages at once: {after_open:?}"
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
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);

        // Reopening a fully-decoded book needs no builder and re-reads nothing.
        let reopened = open_epub("/book.epub", &mut storage, false, 480).expect("reopen");
        assert!(reopened.build.is_none(), "complete cache reused");
        let full = decoded(&mut storage, &reopened);
        assert!(full.contains("Chapter One"));
        assert!(full.contains("The second chapter, with an & entity."));
    }

    #[test]
    fn a_reopen_resumes_from_the_marker_without_re_decoding_done_sections() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());

        // Open + decode section 0 only (leave the builder mid-book), then "close"
        // by dropping the prepared build.
        let prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        assert!(prepared.build.is_some());
        let section0_path = section_file(&prepared.cache_dir, 0);
        let section0_before = storage
            .files
            .get(&section0_path)
            .cloned()
            .expect("section 0");
        drop(prepared); // close mid-decode

        // Reopen: resumes from the marker (section 1), leaving section 0 untouched.
        let mut reopened = open_epub("/book.epub", &mut storage, false, 480).expect("reopen");
        assert!(reopened.build.is_some(), "still has section 1 to decode");
        assert_eq!(
            storage.files.get(&section0_path),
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
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);

        // `force` ignores the complete cache and rebuilds from section 0.
        let mut forced = open_epub("/book.epub", &mut storage, true, 480).expect("forced");
        assert!(forced.build.is_some(), "force re-decodes, so work remains");
        drain(&mut forced, &mut storage);
        let full = decoded(&mut storage, &forced);
        assert!(full.contains("Chapter One"));
    }

    #[test]
    fn a_stale_format_marker_forces_a_fresh_build() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let marker = cache_file(
            &cache_key("/book.epub", storage.len("/book.epub").unwrap()),
            "don",
        );
        // A marker from an older cache format (v1 stored just the version).
        storage.seed(&marker, b"1");

        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        // Rebuilt from scratch: builder present, marker re-stamped at the current
        // format.
        assert!(prepared.build.is_some());
        drain(&mut prepared, &mut storage);
        assert!(decoded(&mut storage, &prepared).contains("Chapter One"));
        let restamped = storage.files.get(&marker).expect("marker");
        assert!(
            restamped.starts_with(b"6 "),
            "marker re-stamped at v6: {restamped:?}"
        );
    }

    #[test]
    fn the_in_flight_section_is_pageable_before_it_finishes() {
        // A tiny cover section, then a large body section that needs several
        // flushes to decode — so the reader can page into it while it is still
        // decoding (the "second page after the cover" case).
        let mut storage = MemStorage::default();
        let big = std::format!("<p>{}</p>", "Frontier sentence. ".repeat(2000));
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[("cover", "<p>Cover page.</p>"), ("body", &big)]),
        );

        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        let builder = prepared
            .build
            .as_mut()
            .expect("body section still to decode");
        // Flush the first part of the in-flight body section.
        loop {
            let step = builder.step(&mut storage).expect("step");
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
    fn an_empty_first_section_is_skipped_so_the_first_page_has_content() {
        // An image-only cover decodes to an empty section; the eager open must
        // skip past it and decode into the first section that has text, so the
        // reader never opens on a blank "· Decoding… ·" page.
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[
                ("cover", ""),
                ("body", "<p>Real reading content here.</p>"),
            ]),
        );
        let prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        let text = decoded(&mut storage, &prepared);
        assert!(
            text.contains("Real reading content here."),
            "open must decode past the empty cover: {text:?}"
        );
    }

    #[test]
    fn handles_an_empty_middle_section() {
        // A section whose XHTML has no prose decodes to an empty section file;
        // paging must cross it seamlessly (the SectionedDocument skips it).
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub(&[
                ("one", "<p>Alpha.</p>"),
                ("two", ""),
                ("three", "<p>Gamma.</p>"),
            ]),
        );
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);
        // The empty section's file exists but is zero bytes.
        let empty = section_file(&prepared.cache_dir, 1);
        assert_eq!(storage.files.get(&empty).map(|bytes| bytes.len()), Some(0));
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
        storage: &mut MemStorage,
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
        let mut storage = MemStorage::default();
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>before</p><img src=\"pic.png\"/><p>after</p>")],
                &[("pic.png", &png)],
            ),
        );
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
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
        let fims: std::vec::Vec<&String> = storage
            .files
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
    fn the_same_image_referenced_twice_is_decoded_once() {
        let mut storage = MemStorage::default();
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
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks(&mut storage, &prepared);
        let images: std::vec::Vec<_> = blocks.iter().filter(|(k, _)| k == "image").collect();
        assert_eq!(images.len(), 2, "both references page: {blocks:?}");
        assert_eq!(images[0], images[1], "same id and dims");
        let fims = storage.files.keys().filter(|k| k.ends_with(".fim")).count();
        assert_eq!(fims, 1, "one pixel file for both references");
    }

    #[test]
    fn a_missing_or_undecodable_image_is_skipped_without_failing_the_book() {
        let mut storage = MemStorage::default();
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
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks(&mut storage, &prepared);
        assert_eq!(
            blocks,
            std::vec![
                ("p".to_string(), "start".to_string()),
                ("p".to_string(), "end".to_string()),
            ],
            "text flows on with no image records"
        );
        assert_eq!(
            storage.files.keys().filter(|k| k.ends_with(".fim")).count(),
            0
        );
    }

    /// One decoded block flattened for asserting: kind, text, and its inline
    /// images as `(at, id, width, height)`.
    type DecodedBlock = (String, String, std::vec::Vec<(u32, u32, u16, u16)>);

    /// Every decoded block, flattened — so inline-image resolution can be
    /// asserted alongside block structure.
    fn decoded_blocks_inline(
        storage: &mut MemStorage,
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
        let mut storage = MemStorage::default();
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>before<img src=\"pic.png\">after</p>")],
                &[("pic.png", &png)],
            ),
        );
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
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
            storage.files.keys().filter(|k| k.ends_with(".fim")).count(),
            1
        );
    }

    #[test]
    fn a_figure_before_an_inline_paragraph_both_resolve() {
        // The figure splices a record *before* the paragraph, shifting the
        // inline slot's byte offset. The builder must patch the shifted slot —
        // an off-by-one here would corrupt the paragraph record.
        let mut storage = MemStorage::default();
        let png = tiny_png();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<img src=\"fig.png\"><p>a<img src=\"inl.png\">b</p>")],
                &[("fig.png", &png), ("inl.png", &png)],
            ),
        );
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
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
        let mut storage = MemStorage::default();
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>a<img src=\"bad.jpg\">b</p>")],
                &[("bad.jpg", b"\xFF\xD8not really a jpeg")],
            ),
        );
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);

        let blocks = decoded_blocks_inline(&mut storage, &prepared);
        assert_eq!(blocks.len(), 1, "paragraph not split: {blocks:?}");
        assert_eq!(blocks[0].1, "a\u{FFFC}b");
        assert!(blocks[0].2.is_empty(), "the failed image is a tombstone");
        assert_eq!(
            storage.files.keys().filter(|k| k.ends_with(".fim")).count(),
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

        let mut storage = CountingStorage::default();
        storage.inner.seed("/book.epub", &epub);
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        storage.take(); // the open has its own budget, asserted elsewhere
        let builder = prepared
            .build
            .as_mut()
            .expect("the dense section still decodes");
        let mut worst_opens = 0u64;
        let mut steps = 0u32;
        loop {
            let step = builder.step(&mut storage).expect("step");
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
        let blocks = decoded_blocks_inline(&mut storage.inner, &prepared);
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

        let mut storage = MemStorage::default();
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
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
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
    /// images (equations) plus multi-megabyte DEFLATEd charts.
    fn hostile_image_epub() -> std::vec::Vec<u8> {
        let tiny = tiny_png();
        let chart = noise_png(1200, 1600);
        let mut dense = std::string::String::from("<p>intro</p>");
        for i in 0..30 {
            dense.push_str(&std::format!("<p>eq {i}</p><img src=\"t{i}.png\"/>"));
        }
        let mut images: std::vec::Vec<(std::string::String, &[u8])> = (0..30)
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
    #[test]
    fn background_steps_stay_within_the_storage_io_budget() {
        const MAX_OPENS_PER_STEP: u64 = 12;
        const MAX_OPS_PER_STEP: u64 = 40;
        const MAX_BYTES_PER_STEP: u64 = 192 * 1024;

        let mut storage = CountingStorage::default();
        storage.inner.seed("/book.epub", &hostile_image_epub());
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        storage.take(); // the open has its own (coarser) budget below

        let builder = prepared.build.as_mut().expect("build in progress");
        let mut worst = StorageOps::default();
        let mut steps = 0u32;
        loop {
            let step = builder.step(&mut storage).expect("step");
            let used = storage.take();
            worst.ops = worst.ops.max(used.ops);
            worst.opens = worst.opens.max(used.opens);
            worst.bytes = worst.bytes.max(used.bytes);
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
    }

    /// The open itself (archive walk + first readable page) gets a coarser
    /// ceiling: it may decode a cover, but must never degenerate into
    /// per-image directory storms.
    #[test]
    fn opening_a_chart_heavy_book_stays_within_the_storage_io_budget() {
        const MAX_OPENS_ON_OPEN: u64 = 60;

        let mut storage = CountingStorage::default();
        storage.inner.seed("/book.epub", &hostile_image_epub());
        let _prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        let used = storage.take();
        assert!(
            used.opens <= MAX_OPENS_ON_OPEN,
            "open performed {} path-opens (budget {MAX_OPENS_ON_OPEN})",
            used.opens
        );
    }

    #[test]
    fn a_resumed_build_reuses_the_decoded_image_of_a_committed_section() {
        let mut storage = MemStorage::default();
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
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        let marker = prepared.marker.clone();
        {
            let builder = prepared.build.as_mut().expect("build in progress");
            let mut guard = 0;
            while cached_section_count(&marker, &mut storage) < 1 {
                builder.step(&mut storage).expect("step");
                guard += 1;
                assert!(guard < 10_000, "section 0 must commit");
            }
        }
        let fim_path = storage
            .files
            .keys()
            .find(|k| k.ends_with(".fim"))
            .cloned()
            .expect("image decoded before the section committed");
        let fim_before = storage.files.get(&fim_path).cloned().expect("fim");
        drop(prepared); // close mid-book

        let mut reopened = open_epub("/book.epub", &mut storage, false, 480).expect("reopen");
        drain(&mut reopened, &mut storage);
        assert_eq!(
            storage.files.get(&fim_path),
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
    fn a_large_image_decodes_across_many_bounded_steps() {
        // The input-responsiveness contract: a multi-megabyte figure must cost
        // many short background steps, not one monster step (which starved
        // button input for seconds on device).
        let mut storage = MemStorage::default();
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
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        let builder = prepared.build.as_mut().expect("build in progress");
        let mut steps = 0u32;
        loop {
            let step = builder.step(&mut storage).expect("step");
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
        let mut storage = MemStorage::default();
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
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        {
            let builder = prepared.build.as_mut().expect("build in progress");
            // Step until the image's first batches hit storage, then stop —
            // a partial `.fim` with a valid header but missing rows.
            let mut guard = 0;
            while !storage.files.keys().any(|k| k.ends_with(".fim")) {
                builder.step(&mut storage).expect("step");
                guard += 1;
                assert!(guard < 10_000, "the image must start flushing");
            }
        }
        let fim_path = storage
            .files
            .keys()
            .find(|k| k.ends_with(".fim"))
            .cloned()
            .expect("partial fim");
        assert_eq!(
            image::stored_dims(&fim_path, &mut storage),
            None,
            "a partial file must not pass the reuse probe"
        );
        drop(prepared); // close mid-image; the marker never advanced

        let mut reopened = open_epub("/book.epub", &mut storage, false, 480).expect("reopen");
        drain(&mut reopened, &mut storage);
        assert_eq!(
            image::stored_dims(&fim_path, &mut storage),
            Some((480, 640)),
            "the resume re-decodes the interrupted image in full"
        );
        let blocks = decoded_blocks(&mut storage, &reopened);
        assert!(
            blocks.iter().any(|(k, _)| k == "image"),
            "the image pages after the resume: {blocks:?}"
        );
    }

    #[test]
    fn a_broken_epub_errors_and_writes_no_marker() {
        let mut storage = MemStorage::default();
        storage.seed("/bad.epub", b"not an epub");
        assert!(open_epub("/bad.epub", &mut storage, false, 480).is_err());
        assert!(storage.files.keys().all(|k| !k.ends_with(".don")));
    }

    /// A titled EPUB fixture and its sidecar path on storage.
    fn seed_titled_epub(storage: &mut MemStorage) -> String {
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_titled(
                "The Sidecar Papers",
                "Ann Author",
                &[("s", "<p>Some body text.</p>")],
            ),
        );
        let len = storage.len("/book.epub").expect("len");
        cache_file(&cache_key("/book.epub", len), "met")
    }

    #[test]
    fn open_carries_the_metadata_and_writes_the_sidecar() {
        let mut storage = MemStorage::default();
        let met = seed_titled_epub(&mut storage);

        let prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        assert_eq!(prepared.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(prepared.meta.author.as_deref(), Some("Ann Author"));
        assert_eq!(
            storage.files.get(&met).map(|v| v.as_slice()),
            Some(b"The Sidecar Papers\nAnn Author\n".as_slice()),
            "sidecar written next to the marker"
        );
    }

    #[test]
    fn a_complete_cache_serves_meta_from_the_sidecar_without_the_archive() {
        let mut storage = MemStorage::default();
        seed_titled_epub(&mut storage);
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);

        // Clobber the EPUB (same length, so the cache key still matches): a
        // fast-path reopen must not touch the archive, only the sidecar.
        let len = storage.len("/book.epub").expect("len") as usize;
        storage.seed("/book.epub", &std::vec![0u8; len]);
        let reopened = open_epub("/book.epub", &mut storage, false, 480).expect("reopen");
        assert!(reopened.build.is_none(), "complete cache reused");
        assert_eq!(reopened.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(reopened.meta.author.as_deref(), Some("Ann Author"));
    }

    #[test]
    fn a_missing_sidecar_on_a_complete_cache_is_backfilled() {
        let mut storage = MemStorage::default();
        let met = seed_titled_epub(&mut storage);
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);
        // A cache built by firmware that predates the sidecar.
        storage.files.remove(&met);

        let reopened = open_epub("/book.epub", &mut storage, false, 480).expect("reopen");
        assert!(reopened.build.is_none(), "cache still complete");
        assert_eq!(
            reopened.meta.title.as_deref(),
            Some("The Sidecar Papers"),
            "metadata re-parsed from the archive"
        );
        assert!(storage.files.contains_key(&met), "sidecar backfilled");
    }

    #[test]
    fn a_failed_backfill_parse_leaves_the_sidecar_missing_for_a_retry() {
        let mut storage = MemStorage::default();
        let met = seed_titled_epub(&mut storage);
        let original = storage.files.get("/book.epub").cloned().expect("epub");
        let mut prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        drain(&mut prepared, &mut storage);
        storage.files.remove(&met);

        // The backfill parse fails (the archive is garbage of the same
        // length): the open still succeeds, but no blank sidecar is cached —
        // "no metadata" must never be recorded from a failed read.
        storage.seed("/book.epub", &std::vec![0u8; original.len()]);
        let reopened = open_epub("/book.epub", &mut storage, false, 480).expect("reopen");
        assert!(reopened.build.is_none(), "cache still complete");
        assert_eq!(reopened.meta, BookMeta::default());
        assert!(
            !storage.files.contains_key(&met),
            "a failed parse must not cache a blank sidecar"
        );

        // Once the archive reads again, the next open backfills for real.
        storage.seed("/book.epub", &original);
        let healed = open_epub("/book.epub", &mut storage, false, 480).expect("heal");
        assert_eq!(healed.meta.title.as_deref(), Some("The Sidecar Papers"));
        assert!(storage.files.contains_key(&met), "sidecar backfilled");
    }

    #[test]
    fn a_book_without_metadata_writes_a_blank_sidecar() {
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &sample_epub());
        let len = storage.len("/book.epub").expect("len");
        let met = cache_file(&cache_key("/book.epub", len), "met");

        let prepared = open_epub("/book.epub", &mut storage, false, 480).expect("open");
        assert_eq!(prepared.meta, BookMeta::default());
        assert_eq!(
            storage.files.get(&met).map(|v| v.as_slice()),
            Some(b"\n\n".as_slice()),
            "blank sidecar recorded so later opens don't re-parse"
        );
    }

    #[test]
    fn book_meta_reads_the_sidecar_and_is_none_before_any_open() {
        let mut storage = MemStorage::default();
        seed_titled_epub(&mut storage);
        assert_eq!(
            book_meta("/book.epub", &mut storage),
            None,
            "no sidecar before the first open"
        );

        open_epub("/book.epub", &mut storage, false, 480).expect("open");
        let meta = book_meta("/book.epub", &mut storage).expect("sidecar");
        assert_eq!(meta.title.as_deref(), Some("The Sidecar Papers"));
        assert_eq!(meta.author.as_deref(), Some("Ann Author"));
    }
}
