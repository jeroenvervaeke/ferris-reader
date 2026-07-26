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
use core::fmt::Write as _;

use ferris_hal::{Button, DeviceModel, InputEvent, Storage};

use crate::activity::{Activity, Background, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::book::pagemap::{self, MapBuilder, MapKey, PageMap};
use crate::book::{Builder, CachePolicy, InflatePool, OpenOptions, Prepared, Toc};
use crate::doc::paginate::Pager;
use crate::doc::structured::{self, SectionedDocument};
use crate::doc::text::TextDocument;
use crate::doc::{Document, Position};
use crate::layout::Widget;
use crate::progress::Progress;
use crate::render::RenderCtx;
use crate::settings::ImageTones;
use crate::typography::{text_width, Font, ReadSize, Weight};

use content::{display_name, resolve_content, Content};
use decode::DecodeRetry;
use view::geometry;

/// Unsaved page turns that force a place-save even while storage is busy
/// (the cold-decode session, where the idle-instant save never gets a slot).
/// The most reading a crash, dead battery, or reflash can lose mid-decode.
const AUTOSAVE_TURNS: u16 = 20;

enum ReaderOverlay {
    Closed,
    Menu {
        selected: usize,
        message: Option<&'static str>,
    },
    Contents {
        branch: Option<usize>,
        selected: usize,
        current: usize,
        status: heapless::String<24>,
        breadcrumb: heapless::String<96>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TocWork {
    None,
    Load,
    Resume,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TocPaused {
    None,
    Decode,
    Map,
}

fn contents_status(selected: usize, total: usize, truncated: bool) -> heapless::String<24> {
    let mut status = heapless::String::new();
    let pages = total.div_ceil(view::CONTENTS_ROWS).max(1);
    let _ = write!(
        status,
        "Contents - Page {}/{}{}",
        selected / view::CONTENTS_ROWS + 1,
        pages,
        if truncated { "+" } else { "" }
    );
    status
}

fn toc_parent(toc: &Toc, index: usize) -> Option<usize> {
    let depth = toc.entries().get(index)?.depth();
    toc.entries()
        .get(..index)?
        .iter()
        .rposition(|entry| entry.depth() < depth)
}

fn toc_has_children(toc: &Toc, index: usize) -> bool {
    toc.entries()
        .get(index + 1)
        .zip(toc.entries().get(index))
        .is_some_and(|(next, entry)| next.depth() > entry.depth())
}

fn toc_branch_spec(toc: &Toc, branch: Option<usize>) -> (usize, usize, u8, usize) {
    let entries = toc.entries();
    match branch {
        Some(index) => {
            let Some(parent) = entries.get(index) else {
                return (0, 0, 0, 0);
            };
            let end = entries
                .iter()
                .enumerate()
                .skip(index + 1)
                .find_map(|(index, entry)| (entry.depth() <= parent.depth()).then_some(index))
                .unwrap_or(entries.len());
            (index + 1, end, parent.depth().saturating_add(1), 2)
        }
        None => (
            0,
            entries.len(),
            entries.iter().map(|entry| entry.depth()).min().unwrap_or(0),
            0,
        ),
    }
}

fn toc_branch_len(toc: &Toc, branch: Option<usize>) -> usize {
    let (start, end, depth, own_row) = toc_branch_spec(toc, branch);
    own_row
        + toc
            .entries()
            .get(start..end)
            .unwrap_or(&[])
            .iter()
            .filter(|entry| entry.depth() == depth)
            .count()
}

fn toc_branch_entry(toc: &Toc, branch: Option<usize>, row: usize) -> Option<usize> {
    if branch.is_some() && row < 2 {
        return branch;
    }
    let (start, end, depth, own_row) = toc_branch_spec(toc, branch);
    toc.entries()
        .get(start..end)?
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.depth() == depth)
        .nth(row.checked_sub(own_row)?)
        .map(|(offset, _)| start + offset)
}

fn toc_branch_row(toc: &Toc, branch: Option<usize>, index: usize) -> Option<usize> {
    if branch == Some(index) {
        return Some(1);
    }
    let (start, end, depth, own_row) = toc_branch_spec(toc, branch);
    toc.entries()
        .get(start..end)?
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.depth() == depth)
        .position(|(offset, _)| start + offset == index)
        .map(|row| row + own_row)
}

fn selected_for_branch(toc: &Toc, branch: Option<usize>, current: usize) -> usize {
    if branch == Some(current) {
        return 1;
    }
    let mut child = current;
    loop {
        let parent = toc_parent(toc, child);
        if parent == branch {
            return toc_branch_row(toc, branch, child).unwrap_or(0);
        }
        let Some(parent) = parent else {
            return 0;
        };
        child = parent;
    }
}

fn breadcrumb_candidate(
    toc: &Toc,
    branch: usize,
    with_parent: bool,
    max_width: u32,
) -> Option<heapless::String<96>> {
    let mut text = heapless::String::new();
    let parent = toc_parent(toc, branch);
    if with_parent {
        let parent = parent?;
        text.push_str("... > ").ok()?;
        text.push_str(toc.entries().get(parent)?.label()).ok()?;
        text.push_str(" > ").ok()?;
    } else {
        text.push_str(if parent.is_some() {
            "... > "
        } else {
            "Book > "
        })
        .ok()?;
    }
    text.push_str(toc.entries().get(branch)?.label()).ok()?;
    (text_width(Font::Small, Weight::Regular, text.as_str()) <= max_width).then_some(text)
}

fn contents_breadcrumb(toc: &Toc, branch: Option<usize>, max_width: u32) -> heapless::String<96> {
    let Some(branch) = branch else {
        return heapless::String::try_from("Book").unwrap_or_default();
    };
    if let Some(text) = breadcrumb_candidate(toc, branch, true, max_width)
        .or_else(|| breadcrumb_candidate(toc, branch, false, max_width))
    {
        return text;
    }

    let mut text = heapless::String::new();
    let _ = text.push_str(if toc_parent(toc, branch).is_some() {
        "... > "
    } else {
        "Book > "
    });
    let Some(label) = toc.entries().get(branch).map(|entry| entry.label()) else {
        return text;
    };
    let suffix_width = text_width(Font::Small, Weight::Regular, "...");
    let mut truncated = false;
    for character in label.chars() {
        let old_len = text.len();
        if text.push(character).is_err()
            || text_width(Font::Small, Weight::Regular, text.as_str()) + suffix_width > max_width
        {
            text.truncate(old_len);
            truncated = true;
            break;
        }
    }
    if truncated {
        let _ = text.push_str("...");
    }
    text
}

fn contents_overlay(
    toc: &Toc,
    current: usize,
    branch: Option<usize>,
    focus: Option<usize>,
    content_width: u32,
) -> ReaderOverlay {
    let total = toc_branch_len(toc, branch);
    let selected = focus
        .and_then(|index| toc_branch_row(toc, branch, index))
        .unwrap_or_else(|| selected_for_branch(toc, branch, current))
        .min(total.saturating_sub(1));
    ReaderOverlay::Contents {
        branch,
        selected,
        current,
        status: contents_status(selected, total, toc.truncated()),
        breadcrumb: contents_breadcrumb(toc, branch, content_width),
    }
}

fn position_at_or_before(candidate: Position, current: Position) -> bool {
    match (
        structured::split_section_position(candidate.block),
        structured::split_section_position(current.block),
    ) {
        (Some((candidate_section, candidate_local)), Some((current_section, current_local))) => {
            (candidate_section, candidate_local, candidate.within)
                <= (current_section, current_local, current.within)
        }
        _ => (candidate.block, candidate.within) <= (current.block, current.within),
    }
}

fn current_toc_entry(toc: &Toc, position: Position) -> usize {
    let mut current = 0;
    let mut best = None;
    for (index, entry) in toc.entries().iter().enumerate() {
        let target = entry.target();
        if position_at_or_before(target, position)
            && best.is_none_or(|best| target != best && position_at_or_before(best, target))
        {
            current = index;
            best = Some(target);
        }
    }
    current
}

fn resolve_toc_targets(toc: &mut Toc, pager: &mut Pager, storage: &mut dyn Storage) {
    for index in 0..toc.entries().len() {
        let Some(section) = toc.entries().get(index).map(|entry| entry.section()) else {
            continue;
        };
        if toc
            .entries()
            .get(..index)
            .unwrap_or(&[])
            .iter()
            .any(|entry| entry.section() == section)
            || !toc
                .entries()
                .iter()
                .any(|entry| entry.section() == section && entry.anchor_record().is_some())
        {
            continue;
        }
        let entries = toc.entries_mut();
        pager.visit_section_records(section, storage, |ordinal, target| {
            for entry in entries.iter_mut().filter(|entry| {
                entry.section() == section && entry.anchor_record() == Some(ordinal)
            }) {
                entry.set_target(target);
            }
        });
    }
}

/// A book open at some page. Boxed by `activities` (it carries the pager's page
/// buffers) rather than widening every other, small `ActivityState` variant.
pub struct ReaderActivity {
    /// Absolute book path — the title and the saved reading place key off it
    /// (for an EPUB this is the `.epub` itself, not its block cache).
    path: String,
    /// Session-owned progress database. `None` when loading was unavailable,
    /// making it impossible to persist a fallback over saved bookmarks.
    progress: Option<Progress>,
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
    /// Decode percentages frozen for one split presentation. The decode
    /// machine may advance while the panel is BUSY, but every grayscale pass
    /// must rebuild the exact same scene as the already-pushed BW base.
    present_progress: Option<(u8, u8)>,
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
    /// Reader-local menu state. The TOC is parsed only when Contents is
    /// selected, never during book open. It is retained unless a paused decode
    /// needs the memory back when the sheet closes.
    overlay: ReaderOverlay,
    toc: Option<Toc>,
    /// Contents may interrupt background caching so the visible UI gets the
    /// heap first.
    toc_work: TocWork,
    /// Background work stopped for Contents and restarted after it closes.
    toc_paused: TocPaused,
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
    /// The last save failed; wait for another heartbeat or user action before
    /// retrying so an unavailable card cannot spin the background loop.
    save_retry_wait: bool,
    /// The session-lifetime DEFLATE window pool, loaned into every build and
    /// map slice (see `book::coro`): owning it here — outside the build — is
    /// what keeps the ~43 KB window alive across build deaths, so a retry
    /// never has to re-carve it from a first-fit-shattered heap (the exact
    /// OutOfMemory that exhausted five straight retry attempts on device).
    env: alloc::boxed::Box<dyn crate::book::EnvFactory>,
    /// Preserve the open's cache policy across decoder rebuilds. A forced
    /// debug decode must keep writing forced markers after Contents pauses it.
    disable_cache: bool,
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
        let mut progress = Progress::load(storage).ok();
        if let Some(progress) = &mut progress {
            progress.prepare_for(&path);
        }
        let fast_target = resume_override.is_some()
            || progress
                .as_ref()
                .and_then(|progress| progress.current_cache_position_for(&path))
                .is_some();
        let mut saved_pos = resume_override.or_else(|| {
            progress
                .as_ref()
                .and_then(|progress| progress.position_for(&path))
        });
        let target = saved_pos.and_then(|pos| structured::split_section_position(pos.block));
        // Images are stored at most content-width wide, so the common case
        // blits 1:1 with no per-render resampling.
        let (content, notice) = resolve_content(
            &path,
            OpenOptions {
                cache: if disable_cache {
                    CachePolicy::Rebuild
                } else {
                    CachePolicy::Reuse
                },
                image_width: content_width,
                target,
                fast_target,
                index_images: true,
                restore_window: crate::book::RestoreWindow::default(),
            },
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
                                        image_dir.as_deref()?,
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
            present_progress: None,
            map_build: None,
            map_ctx,
            have_map,
            image_dir,
            marker: marker_path,
            overlay: ReaderOverlay::Closed,
            toc: None,
            toc_work: TocWork::None,
            toc_paused: TocPaused::None,
            page_images: Vec::new(),
            page_image_ids: images::PageImageIds::new(),
            prefetched_at: None,
            pending_resume,
            fast_target,
            image_tones,
            unsaved_turns: 0,
            save_due: false,
            save_retry_wait: false,
            env: env.clone_box(),
            disable_cache,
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
        if self.unsaved_turns == 0 || self.pending_resume.is_some() {
            return;
        }
        self.persist_place(storage);
    }

    pub(crate) fn begin_present(&mut self) {
        self.present_progress = self.build.as_ref().map(|build| {
            let (done, total) = build.progress();
            let overall = (done.saturating_mul(100))
                .checked_div(total)
                .unwrap_or(0)
                .min(100) as u8;
            let (consumed, size) = build.section_progress();
            let section = (consumed.saturating_mul(100))
                .checked_div(size)
                .unwrap_or(0)
                .min(100) as u8;
            (overall, section)
        });
    }

    pub(crate) fn end_present(&mut self) {
        self.present_progress = None;
    }

    pub(crate) fn machine_progress_token(&self) -> u64 {
        let (done, total, consumed, size) = self.build.as_ref().map_or((0, 0, 0, 0), |build| {
            let (done, total) = build.progress();
            let (consumed, size) = build.section_progress();
            (done as u64, total as u64, consumed, size)
        });
        done ^ total.rotate_left(11)
            ^ consumed.rotate_left(23)
            ^ size.rotate_left(37)
            ^ u64::from(self.pending_step.is_some()).rotate_left(53)
            ^ u64::from(self.map_done).rotate_left(59)
    }

    fn present_percent(&self, section: bool) -> usize {
        self.present_progress.map_or_else(
            || {
                let Some(build) = &self.build else {
                    return 0;
                };
                if section {
                    let (done, total) = build.section_progress();
                    done.saturating_mul(100)
                        .checked_div(total)
                        .unwrap_or(0)
                        .min(100) as usize
                } else {
                    let (done, total) = build.progress();
                    done.saturating_mul(100)
                        .checked_div(total)
                        .unwrap_or(0)
                        .min(100)
                }
            },
            |(overall, section_pct)| usize::from(if section { section_pct } else { overall }),
        )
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

    pub(crate) fn contents_state(&self) -> crate::app::ReaderContentsState {
        use crate::app::ReaderContentsState;
        match (&self.overlay, self.toc_work) {
            (ReaderOverlay::Contents { .. }, _) => ReaderContentsState::Open,
            (ReaderOverlay::Menu { .. }, TocWork::Load) => ReaderContentsState::Loading,
            (ReaderOverlay::Menu { .. }, _) => ReaderContentsState::Menu,
            (ReaderOverlay::Closed, TocWork::Resume) => ReaderContentsState::Resuming,
            (ReaderOverlay::Closed, _) => ReaderContentsState::Closed,
        }
    }

    pub(crate) fn decode_active(&self) -> bool {
        self.build.is_some()
    }

    /// Close a loaded Contents sheet without dropping its TOC or restarting
    /// the decoder. The serial benchmark uses this one parked state to measure
    /// the real retained-TOC reopen path before a normal Back resumes decoding.
    pub(crate) fn park_contents_for_benchmark(&mut self) -> bool {
        if self.toc_paused != TocPaused::Decode
            || self.toc.is_none()
            || !matches!(self.overlay, ReaderOverlay::Contents { .. })
        {
            return false;
        }
        self.overlay = ReaderOverlay::Closed;
        true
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
        let saved = match (&self.pager, &mut self.progress) {
            (Some(pager), Some(progress)) => {
                progress.set(&self.path, pager.position());
                progress.save(storage).is_ok()
            }
            (None, _) => true,
            (_, None) => false,
        };
        if saved {
            self.unsaved_turns = 0;
            self.save_due = false;
            self.save_retry_wait = false;
        } else {
            // `exit` persists even without a page turn. Keep that failed intent
            // dirty too, so closing the reader cannot forget it.
            self.unsaved_turns = self.unsaved_turns.max(1);
            self.save_due = false;
            self.save_retry_wait = true;
        }
    }

    fn close_save_pending(&self) -> bool {
        self.unsaved_turns > 0 && self.progress.is_some() && self.pending_resume.is_none()
    }

    /// The background loop owes a place-save: turns are unsaved and either a
    /// trigger fired ([`save_due`](Self::save_due): the turn cap, the dwell
    /// heartbeat) or storage has gone fully idle — in which case the save runs
    /// immediately rather than waiting out the 20-turn cap.
    fn owes_save(&self) -> bool {
        self.unsaved_turns > 0
            && self.progress.is_some()
            && !self.save_retry_wait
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
    /// borrowed pool buffer and a failed exit save has succeeded. Page-map
    /// work owns no pool resources and can stop immediately.
    pub(crate) fn begin_close(&mut self) -> bool {
        let save_pending = self.close_save_pending();
        self.page_images = Vec::new();
        if !save_pending {
            self.pager = None;
        }
        self.map_build = None;
        self.map_done = false;
        self.build.is_some() || save_pending
    }

    pub(crate) fn close_has_background_work(&self) -> bool {
        self.build.is_some() || !self.close_save_pending() || !self.save_retry_wait
    }

    pub(crate) fn rearm_close_save(&mut self) {
        if self.close_save_pending() {
            self.save_retry_wait = false;
            self.save_due = true;
        }
    }

    /// Retry a failed exit save after decode cancellation. Returns whether the
    /// detached reader can now be dropped.
    pub(crate) fn run_close(&mut self, storage: &mut dyn Storage) -> bool {
        if self.build.is_some() {
            return false;
        }
        if self.close_save_pending() && !self.save_retry_wait {
            self.persist_place(storage);
        }
        let complete = !self.close_save_pending();
        if complete {
            self.pager = None;
        }
        complete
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

    fn has_contents(&self) -> bool {
        self.image_dir.is_some()
    }

    fn menu_item_count(&self) -> usize {
        1 + usize::from(self.has_contents())
    }

    fn show_contents(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut InflatePool,
    ) -> Result<(), &'static str> {
        if self.toc.is_none() {
            let pager_released = self.toc_paused == TocPaused::Decode && self.pager.is_some();
            if let Some(pager) = self.pager.as_mut().filter(|_| pager_released) {
                pager.release_page_buffers();
            }
            let loaded = crate::book::load_toc(&self.path, storage, pool);
            if pager_released
                && !self
                    .pager
                    .as_mut()
                    .is_some_and(|pager| pager.restore_page_buffers(storage))
            {
                drop(loaded);
                if let Some(pager) = &mut self.pager {
                    let _ = pager.restore_page_buffers(storage);
                }
                return Err("Not enough memory for contents");
            }
            let mut toc = loaded.map_err(|error| {
                if matches!(error, crate::book::EpubError::OutOfMemory) {
                    "Not enough memory for contents"
                } else {
                    "Couldn't load contents"
                }
            })?;
            if let Some(pager) = &mut self.pager {
                resolve_toc_targets(&mut toc, pager, storage);
            }
            self.toc = Some(toc);
        }
        let toc = self
            .toc
            .as_ref()
            .filter(|toc| !toc.is_empty())
            .ok_or("No table of contents")?;
        let position = self
            .pager
            .as_ref()
            .map_or(Position::default(), Pager::position);
        let current = current_toc_entry(toc, position);
        self.overlay = contents_overlay(toc, current, None, Some(current), self.content_width);
        Ok(())
    }

    fn close_overlay(&mut self) {
        self.overlay = ReaderOverlay::Closed;
        if self.toc_work == TocWork::Load || self.toc_paused != TocPaused::None {
            self.toc_work = TocWork::Resume;
            self.toc = None;
        }
    }

    fn handle_overlay(
        &mut self,
        event: Event,
        storage: &mut dyn Storage,
        pool: &mut InflatePool,
    ) -> Outcome {
        let back = matches!(
            event,
            Event::Action(InputEvent::Press(Button::Back) | InputEvent::LongPress(Button::Back))
        );
        if back {
            self.close_overlay();
            return Outcome::Stay(RenderRequest::Fast);
        }
        if matches!(event, Event::Tick) {
            if self.unsaved_turns > 0 {
                self.save_retry_wait = false;
                self.save_due = true;
            }
            if let Some(retry) = &mut self.decode_retry {
                retry.tick();
            }
            return Outcome::Stay(RenderRequest::None);
        }

        let has_contents = self.has_contents();
        let menu_item_count = self.menu_item_count();
        match &mut self.overlay {
            ReaderOverlay::Menu { selected, .. } => match event {
                Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                    *selected = selected.checked_sub(1).unwrap_or(menu_item_count - 1);
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                    *selected = (*selected + 1) % menu_item_count;
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Confirm)) => {
                    let contents_selected = has_contents && *selected == 0;
                    if !contents_selected {
                        self.overlay = ReaderOverlay::Closed;
                        return Outcome::Stay(RenderRequest::Full);
                    }
                    if self.toc.is_none() {
                        // A page-map is only a future-open accelerator; restart
                        // it after the sheet closes instead of making the UI
                        // fight it.
                        if self.map_build.take().is_some() {
                            self.map_done = false;
                            self.toc_paused = TocPaused::Map;
                        }
                        if self.build.is_some() || self.toc_paused != TocPaused::None {
                            self.toc_work = TocWork::Load;
                            self.overlay = ReaderOverlay::Menu {
                                selected: 0,
                                message: Some("Loading contents"),
                            };
                            return Outcome::Stay(RenderRequest::Fast);
                        }
                        self.park_page_images(storage);
                    }
                    if let Err(message) = self.show_contents(storage, pool) {
                        self.overlay = ReaderOverlay::Menu {
                            selected: 0,
                            message: Some(message),
                        };
                        return Outcome::Stay(RenderRequest::Fast);
                    }
                    Outcome::Stay(RenderRequest::Fast)
                }
                _ => Outcome::Stay(RenderRequest::None),
            },
            ReaderOverlay::Contents {
                branch,
                selected,
                current,
                status,
                ..
            } => {
                let Some(toc) = &self.toc else {
                    self.overlay = ReaderOverlay::Closed;
                    return Outcome::Stay(RenderRequest::Fast);
                };
                let total = toc_branch_len(toc, *branch);
                let truncated = toc.truncated();
                match event {
                    Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                        let before = *selected;
                        *selected = selected.saturating_sub(1);
                        if *selected == before {
                            Outcome::Stay(RenderRequest::None)
                        } else {
                            if *selected / view::CONTENTS_ROWS != before / view::CONTENTS_ROWS {
                                *status = contents_status(*selected, total, truncated);
                            }
                            Outcome::Stay(RenderRequest::Fast)
                        }
                    }
                    Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                        let before = *selected;
                        *selected = (*selected + 1).min(total - 1);
                        if *selected == before {
                            Outcome::Stay(RenderRequest::None)
                        } else {
                            if *selected / view::CONTENTS_ROWS != before / view::CONTENTS_ROWS {
                                *status = contents_status(*selected, total, truncated);
                            }
                            Outcome::Stay(RenderRequest::Fast)
                        }
                    }
                    Event::Action(InputEvent::LongPress(Button::Up | Button::Left)) => {
                        let before = *selected;
                        *selected = selected.saturating_sub(view::CONTENTS_ROWS);
                        if *selected == before {
                            Outcome::Stay(RenderRequest::None)
                        } else {
                            if *selected / view::CONTENTS_ROWS != before / view::CONTENTS_ROWS {
                                *status = contents_status(*selected, total, truncated);
                            }
                            Outcome::Stay(RenderRequest::Fast)
                        }
                    }
                    Event::Action(InputEvent::LongPress(Button::Down | Button::Right)) => {
                        let before = *selected;
                        *selected = selected.saturating_add(view::CONTENTS_ROWS).min(total - 1);
                        if *selected == before {
                            Outcome::Stay(RenderRequest::None)
                        } else {
                            if *selected / view::CONTENTS_ROWS != before / view::CONTENTS_ROWS {
                                *status = contents_status(*selected, total, truncated);
                            }
                            Outcome::Stay(RenderRequest::Fast)
                        }
                    }
                    Event::Action(InputEvent::Press(Button::Confirm)) => {
                        if *selected == 0 {
                            if let Some(branch_index) = *branch {
                                self.overlay = contents_overlay(
                                    toc,
                                    *current,
                                    toc_parent(toc, branch_index),
                                    Some(branch_index),
                                    self.content_width,
                                );
                                return Outcome::Stay(RenderRequest::Fast);
                            }
                        }
                        let Some(index) = toc_branch_entry(toc, *branch, *selected) else {
                            return Outcome::Stay(RenderRequest::None);
                        };
                        let open_branch = *branch == Some(index) && *selected == 1;
                        if !open_branch && toc_has_children(toc, index) {
                            self.overlay = contents_overlay(
                                toc,
                                *current,
                                Some(index),
                                Some(*current),
                                self.content_width,
                            );
                            return Outcome::Stay(RenderRequest::Fast);
                        }
                        let Some(entry) = toc.entries().get(index) else {
                            return Outcome::Stay(RenderRequest::None);
                        };
                        let target = entry.target();
                        let Some(pager) = &mut self.pager else {
                            return Outcome::Stay(RenderRequest::None);
                        };
                        let before = pager.position();
                        pager.seek(storage, target);
                        if pager.item_count() == 0 {
                            pager.seek(storage, before);
                            self.pending_resume = Some(target);
                            self.close_overlay();
                            return Outcome::Stay(RenderRequest::Fast);
                        }
                        self.pending_resume = None;
                        let changed = pager.position() != before;
                        if changed {
                            self.save_retry_wait = false;
                            self.unsaved_turns = self.unsaved_turns.saturating_add(1);
                        }
                        let _ = self.sync_page_images(storage);
                        self.close_overlay();
                        Outcome::Stay(if changed {
                            RenderRequest::Navigate
                        } else {
                            RenderRequest::Fast
                        })
                    }
                    _ => Outcome::Stay(RenderRequest::None),
                }
            }
            ReaderOverlay::Closed => Outcome::Stay(RenderRequest::None),
        }
    }
}

