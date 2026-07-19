//! The reader: page through a book and render one screen at a time.
//!
//! This activity is a thin controller now. It resolves what to read (a `.txt`
//! directly, or an EPUB via its decoded block cache — see [`crate::book`]),
//! restores and persists the reading position, turns button input into
//! page moves, and draws the current page. All the layout work — streaming the
//! book, wrapping it, and tracking the resumable position and back-stack —
//! lives in the format-agnostic [`Pager`], which pages any [`Document`].
//!
//! [`Document`]: crate::doc::Document

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;

use ferris_hal::{Button, DeviceModel, InputEvent, Storage};

use crate::activity::{Activity, Background, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::book::pagemap::{self, MapBuilder, MapKey, PageMap};
use crate::book::{Builder, Prepared};
use crate::doc::paginate::{LineFragment, PageItem, Pager};
use crate::doc::structured::{self, SectionedDocument};
use crate::doc::text::TextDocument;
use crate::doc::{Document, InlineStyle, Position};
use crate::layout::{LineFrag, MainAlign, Segment, Widget};
use crate::progress::Progress;
use crate::render::RenderCtx;
use crate::settings::ImageTones;
use crate::typography::{Align, Font, ReadSize, Slant, Weight};
use crate::ui::{widgets, METRICS};

/// Height of the title strip (the centered book name plus the gap under it),
/// above the page content.
const TITLE_STRIP: u32 = 44;

/// Vertical gap under the title line before the page body.
const TITLE_GAP: u32 = 24;

/// Space reserved under the page for the end-of-book marker, so a full final
/// page plus the marker still clears the button sheet.
const END_ROOM: u32 = 28;

/// Byte budget for the visible page's decoded image pixels once the book is
/// fully decoded. A full-page chart at the X3's content width is ~118 KB of
/// packed 2bpp (480×~984), so this holds one full-page figure with headroom
/// for small inline ones; images past the budget draw as placeholder boxes
/// instead of exhausting the device's 256 KB heap.
const MAX_PAGE_IMAGE_BYTES: usize = 128 * 1024;

/// The tighter budget while the background decode is running — its inflate
/// windows, row buffers, and (since the batch-size bump) the warmed pool own
/// that headroom then. 16 KB: small and mid-size figures still show; larger
/// ones fill in when the decode finishes (the per-slice image sync repaints
/// them). At 32 KB the decode's tightest sections had no contiguous slack
/// left on device and burned their retries on transient allocations.
const MAX_PAGE_IMAGE_BYTES_DECODING: usize = 16 * 1024;

/// Gap between the page content and the button-sheet strip.
const BOTTOM_GAP: u32 = 8;

/// Unsaved page turns that force a place-save even while storage is busy
/// (the cold-decode session, where the idle-instant save never gets a slot).
/// The most reading a crash, dead battery, or reflash can lose mid-decode.
const AUTOSAVE_TURNS: u16 = 20;

/// Rebuild attempts after the background decode dies on a storage error
/// before giving up for the session. Paired with the exponential backoff
/// (1, 2, 4, 8, 16 dwell heartbeats ≈ 10s each), the card gets ~5 minutes
/// to recover. The budget resets whenever the decode makes forward progress,
/// so only a *persistent* stall at one spot exhausts it.
const DECODE_RETRIES: u8 = 5;

/// A book open at some page. Boxed by `activities` (it carries the pager's page
/// buffers) rather than widening every other, small `ActivityState` variant.
pub struct ReaderActivity {
    /// Absolute book path — the title and the saved reading place key off it
    /// (for an EPUB this is the `.epub` itself, not its block cache).
    path: String,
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
    /// [`MAX_PAGE_IMAGE_BYTES`] budget. On the device every cold image load
    /// costs two FAT path walks (~450 ms), which made turning onto an
    /// equation-dense page take a second — so images are loaded off-turn where
    /// possible ([`prefetch_neighbor_images`]) and kept when the page turns
    /// away. An image missing here (not decoded yet, load failed, over budget)
    /// draws as a placeholder box.
    ///
    /// [`prefetch_neighbor_images`]: Self::prefetch_neighbor_images
    page_images: alloc::vec::Vec<(u32, crate::render::GrayImage)>,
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
    pool: crate::book::InflatePool,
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
}

/// See [`ReaderActivity::decode_retry`].
struct DecodeRetry {
    /// Dwell heartbeats left before the next rebuild attempt.
    ticks_left: u8,
    /// Attempts made since the decode last moved forward.
    attempts: u8,
    /// `Builder::progress().0` when the error hit. A later error at a higher
    /// value is a *new* stall and restarts the attempt budget.
    stalled_at: usize,
    /// Backoff elapsed: the next background slice rebuilds the decoder.
    due: bool,
}

impl DecodeRetry {
    /// Out of attempts: stop rebuilding, show the stopped banner.
    fn exhausted(&self) -> bool {
        self.attempts >= DECODE_RETRIES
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
    pub fn open(
        path: String,
        model: DeviceModel,
        disable_cache: bool,
        font_size: ReadSize,
        image_tones: ImageTones,
        storage: &mut dyn Storage,
    ) -> Self {
        let mut title = display_name(&path).to_string();
        // The book reads in the Luxi serif face at the chosen size; headings
        // scale with it (see `Font::reading_heading`). UI chrome is unaffected.
        let body_font = Font::Reading(font_size);
        let (content_width, page_height) = geometry(model, body_font);
        // The saved place is loaded *before* the EPUB is opened: its section
        // (when section-encoded) steers the decoder to decode that section
        // first, so a deeply-read book restores without decoding the prefix.
        let mut saved_pos = Progress::load(storage).position_for(&path);
        let target = saved_pos.and_then(|pos| structured::split_section_position(pos.block));
        // Images are stored at most content-width wide, so the common case
        // blits 1:1 with no per-render resampling.
        let mut pool = crate::book::InflatePool::new();
        // Carve the pool's session-lifetime blocks (window, decode buffers,
        // record buffer) out of the still-whole heap before the open starts
        // fragmenting it — mid-session these sizes stop being available as
        // contiguous holes.
        crate::book::warm_pool(&mut pool);
        let (content, notice) = resolve_content(
            &path,
            disable_cache,
            content_width,
            target,
            storage,
            &mut pool,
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
                    Box::new(SectionedDocument::new(cache_dir, marker, storage))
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
                .and_then(|ctx| PageMap::load(&ctx.cache_dir, &ctx.marker, ctx.key(), storage));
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
            title,
            notice,
            pager,
            build,
            map_build: None,
            map_ctx,
            have_map,
            image_dir,
            marker: marker_path,
            page_images: alloc::vec::Vec::new(),
            prefetched_at: None,
            pending_resume,
            image_tones,
            unsaved_turns: 0,
            save_due: false,
            pool,
            content_width,
            last_decode_error: None,
            restore_bucket_shown: None,
            fail_stamp: (0, 0),
            decode_retry: None,
        };
        // If the book is already fully decoded and lacks a valid map, start the
        // background build now (nothing else will trigger it — the decode phase
        // that normally does is already finished).
        activity.ensure_map_build(storage);
        let _ = activity.sync_page_images(storage);
        activity
    }

    /// Start the background page-map build when it is both possible and needed:
    /// there is a cache directory (EPUB), decoding has finished, and no valid map
    /// is cached yet. A no-op otherwise, so it is safe to call on open and again
    /// when decoding completes.
    fn ensure_map_build(&mut self, storage: &mut dyn Storage) {
        if self.have_map || self.build.is_some() || self.map_build.is_some() {
            return;
        }
        let Some(ctx) = &self.map_ctx else {
            return; // a .txt or a notice: no cache directory to hold a map
        };
        self.map_build = MapBuilder::new(
            ctx.cache_dir.clone(),
            ctx.marker.clone(),
            ctx.content_width,
            ctx.page_height,
            ctx.body_font(),
            storage,
        );
    }

    /// While a restore is pending, try to land on the saved place now that more of
    /// the book has decoded. A [`Pager::seek`] to the place succeeds — and clears
    /// the pending place — once its content is reachable (a non-empty page);
    /// otherwise the reader is put back on the page it was showing. `O(1)`: one
    /// layout, no re-pagination. Returns whether the visible page changed.
    ///
    /// The preloaded pixels for image `id` on the visible page, if any.
    fn page_image(&self, id: u32) -> Option<&crate::render::GrayImage> {
        self.page_images
            .iter()
            .find(|(image_id, _)| *image_id == id)
            .map(|(_, image)| image)
    }

    /// Reload [`page_images`](Self::page_images) to match the visible page:
    /// serve the still-loaded ones (including prefetched neighbours — the fast
    /// path where a turn touches no storage), load the missing ones from the
    /// cache directory, and stop once the byte budget is spent (later images
    /// draw as placeholders rather than exhausting the heap). Off-page entries
    /// are *kept* while everything visible is present; they are dropped only
    /// to make room when a visible image actually needs loading. Called
    /// wherever the visible page changes — open, a page turn, a background
    /// repaint — and on every background slice, because a picture's pixels can
    /// finish decoding *after* its page is already showing (the record
    /// precedes the pixels). Returns whether a previously-missing image was
    /// loaded, so the caller can repaint the placeholder into the real
    /// picture.
    fn sync_page_images(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(dir) = &self.image_dir else {
            return false;
        };
        let Some(pager) = &self.pager else {
            return false;
        };
        let wanted = page_image_ids(pager);
        if wanted.iter().all(|&id| self.page_image(id).is_some()) {
            // Every visible image is loaded. Keep the warm spares only while
            // storage-idle — during a decode (or its retry) the inflate
            // windows own that heap, exactly as before the prefetch existed.
            if self.build.is_some() || self.decode_retry.is_some() {
                self.page_images.retain(|(id, _)| wanted.contains(id));
            }
            return false;
        }
        // A visible image needs a cold load: give it the whole budget by
        // evicting the off-page spares first (they are RAM-only — the coming
        // load pays the storage walk either way).
        self.page_images.retain(|(id, _)| wanted.contains(id));
        let cap = self.image_bytes_cap();
        let mut budget =
            cap.saturating_sub(self.page_images.iter().map(|(_, i)| i.byte_len()).sum());
        let mut gained = false;
        for id in wanted {
            if self.page_image(id).is_some() {
                continue;
            }
            let Some(mut image) = crate::book::image::load(dir, id, budget, storage) else {
                continue; // not decoded yet, unreadable, or over budget
            };
            apply_tones(self.image_tones, &mut image);
            budget = budget.saturating_sub(image.byte_len());
            if self.page_images.try_reserve(1).is_ok() {
                self.page_images.push((id, image));
                gained = true;
            }
        }
        gained
    }

    /// The shared byte cap for [`page_images`](Self::page_images) right now.
    /// A pending decode retry counts as decoding: the rebuilt builder needs
    /// its inflate window back, so the cache must not balloon to the idle cap
    /// in the gap between a death and its rebuild (that ballooning OOMed the
    /// rebuild itself).
    fn image_bytes_cap(&self) -> usize {
        if self.build.is_some() || self.decode_retry.is_some() {
            MAX_PAGE_IMAGE_BYTES_DECODING
        } else {
            MAX_PAGE_IMAGE_BYTES
        }
    }

    /// The background loop owes a prefetch pass: the book is fully decoded and
    /// the visible page's neighbours haven't been warmed since the last page
    /// change. (While decoding, the tight image budget belongs to the visible
    /// page and the heap to the inflate windows — no prefetch.)
    fn wants_prefetch(&self) -> bool {
        self.build.is_none()
            // While a decode is stalled on storage errors, don't multiply the
            // sick card's load with peek layouts (their read errors would also
            // mark the pager errored, bricking the visible page).
            && self.decode_retry.is_none()
            && self.image_dir.is_some()
            && self
                .pager
                .as_ref()
                .is_some_and(|p| !p.errored() && self.prefetched_at != Some(p.position()))
    }

    /// Warm the prev/next pages' images into [`page_images`](Self::page_images)
    /// so the coming page turn touches no storage — each cold image load is two
    /// FAT path walks (~450 ms on device), which is most of a slow turn. Runs
    /// as one background slice after every page change: peeks at both
    /// neighbouring pages, then loads whatever is missing within what the
    /// shared budget has left after the visible page.
    ///
    /// The peeks use paired page turns, never [`Pager::seek`] — a seek clears
    /// the Prev history, which would put the bounded history rebuild back
    /// inside the user's next Prev press (the exact latency this prefetch
    /// exists to remove). Forward: turn, then pop straight back (`O(1)` — the
    /// turn just pushed the stack entry the pop consumes). Backward: a real
    /// Prev — whose first run after an open absorbs the one-off history
    /// rebuild into this background slice, making the user's own first Prev a
    /// pop — then the pinned Next returns exactly to the visible page.
    fn prefetch_neighbor_images(&mut self, storage: &mut dyn Storage) -> bool {
        // Visible page first: any placeholder whose pixels have since become
        // loadable fills in here — the catch-all for every "background went
        // idle with an empty box on screen" path (two distinct ones were
        // found on device; this covers the class).
        let repaint = self.sync_page_images(storage);
        let Some(pager) = &mut self.pager else {
            return repaint;
        };
        // Mark up front: even a partial pass (budget exhausted, images not yet
        // decoded) shouldn't re-run until the page changes again.
        self.prefetched_at = Some(pager.position());
        let mut wanted = alloc::vec::Vec::new();
        if pager.next_page(storage) {
            wanted = page_image_ids(pager);
            pager.prev_page(storage);
        }
        if pager.prev_page(storage) {
            for id in page_image_ids(pager) {
                if !wanted.contains(&id) && wanted.try_reserve(1).is_ok() {
                    wanted.push(id);
                }
            }
            pager.next_page(storage);
        }
        let Some(dir) = &self.image_dir else {
            return repaint;
        };
        let cap = self.image_bytes_cap();
        let mut budget =
            cap.saturating_sub(self.page_images.iter().map(|(_, i)| i.byte_len()).sum());
        for id in wanted {
            if self.page_image(id).is_some() {
                continue;
            }
            let Some(mut image) = crate::book::image::load(dir, id, budget, storage) else {
                continue; // not decoded yet, unreadable, or doesn't fit
            };
            apply_tones(self.image_tones, &mut image);
            budget = budget.saturating_sub(image.byte_len());
            if self.page_images.try_reserve(1).is_ok() {
                self.page_images.push((id, image));
            }
        }
        repaint
    }

    /// Re-translate a pending **legacy flat** place against the decoded prefix.
    /// The rebuild decodes the same content with the same code, so section
    /// lengths reproduce exactly — the flat offset maps to its true section the
    /// moment the prefix grows past it. Called only when a section completed
    /// (the prefix is a handful of `len` calls, not free), and only while the
    /// pending place is still untranslated.
    fn retranslate_pending(&mut self, storage: &mut dyn Storage) {
        let Some(pos) = self.pending_resume else {
            return;
        };
        if structured::split_section_position(pos.block).is_some() {
            return; // already section-encoded
        }
        let (Some(dir), Some(marker)) = (self.image_dir.as_deref(), self.marker.as_deref()) else {
            return;
        };
        if let Some(block) = structured::translate_flat(dir, marker, pos.block, storage) {
            self.pending_resume = Some(Position {
                block,
                within: pos.within,
            });
        }
    }

    /// The sliced open can leave the reader on an empty page — a cold cache
    /// decodes its first content in background slices (#48). Once a slice
    /// reveals content, land on it: re-lay the current page, and if that still
    /// shows nothing while a restore is pending, park on the place's section
    /// start (the decoder brings that section in first) so the wait shows real
    /// text. A no-op whenever the visible page already has content; an empty
    /// leading section (an image-only cover) keeps the page empty until a later
    /// slice reveals real text, exactly like the old eager open. Returns
    /// whether content appeared.
    fn land_first_content(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(pager) = &mut self.pager else {
            return false;
        };
        if pager.item_count() > 0 {
            return false;
        }
        pager.refresh_tail(storage);
        if pager.item_count() == 0 {
            if let Some((section, _)) = self
                .pending_resume
                .and_then(|pos| structured::split_section_position(pos.block))
            {
                pager.seek(
                    storage,
                    Position {
                        block: structured::section_position(section, 0),
                        within: 0,
                    },
                );
            }
        }
        pager.item_count() > 0
    }

    /// [`Pager::seek`]: crate::doc::paginate::Pager::seek
    fn try_resume_pending(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(target) = self.pending_resume else {
            return false;
        };
        let Some(pager) = &mut self.pager else {
            return false;
        };
        let showing = pager.position();
        pager.seek(storage, target);
        if pager.item_count() > 0 {
            self.pending_resume = None; // reached the saved place
            return true;
        }
        // The saved offset may no longer sit on a record boundary — the cache
        // was re-decoded by different code since the place was saved (a
        // `CACHE_FORMAT` bump shifts every offset within the section). Once the
        // place's section is fully decoded that verdict is final: snap to the
        // nearest record boundary before it and land there, or — if even that
        // fails (the section decoded to nothing) — give the restore up and stay.
        let section_done = structured::split_section_position(target.block)
            .zip(self.image_dir.as_deref())
            .filter(|&((section, _), _)| self.build.as_ref().is_none_or(|b| b.is_decoded(section)));
        if let Some(((section, local), dir)) = section_done {
            self.pending_resume = None; // resolved either way below
            if let Some(block) = structured::snap_to_record(dir, section, local, storage) {
                pager.seek(storage, Position { block, within: 0 });
                if pager.item_count() > 0 {
                    return true;
                }
            }
        }
        pager.seek(storage, showing); // keep showing what we had
        false
    }

    /// Persist the current place unconditionally (the caller has decided a
    /// save is appropriate — see [`exit`](Self::exit) and
    /// [`save_place`](Self::save_place) for the gates).
    fn persist_place(&mut self, storage: &mut dyn Storage) {
        if let Some(pager) = &self.pager {
            let mut progress = Progress::load(storage);
            progress.set(&self.path, pager.position());
            let _ = progress.save(storage);
        }
        // Cleared even on the (unreachable) no-pager path, so `owes_save`
        // can never wedge the background loop on a save that cannot happen.
        self.unsaved_turns = 0;
        self.save_due = false;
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
        out
    }

    /// Record a decode death at `stalled_at` and arm the exponential backoff.
    /// A death at the same progress as the previous one continues its attempt
    /// budget (the stall persists); further progress means a fresh stall.
    fn schedule_decode_retry(&mut self, stalled_at: usize) {
        let attempts = match &self.decode_retry {
            Some(prior) if prior.stalled_at == stalled_at => prior.attempts,
            _ => 0,
        };
        self.decode_retry = Some(DecodeRetry {
            // 1, 2, 4, 8, 16 heartbeats (~10s each); exhausted() stops the
            // clock at the cap, so the shift never exceeds 4.
            ticks_left: 1 << attempts.min(4),
            attempts,
            stalled_at,
            due: false,
        });
    }

    /// Rebuild the decoder after a backed-off storage error. `open_epub`
    /// resumes from the on-card marker and decodes nothing itself, so the
    /// attempt costs an archive walk; a pending restore's place steers the
    /// rebuilt schedule exactly like the original open. A failed rebuild
    /// re-arms the backoff (or exhausts the budget and leaves the stopped
    /// banner showing). Returns whether the visible page changed (the retry
    /// banner cleared, a missing picture filled in).
    fn resume_decode(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(retry) = &mut self.decode_retry else {
            return false;
        };
        retry.due = false;
        retry.attempts += 1;
        let stalled_at = retry.stalled_at;
        if self.image_dir.is_none() {
            self.decode_retry = None; // not an EPUB: nothing to rebuild
            return false;
        }
        let target = self
            .pending_resume
            .and_then(|pos| structured::split_section_position(pos.block));
        // Give the rebuild its heap back: drop every cached image first (the
        // visible ones reload within the decoding cap over the next slices).
        self.page_images = alloc::vec::Vec::new();
        self.prefetched_at = None;
        match crate::book::open_epub(
            &self.path,
            storage,
            false,
            self.content_width,
            target,
            crate::book::RestoreWindow::default(),
            &mut self.pool,
        ) {
            Ok(prepared) => {
                // `None` build = the marker says the book is complete after
                // all. Otherwise keep the retry state: only real forward
                // progress (or completion) clears it, so a stall that
                // reproduces at the same spot keeps consuming the same
                // attempt budget.
                let finished = prepared.build.is_none();
                self.build = prepared.build;
                if finished {
                    self.decode_retry = None;
                    self.ensure_map_build(storage);
                    // No further build slices will run, so any picture the
                    // dead build left as a placeholder must fill in *now* —
                    // this was the frozen-placeholder bug: the book was
                    // complete on card, the page showed an empty box until a
                    // manual turn forced a reload.
                    let _ = self.sync_page_images(storage);
                }
                // Repaint unconditionally: the "Storage hiccup" banner was
                // painted at the death, and the panel holds it forever unless
                // this success repaints (there may be no further natural
                // repaint mid-book — the frozen-banner bug).
                true
            }
            Err(_) => {
                self.schedule_decode_retry(stalled_at);
                false
            }
        }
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
                    if !retry.due && !retry.exhausted() {
                        retry.ticks_left = retry.ticks_left.saturating_sub(1);
                        retry.due = retry.ticks_left == 0;
                    }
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
        // Title strip: the book name, centered, small print, truncated so an
        // overlong OPF title (subtitle and all) never overruns the margins.
        let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
        let mut children = vec![
            widgets::title_line(&self.title, content_w),
            Widget::Spacer { height: TITLE_GAP },
        ];

        if let Some(message) = self.notice {
            children.push(widgets::note(message));
            return body(children);
        }
        let Some(pager) = self.pager.as_ref() else {
            // `notice.is_none()` implies a pager; fall back to a notice rather
            // than panic if that invariant is ever broken.
            children.push(widgets::note("Can't read book"));
            return body(children);
        };
        if pager.errored() {
            children.push(widgets::note("Can't read book"));
            return body(children);
        }

        for i in 0..pager.item_count() {
            match pager.item(i) {
                Some(PageItem::Line { text: "", font }) => {
                    // A blank spacer between paragraphs keeps its line height.
                    children.push(Widget::Spacer {
                        height: font.line_advance(),
                    });
                }
                Some(PageItem::Line { text, font }) => {
                    children.push(reading_line(pager, i, text, font, |id| self.page_image(id)));
                }
                Some(PageItem::Image(image)) => children.push(Widget::Image {
                    id: image.id,
                    w: image.width as u32,
                    h: image.height as u32,
                    data: self.page_image(image.id),
                }),
                Some(PageItem::Rule) => children.push(Widget::Rule { weight: 2 }),
                None => {}
            }
        }

        // A working state gets the loud progress banner — a black pill over the
        // page bottom, impossible to read past (its predecessor was a Small
        // centered line that blended into the body text). While decoding toward
        // a saved place the reader hasn't reached (the page shown is the start,
        // not where they were) it says so — even mid-book, not just at the
        // frontier. The true end of the book keeps the quiet flow marker: that
        // one *should* be subtle.
        match &self.build {
            Some(build) => {
                let (done, total) = build.progress();
                let pct = (done * 100).checked_div(total).unwrap_or(0);
                let message = if self.pending_resume.is_some() {
                    // Byte progress of the one section being awaited: the
                    // section-count percentage stays 0 for the restore's whole
                    // life (the target section decodes first, alone), which
                    // read as frozen.
                    let (consumed, size) = build.section_progress();
                    let pct = (consumed * 100).checked_div(size).unwrap_or(0);
                    // ASCII hyphen: an em dash has no glyph in the UI faces.
                    Some(alloc::format!("Restoring your place - {pct}%"))
                } else if pager.at_end() {
                    Some(alloc::format!("Decoding {pct}%"))
                } else {
                    None
                };
                if let Some(message) = message {
                    children.push(widgets::progress_banner(message, ctx.dimensions));
                }
            }
            // The decode died on a storage error: say so instead of silently
            // dropping the "Decoding N%" banner (the failure mode where a
            // reader sat overnight at 32% with no sign anything was wrong).
            None if self.decode_retry.is_some() => {
                // Honest about the *reason*, not just the state: the reader
                // knows what killed the decode (out of memory vs a storage
                // error), and a banner that hides it reads as a shrug.
                let reason = match self.last_decode_error {
                    Some("out-of-memory") => "out of memory",
                    Some("storage") => "storage error",
                    _ => "decode error",
                };
                let message = if self
                    .decode_retry
                    .as_ref()
                    .is_some_and(DecodeRetry::exhausted)
                {
                    alloc::format!("Decoding stopped ({reason}) - reopen to retry")
                } else {
                    alloc::format!("Decode hit {reason} - retrying")
                };
                children.push(widgets::progress_banner(message, ctx.dimensions));
            }
            None if pager.at_end() => {
                children.push(Widget::Spacer { height: 8 });
                children.push(widgets::text(
                    Cow::Borrowed("· End ·"),
                    Font::Small,
                    Align::Center,
                ));
            }
            None => {}
        }
        body(children)
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: None,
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
    }

    fn run_background(&mut self, storage: &mut dyn Storage) -> Background {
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
            let repaint = self.resume_decode(storage);
            return Background {
                repaint,
                more: self.has_background_work(),
            };
        }

        // Phase 1 — decode the EPUB into its block cache. When it finishes, start
        // the page-map build (nothing else triggers it once decoding is done).
        if let Some(builder) = &mut self.build {
            let (done_before, _) = builder.progress();
            let step = match builder.step(storage, &mut self.pool) {
                Ok(step) => step,
                Err(error) => {
                    // Decode failed mid-book (a storage error, out of heap):
                    // keep the already-cached prefix readable — landing an
                    // open still waiting on first content — and schedule a
                    // backed-off rebuild instead of dying silently.
                    self.last_decode_error = Some(epub_error_name(&error));
                    self.fail_stamp = (
                        crate::book::last_big_alloc_site(),
                        crate::book::last_big_alloc_size(),
                    );
                    self.build = None;
                    // Re-arm the idle pass (visible-image sync + prefetch):
                    // however this death resolves, the next quiet slice must
                    // reload anything loadable rather than idle on a box.
                    self.prefetched_at = None;
                    self.schedule_decode_retry(done_before);
                    let _ = self.land_first_content(storage);
                    // Repaint unconditionally: the "Decoding N%" banner just
                    // became the retry (or stopped) banner.
                    return Background {
                        repaint: true,
                        more: false,
                    };
                }
            };
            let (done_after, _) = builder.progress();
            if done_after != done_before {
                // Forward progress: the stall (if any) is over — a future
                // error starts a fresh backoff budget.
                self.decode_retry = None;
            }
            // Decode *silently*: the frontier grows in the cache, but the page is
            // not repainted as it fills, so it never visibly streams in on the
            // e-ink panel (and rapid repaints can't hold up input). New content is
            // picked up on the next page turn instead.
            let mut repaint = false;
            // A pending legacy flat place becomes translatable as the prefix
            // grows — re-try on each completed section, before the resume
            // attempt below can use the result.
            if done_after != done_before {
                self.retranslate_pending(storage);
            }
            // Restore-across-a-decode: the moment the saved place's content is
            // reachable, slide onto it. Only attempted when new content actually
            // appeared, and it re-lays a single page (see `try_resume_pending`).
            if step.revealed || step.finished {
                repaint |= self.try_resume_pending(storage);
                // A cold open parks on an empty page until its first content
                // decodes (#48) — land on it now. After the exact-place attempt
                // above, so a restore that just landed is never overridden.
                repaint |= self.land_first_content(storage);
            }
            // The screen may be wearing a progress marker ("Restoring your
            // place — N%" while parked, "Decoding N%" at the decoded edge). A
            // completed section moved that percent — repaint so the progress
            // reads as alive, not frozen. (Checked after the resume attempt: a
            // restore that just landed cleared the marker and already repaints.)
            if done_after != done_before && !step.finished {
                repaint |= self.pending_resume.is_some()
                    || self.pager.as_ref().is_some_and(|p| p.at_end());
            }
            // Within the awaited section, the restore banner's percentage is
            // byte-granular — repaint when its displayed 5% bucket moves, so
            // the number visibly climbs instead of sitting at its first value
            // for the section's whole decode.
            if self.pending_resume.is_some() && !step.finished {
                if let Some(build) = &self.build {
                    let (consumed, size) = build.section_progress();
                    let bucket = (consumed.saturating_mul(20)).checked_div(size).unwrap_or(0) as u8;
                    if self.restore_bucket_shown != Some(bucket) {
                        self.restore_bucket_shown = Some(bucket);
                        repaint = true;
                    }
                }
            }
            if step.finished {
                self.build = None;
                self.prefetched_at = None; // re-arm the idle sync + prefetch
                                           // Decode is complete: the restore is resolved either way (it
                                           // landed on the place above, or the place is gone). If nothing was
                                           // pending, refresh the last page once so it fills out and the
                                           // "· Decoding… ·" marker flips to "· End ·".
                let refresh_tail = self.pending_resume.is_none();
                self.pending_resume = None;
                if refresh_tail {
                    if let Some(pager) = &mut self.pager {
                        if pager.at_end() {
                            pager.refresh_tail(storage);
                            repaint = true;
                        }
                    }
                }
                self.ensure_map_build(storage);
            }
            // Keep the visible page's pictures current every slice: a page can
            // show before its images finish decoding (the placeholder box), and
            // the moment the pixels land the page deserves a repaint.
            repaint |= self.sync_page_images(storage);
            return Background {
                repaint,
                more: self.build.is_some() || self.map_build.is_some(),
            };
        }

        // Phase 2 — warm the neighbouring pages' images so the next turn costs
        // no storage walks. One slice per page change, ahead of the map build:
        // it improves the *current* session, the map only the next open.
        if self.wants_prefetch() {
            let repaint = self.prefetch_neighbor_images(storage);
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
            let done = self
                .map_build
                .as_mut()
                .is_none_or(|b| b.step(storage, &mut self.pool));
            if done {
                if let (Some(builder), Some(ctx)) = (&self.map_build, &self.map_ctx) {
                    if builder.is_complete() {
                        // Best-effort: a storage failure just leaves no map, so the
                        // next open falls back to the (correct, slower) plain resume.
                        let _ = pagemap::save(
                            &ctx.cache_dir,
                            &ctx.marker,
                            ctx.key(),
                            builder.starts(),
                            storage,
                        );
                        self.have_map = true;
                    }
                }
                self.map_build = None;
            }
            return Background {
                repaint: false,
                more: self.map_build.is_some(),
            };
        }

        Background::default()
    }
}

/// Tallest image the "B&W small" tones mode collapses: inline equation strips
/// and symbols run ~12–30 px at the stored size, so this catches them all
/// with headroom while every real figure stays comfortably above it.
const SMALL_IMAGE_BW_MAX_HEIGHT: u16 = 64;

/// Apply the image-tones setting to a freshly loaded image, so the page
/// presents in one refresh (see [`ImageTones`]). Small (equation-sized)
/// images *darken* — their grays are stroke antialiasing, and thresholding
/// erases the light half of every stroke (unreadable on device) — while
/// large figures under "B&W" *threshold*, keeping dithered midtones as
/// black/white texture.
fn apply_tones(tones: ImageTones, image: &mut crate::render::GrayImage) {
    let small = image.height() <= SMALL_IMAGE_BW_MAX_HEIGHT;
    match tones {
        ImageTones::Gray => {}
        ImageTones::BwAll if small => image.darken_to_bw(),
        ImageTones::BwAll => image.collapse_to_bw(),
        ImageTones::BwSmall if small => image.darken_to_bw(),
        ImageTones::BwSmall => {}
    }
}

/// The `status` dump's name for a decode error (no_std: no Debug-to-heap).
/// Storage failures funnel through `Zip(Storage(_))` — named apart, because
/// "the card errored" and "the archive is broken" lead to opposite diagnoses.
fn epub_error_name(error: &crate::book::EpubError) -> &'static str {
    use crate::book::ZipError;
    match error {
        crate::book::EpubError::Zip(ZipError::Storage(_)) => "storage",
        crate::book::EpubError::Zip(_) => "zip",
        crate::book::EpubError::Malformed => "malformed",
        crate::book::EpubError::OutOfMemory => "out-of-memory",
    }
}

