//! The reader: page through a book and render one screen at a time.
//!
//! This activity is a thin controller now. It resolves what to read (a `.txt`
//! directly, or an EPUB via its decoded block cache — see [`crate::book`]),
//! restores and persists the reading position, turns button input into
//! page moves, and draws the current page. All the layout work — streaming the
//! book, wrapping it, and tracking the resumable position and back-stack —
//! lives in the format-agnostic [`Pager`], which pages any [`Document`].
//!
//! The concerns split across the submodules: [`content`] resolves what a path
//! holds, [`view`] lowers the page to widgets, [`images`] budgets the visible
//! page's pictures, [`decode`] steps the background build (and its retry), and
//! [`restore`] lands the saved place across a still-running decode.
//!
//! [`Document`]: crate::doc::Document

mod content;
mod decode;
mod images;
mod restore;
mod view;

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ferris_hal::{Button, DeviceModel, InputEvent, Storage};

use crate::activity::{Activity, Background, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::book::pagemap::{self, MapBuilder, MapKey, PageMap};
use crate::book::{Builder, InflatePool, Prepared};
use crate::doc::paginate::Pager;
use crate::doc::structured::{self, SectionedDocument};
use crate::doc::text::TextDocument;
use crate::doc::{Document, Position};
use crate::layout::Widget;
use crate::progress::Progress;
use crate::render::RenderCtx;
use crate::settings::ImageTones;
use crate::typography::{Font, ReadSize};

use content::{display_name, resolve_content, Content};
use decode::DecodeRetry;
use view::geometry;

/// Unsaved page turns that force a place-save even while storage is busy
/// (the cold-decode session, where the idle-instant save never gets a slot).
/// The most reading a crash, dead battery, or reflash can lose mid-decode.
const AUTOSAVE_TURNS: u16 = 20;

/// A book open at some page. Boxed by `activities` (it carries the pager's page
/// buffers) rather than widening every other, small `ActivityState` variant.
pub struct ReaderActivity {
    /// Absolute book path — the title and the saved reading place key off it
    /// (for an EPUB this is the `.epub` itself, not its block cache).
    path: String,
    /// Session-owned progress database. Its validated input buffer is retained
    /// as the serialized model, so autosaves update and write it without
    /// reconstructing heap state at the decode trough.
    progress: Progress,
    /// Title shown at the top: the book's OPF title when its metadata declares
    /// one, else the file name without directory or extension.
    title: String,
    /// `Some(message)` when the book can't be paged: Markdown (still awaiting a
    /// styling pass) or an EPUB that failed to decode. The reader shows the
    /// notice instead of a page, and persists nothing. `None` once there is text
    /// to page — a `.txt` or a decoded EPUB cache — and then [`pager`] is set.
    ///
    /// [`pager`]: Self::pager
    notice: Option<&'static str>,
    /// The layout engine over the book's text; `None` exactly when [`notice`] is
    /// set.
    ///
    /// [`notice`]: Self::notice
    pager: Option<Pager>,
    /// The resumable EPUB decoder while a background build is in progress;
    /// `None` for a `.txt`, a notice, or once the book is fully decoded. Dropped
    /// when the reader is popped, which stops decoding.
    build: Option<Builder>,
    /// The page-map build, run in the background after decode finishes when no
    /// valid map is cached yet. It records every page start and persists them, so
    /// the next open resumes a deeply-read book at once (see [`crate::book::pagemap`]).
    /// `None` for a `.txt`, a notice, while decoding, or once a map exists.
    map_build: Option<MapBuilder>,
    /// The EPUB cache location and reading parameters the page-map keys off, kept
    /// so a build can be started and persisted. `None` for a `.txt` or a notice
    /// (no cache directory to hold a map).
    map_ctx: Option<MapCtx>,
    /// A valid page-map is already cached for how the book is being read, so no
    /// background build is needed this session.
    have_map: bool,
    /// The EPUB's cache directory, where decoded image pixel files live
    /// (`<dir>/<n>/<id>.fim`, bucketed — see `book::image::bucket_dir`). `None`
    /// for a `.txt` or a notice — nothing to load images from.
    image_dir: Option<String>,
    /// The EPUB cache's completion marker path — what a pending legacy (flat)
    /// place is re-translated against as the rebuild progresses. `None` for a
    /// `.txt` or a notice.
    marker: Option<String>,
    /// Decoded pixels for the images on the *visible* page — plus the
    /// neighbouring pages' images kept warm around them, all sharing the
    /// [`MAX_PAGE_IMAGE_BYTES`](images::MAX_PAGE_IMAGE_BYTES) budget. On the
    /// device every cold image load costs two FAT path walks (~450 ms), which
    /// made turning onto an equation-dense page take a second — so images are
    /// loaded off-turn where possible ([`prefetch_neighbor_images`]) and kept
    /// when the page turns away. An image too large for the budget rides as a
    /// banded entry instead — drawn straight from its `.fim` at render time
    /// (#57) — so only a picture that is *not decoded yet* draws as a
    /// placeholder box.
    ///
    /// [`prefetch_neighbor_images`]: Self::prefetch_neighbor_images
    page_images: Vec<(u32, images::PageImage)>,
    /// Image ids on the visible page, reused by every sync. The pager bounds
    /// this to 64 page items plus 64 inline-image anchors; keeping the
    /// 516-byte device buffer in this existing heap box avoids both recurring
    /// heap churn and a large firmware-stack temporary.
    page_image_ids: images::PageImageIds,
    /// The page whose prev/next neighbours have already been prefetched into
    /// [`page_images`](Self::page_images) — `None` (or stale, after any page
    /// change) means the background loop owes a prefetch pass.
    prefetched_at: Option<Position>,
    /// The saved reading place the reader has not been able to reach yet — set
    /// when a book is opened mid-decode (a fresh install or a `CACHE_FORMAT` bump
    /// re-decodes every book) and the place is past the decoded edge. The reader
    /// shows the first available page meanwhile and advances to this place the
    /// moment its content decodes; until then the place is *not* overwritten on
    /// exit, so an interrupted restore never loses the bookmark. `None` once
    /// reached, or when the user navigates away first.
    ///
    /// Usually section-encoded; a **legacy flat offset** (saved by firmware
    /// before positions were tagged, and past the decoded prefix at open) is
    /// kept here untranslated and re-translated as sections complete — the
    /// rebuild reproduces the same section lengths, so the offset maps exactly
    /// once decode passes it (see [`retranslate_pending`]).
    ///
    /// [`retranslate_pending`]: Self::retranslate_pending
    pending_resume: Option<Position>,
    /// The pending EPUB offset carries this cache format's stamp (or is an
    /// explicit benchmark override), so retries may rebuild its target fragment.
    fast_target: bool,
    /// How images render this session (see [`ImageTones`]): the B&W modes
    /// collapse grays as each image loads, so affected pages present in a
    /// single refresh instead of paying the second (grayscale) pass.
    image_tones: ImageTones,
    /// Page turns since the place was last persisted. Non-zero = the on-disk
    /// bookmark is stale; the background autosave brings it current (see
    /// [`owes_save`](Self::owes_save)) so a reboot, a dead battery, or a
    /// reflash mid-book can no longer roll the reader back to the last
    /// Back-exit.
    unsaved_turns: u16,
    /// A save trigger fired while storage was busy (the turn cap, or the
    /// shell's dwell heartbeat): the next background slice persists the place
    /// even mid-decode.
    save_due: bool,
    /// The session-lifetime DEFLATE window pool, loaned into every build and
    /// map slice (see `book::coro`): owning it here — outside the build — is
    /// what keeps the ~43 KB window alive across build deaths, so a retry
    /// never has to re-carve it from a first-fit-shattered heap (the exact
    /// OutOfMemory that exhausted five straight retry attempts on device).
    env: alloc::boxed::Box<dyn crate::book::EnvFactory>,
    /// The wrap width images and rebuilt decoders use — the decode retry's
    /// own copy, NOT borrowed from [`map_ctx`](Self::map_ctx): that field is
    /// absent under the disable-cache debug mode, and the retry borrowing it
    /// silently disabled the whole recovery path exactly where it was needed
    /// most (every "mystery" dead-end state on device traced to this).
    content_width: u32,
    /// The last decode step error, kept for the `status` debug dump — the
    /// three silent decode deaths were undiagnosable without it.
    last_decode_error: Option<&'static str>,
    /// The 5%-bucket of the restore banner's byte percentage last painted —
    /// the repaint trigger that keeps "Restoring your place - N%" moving
    /// *within* the one section it waits on (section-count progress repaints
    /// would leave it frozen at its first value).
    restore_bucket_shown: Option<u8>,
    /// The alloc-site stamp captured at the *moment* the build error arrived —
    /// the rolling stamp keeps moving with reading-time image loads, so
    /// without this latch the failing site is unreadable by the time `status`
    /// is asked.
    fail_stamp: (u8, u32),
    /// Backoff state after the background decode died on a storage error —
    /// `Some` from the first error until the decode makes forward progress
    /// again (or the book completes). The decode used to die *silently* here:
    /// one transient SD error killed the whole build with no retry, no log,
    /// and no banner. See [`resume_decode`](Self::resume_decode).
    decode_retry: Option<DecodeRetry>,
    /// A decode-machine outcome waiting for storage: recorded by
    /// `poll_machines` (which runs storage-free), applied by the next
    /// `run_background` (which has storage).
    pending_step: Option<(
        Result<crate::book::Step, crate::book::EpubError>,
        usize,
        usize,
    )>,
    /// The page-map build finished; persist it on the next storage slice.
    map_done: bool,
    /// The page whose dropped images have all been backfilled (or attempted) —
    /// `None` (or stale, after a page change) means the background loop should
    /// check the visible page for images the fragmented decode dropped and
    /// re-decode them now the heap has recovered (see
    /// [`backfill_page_image`](Self::backfill_page_image)).
    backfilled_at: Option<Position>,
    /// Image ids a post-decode backfill already tried and failed (a hash miss,
    /// an unindexed entry, a genuinely broken image) — skipped so the loop
    /// never re-attempts them forever. Bounded by the book's image count.
    backfill_failed: Vec<u32>,
    /// The last backfill attempt's `(id, outcome)` — for the `status` debug
    /// line, so a cover that won't backfill names its failure without a device
    /// in the loop.
    backfill_diag: (u32, crate::book::Backfill),
}

impl ReaderActivity {
    /// Open `path`, resuming at its saved place (or the start). `model` fixes
    /// the wrap geometry for the session. The open is bounded: nothing decodes
    /// here (#48) — an EPUB's whole decode, first page included, streams via
    /// [`run_background`] slices, and on a cold cache the reader briefly shows
    /// the progress banner until the first slice reveals content. The reader
    /// pages the cache through a [`SectionedDocument`], a `.txt` through a
    /// [`TextDocument`]. `disable_cache` (the debug setting) forces the EPUB to
    /// re-decode instead of reusing its cache; `image_tones` picks between the
    /// panel's four tones and B&W-collapsed images (see [`ImageTones`]).
    ///
    /// [`run_background`]: Activity::run_background
    #[allow(clippy::too_many_arguments)] // the open-time facts arrive together
    pub fn open(
        path: String,
        model: DeviceModel,
        disable_cache: bool,
        font_size: ReadSize,
        image_tones: ImageTones,
        resume_override: Option<Position>,
        storage: &mut dyn Storage,
        pool: &mut InflatePool,
        env: &dyn crate::book::EnvFactory,
    ) -> Self {
        crate::profile_scope!("reader.open");
        let mut title = display_name(&path).to_string();
        // The book reads in the Luxi serif face at the chosen size; headings
        // scale with it (see `Font::reading_heading`). UI chrome is unaffected.
        let body_font = Font::Reading(font_size);
        let (content_width, page_height) = geometry(model, body_font);
        // The saved place is loaded *before* the EPUB is opened: its section
        // (when section-encoded) steers the decoder to decode that section
        // first, so a deeply-read book restores without decoding the prefix.
        let mut progress = Progress::load(storage);
        progress.prepare_for(&path);
        let fast_target =
            resume_override.is_some() || progress.current_cache_position_for(&path).is_some();
        let mut saved_pos = resume_override.or_else(|| progress.position_for(&path));
        let target = saved_pos.and_then(|pos| structured::split_section_position(pos.block));
        // Images are stored at most content-width wide, so the common case
        // blits 1:1 with no per-render resampling.
        let (content, notice) = resolve_content(
            &path,
            disable_cache,
            content_width,
            target,
            fast_target,
            storage,
            pool,
            env,
        );
        let mut build = None;
        let mut map_ctx = None;
        let mut have_map = false;
        let mut image_dir = None;
        let mut marker_path = None;
        let pager = content.map(|content| {
            let doc: Box<dyn Document + Send> = match content {
                Content::Text(p) => Box::new(TextDocument::new(p)),
                Content::Epub(prepared) => {
                    let Prepared {
                        cache_dir,
                        marker,
                        fragment,
                        build: remaining,
                        meta,
                    } = *prepared;
                    build = remaining;
                    image_dir = Some(cache_dir.clone());
                    marker_path = Some(marker.clone());
                    if let Some(book_title) = meta.title {
                        title = book_title;
                    }
                    // A legacy saved place (a flat byte offset from a session
                    // before positions became section-encoded) is translated
                    // exactly against the decoded prefix. An offset the prefix
                    // doesn't cover yet stays *untranslated*: the rebuild
                    // reproduces the same section lengths, so it is re-tried as
                    // sections complete (see `retranslate_pending`) — never
                    // silently dropped.
                    if let Some(pos) = saved_pos {
                        if structured::split_section_position(pos.block).is_none() {
                            if let Some(block) =
                                structured::translate_flat(&cache_dir, &marker, pos.block, storage)
                            {
                                saved_pos = Some(Position {
                                    block,
                                    within: pos.within,
                                });
                            }
                        }
                    }
                    // The page-map is a card-cache artifact: with the cache
                    // disabled (the decoder-iteration debug toggle) the book is
                    // re-decoded every open and the map is never loaded, so
                    // building it would be pure wasted background work — skip it.
                    if !disable_cache {
                        map_ctx = Some(MapCtx {
                            cache_dir: cache_dir.clone(),
                            marker: marker.clone(),
                            content_width,
                            page_height,
                            font_size,
                        });
                    }
                    Box::new(SectionedDocument::with_fragment(
                        cache_dir, marker, fragment, storage,
                    ))
                }
            };
            let mut pager = Pager::open(doc, content_width, page_height, body_font, storage);
            // Restore the saved place *without* blocking the open. A page-map (from
            // a prior session, valid only once the book is fully decoded) seeds the
            // Prev history in memory and lands on the place — `O(1)`. With no map,
            // seek straight to the place instead of re-paginating the whole way
            // there: the re-pagination is `O(pages)` of SD reads and runs before the
            // first render, so a deep place froze the open with no feedback. Seek is
            // `O(1)` when the place is decoded; when it is not yet (a fresh decode,
            // place past the decoded set), park on the first page of the place's
            // *section* — the decoder is bringing that section in first — and let
            // the background restore land on it (see [`try_resume_pending`], with a
            // progress hint).
            //
            // [`try_resume_pending`]: Self::try_resume_pending
            let map = map_ctx
                .as_ref()
                .filter(|_| build.is_none())
                .and_then(|ctx| PageMap::load(&ctx.cache_dir, ctx.key(), storage));
            have_map = map.is_some();
            if let Some(saved) = saved_pos {
                match &map {
                    Some(map) => pager.resume_from_starts(storage, saved, map.starts()),
                    None => {
                        pager.seek(storage, saved);
                        if pager.item_count() == 0 && saved != Position::default() {
                            // The place didn't lay out. If its section is already
                            // fully decoded (a complete cache whose bytes were
                            // since rewritten — the disable-cache iteration
                            // workflow), the offset is just stale: snap to the
                            // nearest record boundary. Otherwise it simply isn't
                            // decoded yet: park at the place's section start
                            // (the decoder brings that section in first), falling
                            // back to the book start if even that has nothing.
                            let snap = structured::split_section_position(saved.block)
                                .filter(|&(section, _)| {
                                    build.as_ref().is_none_or(|b| b.is_decoded(section))
                                })
                                .and_then(|(section, local)| {
                                    structured::snap_to_record(
                                        &image_dir.clone()?,
                                        section,
                                        local,
                                        storage,
                                    )
                                });
                            if let Some(block) = snap {
                                pager.seek(storage, Position { block, within: 0 });
                            }
                            if pager.item_count() == 0 {
                                let section_start = target
                                    .map(|(section, _)| Position {
                                        block: structured::section_position(section, 0),
                                        within: 0,
                                    })
                                    .unwrap_or_default();
                                pager.seek(storage, section_start);
                                if pager.item_count() == 0 && section_start != Position::default() {
                                    pager.seek(storage, Position::default());
                                }
                            }
                        }
                    }
                }
            }
            pager
        });
        // The open decodes nothing (#48): on a cold cache the page is empty here
        // and the scene shows the progress banner instead. The first background
        // slices reveal the first content and `land_first_content` puts the
        // reader on it — so the open turn stays bounded to what is already on
        // disk, and a Back press cancels a cold open instead of waiting it out.
        //
        // A saved place past the decoded edge of a still-decoding book: the reader
        // couldn't land on it (it fell back to the first available page). Remember
        // it so the background decode slides onto it as its content arrives, and so
        // exit doesn't overwrite it in the meantime.
        let pending_resume = saved_pos.filter(|&saved| {
            saved != Position::default()
                && build.is_some()
                && pager.as_ref().is_some_and(|p| p.position() != saved)
        });
        let mut activity = Self {
            path,
            progress,
            title,
            notice,
            pager,
            build,
            map_build: None,
            map_ctx,
            have_map,
            image_dir,
            marker: marker_path,
            page_images: Vec::new(),
            page_image_ids: images::PageImageIds::new(),
            prefetched_at: None,
            pending_resume,
            fast_target,
            image_tones,
            unsaved_turns: 0,
            save_due: false,
            env: env.clone_box(),
            content_width,
            last_decode_error: None,
            restore_bucket_shown: None,
            fail_stamp: (0, 0),
            decode_retry: None,
            pending_step: None,
            map_done: false,
            backfilled_at: None,
            backfill_failed: Vec::new(),
            backfill_diag: (0, crate::book::Backfill::Ok),
        };
        // If the book is already fully decoded and lacks a valid map, start the
        // background build now (nothing else will trigger it — the decode phase
        // that normally does is already finished).
        activity.ensure_map_build(storage);
        let _ = activity.sync_page_images(storage);
        activity
    }

    /// The background autosave (and the shell's sleep intercept): persist the
    /// place if any turns are unsaved. A no-op while a restore is pending —
    /// the reader is parked, not where the user was reading, and writing now
    /// would overwrite the real bookmark.
    pub fn save_place(&mut self, storage: &mut dyn Storage) {
        self.save_due = false;
        if self.unsaved_turns == 0 || self.pending_resume.is_some() {
            return;
        }
        self.persist_place(storage);
    }

    /// One-line internal state dump for the `status` debug command.
    pub fn debug_status(&self) -> heapless::String<256> {
        use core::fmt::Write as _;
        let mut out = heapless::String::new();
        let _ = write!(
            out,
            "reader build={} map={} pending={} turns={} save_due={} images={}b/{}",
            match &self.build {
                Some(b) => {
                    let (done, total) = b.progress();
                    let _ = (done, total);
                    "yes"
                }
                None => "no",
            },
            self.map_build.is_some(),
            self.pending_resume.is_some(),
            self.unsaved_turns,
            self.save_due,
            self.page_images
                .iter()
                .map(|(_, i)| i.byte_len())
                .sum::<usize>(),
            self.page_images.len(),
        );
        if let Some((done, total)) = self.build.as_ref().map(|b| b.progress()) {
            let _ = write!(out, " progress={done}/{total}");
        }
        if let Some((id, steps)) = self.build.as_ref().map(|b| b.image_debug()) {
            let _ = write!(out, " img={id:08x}:{steps}");
        }
        match &self.decode_retry {
            Some(r) => {
                let _ = write!(
                    out,
                    " retry=attempt:{}/ticks:{}/due:{}",
                    r.attempts, r.ticks_left, r.due
                );
            }
            None => {
                let _ = write!(out, " retry=none");
            }
        }
        let _ = write!(
            out,
            " last_err={} fail_site={}:{} alloc_site={} alloc_size={}",
            self.last_decode_error.unwrap_or("none"),
            self.fail_stamp.0,
            self.fail_stamp.1,
            crate::book::last_big_alloc_site(),
            crate::book::last_big_alloc_size(),
        );
        let _ = write!(
            out,
            " backfill={} wants={} id={:08x}:{:?}",
            self.backfilled_at.is_some(),
            self.wants_image_backfill(),
            self.backfill_diag.0,
            self.backfill_diag.1,
        );
        out
    }

    /// Whether the saved position still has to land. Debug performance
    /// instrumentation uses this to avoid calling the temporary section-start
    /// page "restored" merely because it already contains readable text.
    pub(crate) fn restore_pending(&self) -> bool {
        self.pending_resume.is_some()
    }

    /// Whether the page reached during a normal book open is ready for its
    /// ghost-clearing presentation. Progress/restore screens stay fast; the
    /// first page without a decode banner or recoverable image placeholder
    /// gets one clean Full refresh.
    pub(crate) fn open_page_ready(&self) -> bool {
        if self.pending_resume.is_some() {
            return false;
        }
        let Some(pager) = &self.pager else {
            return true; // a notice is already the final open screen
        };
        if pager.errored() || (pager.item_count() == 0 && self.build.is_none()) {
            return true;
        }
        if pager.item_count() == 0 || (self.build.is_some() && pager.at_end()) {
            return false;
        }
        self.page_image_ids
            .iter()
            .all(|&id| self.has_page_image(id))
            || (self.build.is_none() && !self.wants_image_backfill())
    }

    /// Whether all persistent artifacts needed by a warm-cache TTFR open were
    /// present at construction. Neighbour prefetch deliberately does not count:
    /// it runs after the visible restored page is already complete and therefore
    /// cannot affect either TTFR milestone.
    pub(crate) fn benchmark_cache_ready(&self) -> bool {
        self.build.is_none()
            && self.map_build.is_none()
            && self.have_map
            && self.pending_resume.is_none()
            && self.decode_retry.is_none()
            && !self.wants_image_backfill()
    }

    /// Start the background page-map build when it is both possible and needed:
    /// there is a cache directory (EPUB), decoding has finished, and no valid map
    /// is cached yet. A no-op otherwise, so it is safe to call on open and again
    /// when decoding completes.
    fn ensure_map_build(&mut self, storage: &mut dyn Storage) {
        // (constructed through the erased env so the machine can reach
        // storage on its own once the shell polls it)
        if self.have_map || self.build.is_some() || self.map_build.is_some() {
            return;
        }
        let Some(ctx) = &self.map_ctx else {
            return; // a .txt or a notice: no cache directory to hold a map
        };
        self.map_build = self.env.map_builder(
            ctx.cache_dir.clone(),
            ctx.marker.clone(),
            ctx.content_width,
            ctx.page_height,
            ctx.body_font(),
            storage,
        );
    }

    /// Persist the current place unconditionally (the caller has decided a
    /// save is appropriate — see [`exit`](Self::exit) and
    /// [`save_place`](Self::save_place) for the gates).
    fn persist_place(&mut self, storage: &mut dyn Storage) {
        if let Some(pager) = &self.pager {
            self.progress.set(&self.path, pager.position());
            let _ = self.progress.save(storage);
        }
        // Cleared even on the (unreachable) no-pager path, so `owes_save`
        // can never wedge the background loop on a save that cannot happen.
        self.unsaved_turns = 0;
        self.save_due = false;
    }

    /// The background loop owes a place-save: turns are unsaved and either a
    /// trigger fired ([`save_due`](Self::save_due): the turn cap, the dwell
    /// heartbeat) or storage has gone fully idle — in which case the save runs
    /// immediately rather than waiting out the 20-turn cap.
    fn owes_save(&self) -> bool {
        self.unsaved_turns > 0
            && self.pending_resume.is_none()
            && (self.save_due
                || (self.build.is_none() && self.map_build.is_none() && !self.wants_prefetch()))
    }

    /// Commit the current place and leave the book. A book showing a notice has
    /// no place worth saving; and while a restore is still pending (the saved
    /// place hasn't decoded yet) the reader is parked on the first page, *not*
    /// where the user was reading — so persisting now would overwrite the real
    /// bookmark. Leave it untouched: the next open resumes from it again.
    fn exit(&mut self, storage: &mut dyn Storage) -> Outcome {
        if self.pending_resume.is_none() {
            self.persist_place(storage);
        }
        Outcome::Pop
    }

    /// Detach a closing reader until its decode machine has returned every
    /// borrowed pool buffer. Page-map work owns no pool resources and can stop
    /// immediately.
    pub(crate) fn begin_close(&mut self) -> bool {
        self.page_images = Vec::new();
        self.pager = None;
        self.map_build = None;
        self.map_done = false;
        self.build.is_some()
    }

    pub(crate) fn poll_close(&mut self, cx: &mut core::task::Context<'_>) -> core::task::Poll<()> {
        let Some(build) = &mut self.build else {
            return core::task::Poll::Ready(());
        };
        match build.poll_cancel(cx) {
            core::task::Poll::Ready(()) => {
                self.build = None;
                core::task::Poll::Ready(())
            }
            core::task::Poll::Pending => core::task::Poll::Pending,
        }
    }
}

impl Activity for ReaderActivity {
    fn name(&self) -> &'static str {
        "reader"
    }

    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        let storage = ctx.storage;
        let back_pressed = matches!(
            event,
            Event::Input(InputEvent::Press(Button::Back) | InputEvent::LongPress(Button::Back))
        );
        if matches!(event, Event::Input(InputEvent::Press(Button::Confirm))) {
            return Outcome::Stay(RenderRequest::Full);
        }

        let decoding = self.build.is_some();
        let Some(pager) = &mut self.pager else {
            // A notice screen: only Back does anything (return to the list).
            return if back_pressed {
                Outcome::Pop
            } else {
                Outcome::Stay(RenderRequest::None)
            };
        };

        let turned = match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => {
                // Pick up any page the background decode produced silently, then
                // advance only onto a fully-decoded page — never a half-drawn one.
                if pager.at_end() {
                    pager.refresh_tail(storage);
                }
                pager.advance_if_complete(storage, decoding)
            }
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => pager.prev_page(storage),
            // The shell's dwell heartbeat: the user has settled on this page —
            // let the next background slice persist it even while storage is
            // busy with the decode.
            Event::Tick => {
                if self.unsaved_turns > 0 {
                    self.save_due = true;
                }
                if let Some(retry) = &mut self.decode_retry {
                    retry.tick();
                }
                return Outcome::Stay(RenderRequest::None);
            }
            _ if back_pressed => return self.exit(storage),
            _ => return Outcome::Stay(RenderRequest::None),
        };
        // A page the user actually turned to is their choice: cancel any pending
        // auto-restore so the background decode doesn't later yank them off it, and
        // let the autosave (or exit) persist where they are.
        if turned {
            self.pending_resume = None;
            self.unsaved_turns = self.unsaved_turns.saturating_add(1);
            if self.unsaved_turns >= AUTOSAVE_TURNS {
                self.save_due = true;
            }
            let _ = self.sync_page_images(storage);
        }
        // A move at the first/last page changes nothing, so don't repaint. A
        // real turn swaps the whole page — a Navigate, so page turns are what
        // drive the ghost-clearing streak (the refresh-frequency cadence is
        // "every N page turns"), while cursor-style updates elsewhere stay quiet.
        Outcome::Stay(if turned {
            RenderRequest::Navigate
        } else {
            RenderRequest::None
        })
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        view::scene(self, ctx)
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: Some("Refresh"),
            left: Some("Prev"),
            right: Some("Next"),
        }
    }

    fn has_background_work(&self) -> bool {
        self.build.is_some()
            || self.map_build.is_some()
            || self.wants_prefetch()
            || self.owes_save()
            || self.decode_retry.as_ref().is_some_and(|r| r.due)
            || self.wants_image_backfill()
    }

    fn poll_machines(&mut self, cx: &mut core::task::Context<'_>) -> core::task::Poll<Background> {
        use core::task::Poll;
        // An unapplied outcome parks the machines until `run_background`
        // (which owns storage) consumes it — outcomes are never coalesced.
        if self.pending_step.is_some() || self.map_done {
            return Poll::Ready(Background {
                repaint: false,
                more: true,
            });
        }
        if let Some(builder) = &mut self.build {
            let (done_before, _) = builder.progress();
            return match builder.poll_step(cx) {
                Poll::Ready(result) => {
                    let (done_after, _) = builder.progress();
                    self.pending_step = Some((result, done_before, done_after));
                    Poll::Ready(Background {
                        repaint: false,
                        more: true,
                    })
                }
                Poll::Pending => Poll::Pending,
            };
        }
        if let Some(map) = &mut self.map_build {
            return match map.poll_step(cx) {
                Poll::Ready(done) => {
                    self.map_done = done;
                    Poll::Ready(Background {
                        repaint: false,
                        more: true,
                    })
                }
                Poll::Pending => Poll::Pending,
            };
        }
        Poll::Ready(Background::default())
    }

    fn run_background(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) -> Background {
        // Phase 0 — a *triggered* place-save (the turn cap, the dwell
        // heartbeat) jumps the queue: one small write, so a long decode can't
        // postpone the bookmark indefinitely. The idle-instant save instead
        // waits below until nothing else is pending.
        if self.save_due && self.owes_save() {
            self.save_place(storage);
            return Background {
                repaint: false,
                more: self.has_background_work(),
            };
        }

        // Phase ½ — the decode died on a storage error and its backoff has
        // elapsed: rebuild the decoder. `open_epub` resumes from the marker
        // and decodes nothing itself (#48), so a transient SD hiccup costs
        // only the wait, never the already-cached prefix.
        if self.decode_retry.as_ref().is_some_and(|r| r.due) {
            let repaint = self.resume_decode(storage, pool);
            return Background {
                repaint,
                more: self.has_background_work(),
            };
        }

        // Phase 1 — apply the decode machine's latest outcome (the machine
        // itself is advanced storage-free by [`poll_machines`]; this slice
        // owns the storage-touching reactions: landing the first page,
        // scheduling retries, progress repaints).
        if let Some((result, done_before, done_after)) = self.pending_step.take() {
            return self.apply_decode_step(result, done_before, done_after, storage);
        }
        if self.build.is_some() {
            // Machine mid-flight with nothing to apply yet.
            return Background {
                repaint: false,
                more: true,
            };
        }

        // Phase 2 — warm the neighbouring pages' images so the next turn costs
        // no storage walks. One slice per page change, ahead of the map build:
        // it improves the *current* session, the map only the next open.
        if self.wants_prefetch() {
            let repaint = self.prefetch_neighbor_images(storage, pool);
            return Background {
                repaint,
                more: self.map_build.is_some(),
            };
        }

        // Phase 3 — storage has gone idle (no decode, no map build, prefetch
        // satisfied): persist any unsaved turns right away, so on a fully
        // decoded book every turn is durable within a couple of slices.
        if self.owes_save() {
            self.save_place(storage);
            return Background {
                repaint: false,
                more: self.has_background_work(),
            };
        }

        // Phase 4 — build and persist the page-map. Invisible (no repaint): it only
        // accelerates the *next* open, so the live session is untouched.
        if self.map_build.is_some() {
            let done = core::mem::take(&mut self.map_done);
            if !done {
                return Background {
                    repaint: false,
                    more: true,
                };
            }
            {
                if let (Some(builder), Some(ctx)) = (&self.map_build, &self.map_ctx) {
                    if builder.is_complete() {
                        // Best-effort: a storage failure just leaves no map, so the
                        // next open falls back to the (correct, slower) plain resume.
                        self.have_map =
                            pagemap::save(&ctx.cache_dir, ctx.key(), builder.starts(), storage)
                                .is_ok();
                    }
                }
                self.map_build = None;
            }
            return Background {
                repaint: false,
                more: self.map_build.is_some(),
            };
        }

        // Phase 5 — the decode and map are done and the heap has recovered
        // (the pool freed): re-decode any image the fragmented decode dropped
        // on the visible page (a full-page cover whose buffers couldn't fit at
        // the trough; #53). One image per slice so a big cover never stalls
        // input for long.
        if self.wants_image_backfill() {
            let repaint = self.backfill_page_image(storage, pool);
            return Background {
                repaint,
                more: self.has_background_work(),
            };
        }

        Background::default()
    }
}

/// Where a book's page-map lives and the parameters it is valid for. Page
/// boundaries depend on the content, the wrap width, the page-height budget and
/// the reading font, so all four pin the cached map.
struct MapCtx {
    cache_dir: String,
    marker: String,
    content_width: u32,
    page_height: u32,
    font_size: ReadSize,
}

impl MapCtx {
    /// The validation key stamped into (and checked against) the map file.
    fn key(&self) -> MapKey {
        MapKey {
            content_width: self.content_width as u16,
            page_height: self.page_height as u16,
            font_size: self.font_size.index(),
        }
    }

    /// The reading body face the map's pagination must match the reader's.
    fn body_font(&self) -> Font {
        Font::Reading(self.font_size)
    }
}