impl Activity for ReaderActivity {
    fn name(&self) -> &'static str {
        "reader"
    }

    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        let storage = ctx.storage;
        let pool = ctx.pool;
        let back_pressed = matches!(
            event,
            Event::Action(InputEvent::Press(Button::Back) | InputEvent::LongPress(Button::Back))
        );
        if !matches!(self.overlay, ReaderOverlay::Closed) {
            return self.handle_overlay(event, storage, pool);
        }
        if matches!(event, Event::Action(InputEvent::Press(Button::Confirm))) {
            self.overlay = ReaderOverlay::Menu {
                selected: 0,
                message: None,
            };
            return Outcome::Stay(RenderRequest::Fast);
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
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                // Pick up any page the background decode produced silently, then
                // advance only onto a fully-decoded page — never a half-drawn one.
                if pager.at_end() {
                    pager.refresh_tail(storage);
                }
                pager.advance_if_complete(storage, decoding)
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => pager.prev_page(storage),
            // The shell's dwell heartbeat: the user has settled on this page —
            // let the next background slice persist it even while storage is
            // busy with the decode.
            Event::Tick => {
                if self.unsaved_turns > 0 {
                    self.save_retry_wait = false;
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
            self.save_retry_wait = false;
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
        match &self.overlay {
            ReaderOverlay::Closed => ButtonLabels {
                back: Some("Back"),
                confirm: Some("Menu"),
                left: Some("Prev"),
                right: Some("Next"),
            },
            ReaderOverlay::Menu { .. } | ReaderOverlay::Contents { .. } => ButtonLabels {
                back: Some("Back"),
                confirm: Some("Select"),
                left: Some("Up"),
                right: Some("Down"),
            },
        }
    }

    fn has_background_work(&self) -> bool {
        if (matches!(self.overlay, ReaderOverlay::Contents { .. })
            || self.toc_paused != TocPaused::None)
            && self.toc_work == TocWork::None
        {
            return false;
        }
        self.toc_work != TocWork::None
            || self.build.is_some()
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
        let finish_visible_image = self.toc_work == TocWork::Load
            && self
                .page_image_ids
                .iter()
                .any(|&id| !self.has_page_image(id));
        if self.toc_work != TocWork::None && !finish_visible_image {
            if let Some(builder) = &mut self.build {
                return match builder.poll_cancel(cx) {
                    Poll::Ready(()) => {
                        self.build = None;
                        self.toc_paused = TocPaused::Decode;
                        Poll::Ready(Background {
                            repaint: false,
                            more: true,
                        })
                    }
                    Poll::Pending => Poll::Pending,
                };
            }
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
        if self.toc_work != TocWork::None {
            return Poll::Ready(Background {
                repaint: false,
                more: true,
            });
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

        // Contents owns the decoder's pooled buffers while visible. Stop the
        // decoder cooperatively, load the TOC, then rebuild from its on-card
        // marker after the sheet closes.
        if self.toc_work != TocWork::None && self.build.is_none() {
            match core::mem::replace(&mut self.toc_work, TocWork::None) {
                TocWork::Load => {
                    self.park_page_images(storage);
                    if let Err(message) = self.show_contents(storage, pool) {
                        self.overlay = ReaderOverlay::Menu {
                            selected: 0,
                            message: Some(message),
                        };
                        if self.toc_paused != TocPaused::None {
                            self.toc_work = TocWork::Resume;
                        }
                    }
                    return Background {
                        repaint: true,
                        more: self.has_background_work(),
                    };
                }
                TocWork::Resume => {
                    self.toc = None;
                    let repaint = match core::mem::replace(&mut self.toc_paused, TocPaused::None) {
                        TocPaused::Decode => self.resume_after_contents(storage, pool),
                        TocPaused::Map => {
                            self.ensure_map_build(storage);
                            false
                        }
                        TocPaused::None => false,
                    };
                    return Background {
                        repaint,
                        more: self.has_background_work(),
                    };
                }
                TocWork::None => unreachable!(),
            }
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

#[cfg(test)]
mod tests {
    extern crate std;

    use ferris_hal::StorageError;

    use super::*;
    use crate::activity::Ctx;
    use crate::book::{InflatePool, SyncEnv};
    use crate::state_paths::PROGRESS_PATH;
    use crate::test_support::MemStorage;
    use crate::Settings;

    fn open_text(storage: &mut SyncEnv<MemStorage>) -> ReaderActivity {
        let env = storage.clone();
        let mut pool = InflatePool::new();
        let settings = Settings::default();
        ReaderActivity::open(
            String::from("/book.txt"),
            DeviceModel::X4,
            false,
            settings.font_size,
            settings.image_tones,
            None,
            storage,
            &mut pool,
            &env,
        )
    }

    fn tick(reader: &mut ReaderActivity, storage: &mut SyncEnv<MemStorage>) {
        let env = storage.clone();
        let mut pool = InflatePool::new();
        let _ = reader.on_event(
            Ctx {
                model: DeviceModel::X4,
                storage,
                pool: &mut pool,
                env: &env,
            },
            Event::Tick,
        );
    }

    #[test]
    fn unavailable_progress_load_cannot_overwrite_saved_bookmarks() {
        let mut memory = MemStorage::default();
        memory.seed("/book.txt", b"one page");
        memory.seed(PROGRESS_PATH, b"7.0@8 /kept.epub\n");
        let saved = memory.files.get(PROGRESS_PATH).cloned();
        memory.fail_next_read = Some(StorageError::Io);
        let mut storage = SyncEnv::new(memory);
        let mut reader = open_text(&mut storage);

        let env = storage.clone();
        let mut pool = InflatePool::new();
        let outcome = reader.on_event(
            Ctx {
                model: DeviceModel::X4,
                storage: &mut storage,
                pool: &mut pool,
                env: &env,
            },
            Event::Action(InputEvent::Press(Button::Back)),
        );

        assert_eq!(outcome, Outcome::Pop);
        storage.with_sync(|memory, _| assert_eq!(memory.files.get(PROGRESS_PATH).cloned(), saved));
    }

    #[test]
    fn failed_progress_save_waits_for_a_tick_then_retries_once() {
        let mut memory = MemStorage::default();
        memory.seed("/book.txt", b"one page");
        let mut storage = SyncEnv::new(memory);
        let mut reader = open_text(&mut storage);
        reader.unsaved_turns = 1;
        reader.save_due = true;
        storage.with_sync(|memory, _| memory.fail_next_write = Some(StorageError::Io));

        reader.save_place(&mut storage);

        assert_eq!(reader.unsaved_turns, 1);
        assert!(!reader.save_due);
        assert!(reader.save_retry_wait);
        assert!(!reader.has_background_work(), "a failed save must not spin");

        tick(&mut reader, &mut storage);
        assert!(
            reader.has_background_work(),
            "the heartbeat rearms the save"
        );
        let mut pool = InflatePool::new();
        let _ = reader.run_background(&mut storage, &mut pool);

        assert_eq!(reader.unsaved_turns, 0);
        assert!(!reader.save_due);
        assert!(!reader.save_retry_wait);
        assert!(
            !reader.has_background_work(),
            "a successful retry is acknowledged"
        );
        storage.with_sync(|memory, _| {
            assert!(memory.files.contains_key(PROGRESS_PATH));
        });
    }
}