/// Every image id the pager's current page shows — block-level figures and
/// inline images alike, deduplicated, in page order.
fn page_image_ids(pager: &Pager) -> alloc::vec::Vec<u32> {
    let mut wanted: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    let want = |id: u32, wanted: &mut alloc::vec::Vec<u32>| {
        if !wanted.contains(&id) && wanted.try_reserve(1).is_ok() {
            wanted.push(id);
        }
    };
    for i in 0..pager.item_count() {
        match pager.item(i) {
            // A block-level figure or own-row image.
            Some(PageItem::Image(image)) => want(image.id, &mut wanted),
            // Inline images flowing within a line need preloading too.
            Some(PageItem::Line { .. }) => {
                for frag in pager.line_fragments(i) {
                    if let LineFragment::Image(image) = frag {
                        want(image.id, &mut wanted);
                    }
                }
            }
            _ => {}
        }
    }
    wanted
}

/// Build the widget for one display line, borrowing the pager's page buffer.
/// A wholly-plain line (the common case) stays a single [`Widget::Text`] with no
/// per-segment allocation; a line carrying inline emphasis or an inline image
/// becomes a [`Widget::Line`] of styled segments and pictures. `image_data`
/// resolves each inline image's preloaded pixels (a placeholder box otherwise).
fn reading_line<'a>(
    pager: &'a Pager,
    index: usize,
    text: &'a str,
    font: Font,
    image_data: impl Fn(u32) -> Option<&'a crate::render::GrayImage>,
) -> Widget<'a> {
    let fragments = pager.line_fragments(index);
    // Fast path: a plain line with no inline images renders as one Text widget.
    let plain_text_only = fragments
        .iter()
        .all(|f| matches!(f, LineFragment::Text(s) if s.style == InlineStyle::PLAIN));
    if plain_text_only {
        return widgets::text(Cow::Borrowed(text), font, Align::Left);
    }
    let fragments = fragments
        .iter()
        .map(|frag| match frag {
            LineFragment::Text(span) => LineFrag::Text(Segment {
                text: Cow::Borrowed(span.text),
                weight: emphasis_weight(span.style),
                slant: emphasis_slant(span.style),
            }),
            LineFragment::Image(image) => LineFrag::Image {
                id: image.id,
                w: image.width as u32,
                h: image.height as u32,
                data: image_data(image.id),
            },
        })
        .collect();
    Widget::Line { font, fragments }
}

/// Map an inline style to the draw weight: bold emphasis draws bold, everything
/// else (italic, code, plain) keeps its weight regular — italic is a separate
/// axis now ([`emphasis_slant`]), so bold and italic no longer collapse.
fn emphasis_weight(style: InlineStyle) -> Weight {
    if style.has(InlineStyle::BOLD) {
        Weight::Bold
    } else {
        Weight::Regular
    }
}

/// Map an inline style to the draw slant: italic emphasis draws italic (the
/// reading face has a true italic), on any role that has one; the UI roles
/// ignore it. `code` and plain text stay upright.
fn emphasis_slant(style: InlineStyle) -> Slant {
    if style.has(InlineStyle::ITALIC) {
        Slant::Italic
    } else {
        Slant::Regular
    }
}

/// The reader body frame: `children` stacked from the top, inset by the side
/// margins. The app lays this into the area above the button sheet.
fn body(children: alloc::vec::Vec<Widget<'_>>) -> Widget<'_> {
    widgets::margin(Widget::Column {
        spacing: 0,
        main_align: MainAlign::Start,
        children,
    })
}

/// Wrap width and page-height budget for a device, in portrait. The panel is
/// natively landscape, so the logical (portrait) width is its native height. The
/// budget leaves room for the title strip, the bottom gap, and the end marker so
/// content never collides with the button sheet. `body_font` is the reading face
/// the page is measured against, so the budget floor tracks the chosen size.
fn geometry(model: DeviceModel, body_font: Font) -> (u32, u32) {
    let g = model.geometry();
    let screen_w = g.height; // portrait width
    let screen_h = g.width; // portrait height
    let content_width = screen_w - 2 * METRICS.margin as u32;
    // The app insets the body by content_top and the sheet; the title strip,
    // bottom gap and end-marker room live inside what's left.
    let reserved = METRICS.content_top + METRICS.sheet_height + TITLE_STRIP + BOTTOM_GAP + END_ROOM;
    let page_height = screen_h
        .saturating_sub(reserved)
        .max(body_font.line_advance());
    (content_width, page_height)
}

/// Book title for the strip: file name without directory or extension.
fn display_name(path: &str) -> &str {
    let name = path.rsplit_once('/').map(|(_, n)| n).unwrap_or(path);
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

/// A recognised book format, by file extension.
enum Format {
    /// Plain text (`.txt` and anything unrecognised): read directly.
    Text,
    /// Markdown: still awaits a real styling pass, so it shows a notice.
    Markdown,
    /// EPUB: decoded to a structured block cache, then paged from it.
    Epub,
}

fn format_of(path: &str) -> Format {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some(ext) if ext.eq_ignore_ascii_case("epub") => Format::Epub,
        Some(ext) if ext.eq_ignore_ascii_case("md") => Format::Markdown,
        _ => Format::Text,
    }
}

/// A book's readable content: a plain-text file to page directly, or a prepared
/// EPUB (its section-cache paths plus the resumable background build). The EPUB
/// variant is boxed — it carries the sizeable [`Builder`] — so the enum stays
/// small (it is a transient, moved straight into [`ReaderActivity::open`]).
enum Content {
    Text(String),
    Epub(Box<Prepared>),
}

/// Decide where a book's readable content lives and whether it can be rendered.
/// Returns the content to page through (`None` when it can't be shown) and, in
/// that case, a notice to display instead. An EPUB has its first section decoded
/// here (or every section re-decoded when `disable_cache` is set); a decode
/// failure degrades to a notice rather than an error screen, and saves no
/// reading position.
fn resolve_content(
    path: &str,
    disable_cache: bool,
    image_width: u32,
    target: Option<(usize, u64)>,
    storage: &mut dyn Storage,
    pool: &mut crate::book::InflatePool,
) -> (Option<Content>, Option<&'static str>) {
    match format_of(path) {
        Format::Text => (Some(Content::Text(path.to_string())), None),
        Format::Markdown => (None, Some("Markdown support coming soon")),
        Format::Epub => {
            match crate::book::open_epub(
                path,
                storage,
                disable_cache,
                image_width,
                target,
                crate::book::RestoreWindow::default(),
                pool,
            ) {
                Ok(prepared) => (Some(Content::Epub(Box::new(prepared))), None),
                // A decode that ran out of heap gets its own message; everything
                // else (bad zip, malformed EPUB) is one generic notice.
                Err(crate::book::EpubError::OutOfMemory) => (None, Some("Book too large to open")),
                Err(_) => (None, Some("Can't open this EPUB")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_gives_a_sane_page_on_both_devices() {
        let body_font = Font::Reading(ReadSize::default());
        for model in [DeviceModel::X3, DeviceModel::X4] {
            let (width, page_height) = geometry(model, body_font);
            assert!(width > 200, "content width too small: {width}");
            // The budget must hold a screenful of body lines, but not the whole
            // panel (the sheet, title strip and margins are reserved).
            let rows = page_height / body_font.line_advance();
            assert!((10..40).contains(&rows), "unexpected rows-per-page: {rows}");
            assert!(
                page_height < model.geometry().width,
                "budget leaves no chrome room"
            );
        }
    }

    #[test]
    fn display_name_strips_directory_and_extension() {
        assert_eq!(
            display_name("/Books/The Silent Meadow.txt"),
            "The Silent Meadow"
        );
        assert_eq!(display_name("/notes"), "notes");
        assert_eq!(display_name("plain.md"), "plain");
    }

    #[test]
    fn emphasis_weight_is_bold_only_for_bold_spans() {
        // Weight and slant are separate axes now: only bold emphasis draws bold.
        assert_eq!(emphasis_weight(InlineStyle::BOLD), Weight::Bold);
        assert_eq!(
            emphasis_weight(InlineStyle::BOLD.with(InlineStyle::ITALIC)),
            Weight::Bold
        );
        assert_eq!(emphasis_weight(InlineStyle::ITALIC), Weight::Regular);
        assert_eq!(emphasis_weight(InlineStyle::CODE), Weight::Regular);
        assert_eq!(emphasis_weight(InlineStyle::PLAIN), Weight::Regular);
    }

    #[test]
    fn emphasis_slant_is_italic_only_for_italic_spans() {
        // The reading face has a true italic, so italic emphasis draws italic —
        // combined with bold for a bold-italic span.
        assert_eq!(emphasis_slant(InlineStyle::ITALIC), Slant::Italic);
        assert_eq!(
            emphasis_slant(InlineStyle::BOLD.with(InlineStyle::ITALIC)),
            Slant::Italic
        );
        assert_eq!(emphasis_slant(InlineStyle::BOLD), Slant::Regular);
        assert_eq!(emphasis_slant(InlineStyle::CODE), Slant::Regular);
        assert_eq!(emphasis_slant(InlineStyle::PLAIN), Slant::Regular);
    }

    #[test]
    fn format_is_detected_by_extension() {
        assert!(matches!(format_of("/a.txt"), Format::Text));
        assert!(matches!(format_of("/README"), Format::Text)); // no extension
        assert!(matches!(format_of("/book.epub"), Format::Epub));
        assert!(matches!(format_of("/book.EPUB"), Format::Epub)); // case-insensitive
        assert!(matches!(format_of("/notes.md"), Format::Markdown));
        assert!(matches!(format_of("/notes.MD"), Format::Markdown));
    }
}
