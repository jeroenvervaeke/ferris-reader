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
//! page's pictures, [`toc`] owns Contents navigation and lifecycle,
//! [`decode`] steps the background build (and its retry), and [`restore`]
//! lands the saved place across a still-running decode.
//!
//! [`Document`]: crate::doc::Document

mod content;
mod decode;
mod images;
mod jump;
mod restore;
mod toc;
mod view;

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ferris_hal::{Button, DeviceModel, InputEvent, Storage};

use crate::activity::{
    Activity, ActivityKind, Background, ButtonLabels, Ctx, Event, Outcome, RenderRequest,
    SideButtons,
};
use crate::book::pagemap::{MapKey, PageMap};
use crate::book::{CachePolicy, InflatePool, OpenOptions, RestoreTarget, TargetMode};
use crate::decoder::{
    DecodeBook, DecodeCommand, DecodeFailure, DecodeId, DecodeMap, DecodeProgress, DecodeUpdate,
};
use crate::doc::markdown::MarkdownDocument;
use crate::doc::paginate::Pager;
use crate::doc::structured::{self, SectionedDocument};
use crate::doc::text::TextDocument;
use crate::doc::{Document, ImageId, ImageRef, Position};
use crate::layout::Widget;
use crate::progress::{PageProgress, Progress};
use crate::render::RenderCtx;
use crate::settings::{cycle, ImageTones, Settings};
use crate::typography::{Font, ReadSize};
use crate::Direction;

use content::{display_name, is_epub, resolve_content, Content};
use decode::DecodeRetry;
use jump::JumpDialog;
use toc::{ContentsSheet, ContentsState, SheetAction};
use view::geometry;

/// Unsaved page turns that force a place-save even while storage is busy
/// (the cold-decode session, where the idle-instant save never gets a slot).
/// The most reading a crash, dead battery, or reflash can lose mid-decode.
const AUTOSAVE_TURNS: u16 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavePhase {
    Idle,
    Due,
    RetryWait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveState {
    Clean,
    Dirty { turns: u16, phase: SavePhase },
}

impl SaveState {
    fn turns(self) -> u16 {
        match self {
            Self::Clean => 0,
            Self::Dirty { turns, .. } => turns,
        }
    }

    fn is_dirty(self) -> bool {
        matches!(self, Self::Dirty { .. })
    }

    fn is_due(self) -> bool {
        matches!(
            self,
            Self::Dirty {
                phase: SavePhase::Due,
                ..
            }
        )
    }

    fn waiting_for_retry(self) -> bool {
        matches!(
            self,
            Self::Dirty {
                phase: SavePhase::RetryWait,
                ..
            }
        )
    }

    fn note_change(&mut self) {
        *self = match *self {
            Self::Clean => Self::Dirty {
                turns: 1,
                phase: SavePhase::Idle,
            },
            Self::Dirty { turns, phase } => Self::Dirty {
                turns: turns.saturating_add(1),
                phase: if phase == SavePhase::RetryWait {
                    SavePhase::Idle
                } else {
                    phase
                },
            },
        };
    }

    fn mark_due(&mut self) {
        if let Self::Dirty { phase, .. } = self {
            *phase = SavePhase::Due;
        }
    }

    fn mark_saved(&mut self) {
        *self = Self::Clean;
    }

    fn mark_failed(&mut self) {
        let turns = self.turns().max(1);
        *self = Self::Dirty {
            turns,
            phase: SavePhase::RetryWait,
        };
    }
}

/// What the reader can draw below its title. A readable book always owns a
/// pager; an unsupported or failed book always owns exactly one notice.
#[allow(clippy::large_enum_variant)] // ReaderActivity is already boxed; another box only adds churn.
enum ReaderBody {
    Loading,
    Pager(Pager),
    Notice {
        message: &'static str,
        retryable: bool,
    },
}

impl ReaderBody {
    fn pager(&self) -> Option<&Pager> {
        match self {
            Self::Pager(pager) => Some(pager),
            Self::Loading | Self::Notice { .. } => None,
        }
    }

    fn pager_mut(&mut self) -> Option<&mut Pager> {
        match self {
            Self::Pager(pager) => Some(pager),
            Self::Loading | Self::Notice { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DecodeState {
    progress: DecodeProgress,
}

impl DecodeState {
    fn progress(&self) -> (usize, usize) {
        (self.progress.done, self.progress.total)
    }

    fn percent(&self) -> u8 {
        let (done, total) = self.progress();
        let (section_done, section_total) = self.section_progress();
        // Builder uses 1/1 between sections; that section is already in `done`.
        let section = if (section_done, section_total) == (1, 1) {
            0
        } else {
            section_done
                .saturating_mul(100)
                .checked_div(section_total)
                .unwrap_or(0)
                .min(100) as usize
        };
        done.saturating_mul(100)
            .saturating_add(section)
            .checked_div(total)
            .unwrap_or(0)
            .min(100) as u8
    }

    fn section_progress(&self) -> (u64, u64) {
        (self.progress.section_done, self.progress.section_total)
    }

    fn image_debug(&self) -> (u32, u32) {
        (self.progress.image_id, self.progress.image_steps)
    }

    fn is_finished(&self) -> bool {
        self.progress.total > 0 && self.progress.done >= self.progress.total
    }

    fn is_decoded(&self, _section: usize) -> bool {
        self.progress.target_decoded
    }

    fn target_fragment_complete(&self) -> bool {
        self.progress.fragment_complete
    }
}

enum ProgressBasis {
    Unknown,
    Bytes(u64),
    Pages(Box<PageProgress>),
}

#[derive(Default)]
struct ReadingProgress {
    percent: Option<u8>,
    text: [u8; 4],
    len: u8,
}

impl ReadingProgress {
    fn set(&mut self, percent: Option<u8>) {
        self.percent = percent.filter(|percent| *percent <= 100);
        self.len = match self.percent {
            Some(100) => {
                self.text = *b"100%";
                4
            }
            Some(percent @ 10..=99) => {
                self.text[..3].copy_from_slice(&[b'0' + percent / 10, b'0' + percent % 10, b'%']);
                3
            }
            Some(percent @ 0..=9) => {
                self.text[..2].copy_from_slice(&[b'0' + percent, b'%']);
                2
            }
            None => 0,
            Some(_) => 0,
        };
    }

    fn text(&self) -> &str {
        self.text
            .get(..usize::from(self.len))
            .and_then(|text| core::str::from_utf8(text).ok())
            .unwrap_or("")
    }
}

fn decoding_status(percent: u8) -> heapless::String<13> {
    use core::fmt::Write as _;

    let mut status = heapless::String::new();
    let _ = write!(status, "Decoding {percent}%");
    status
}

struct CoverImage {
    image: ImageRef,
    pixels: images::PageImage,
}

#[derive(Default)]
struct MenuDetails {
    cover: Option<CoverImage>,
    cover_checked: bool,
    page_text: heapless::String<24>,
    jump: Option<JumpDialog>,
}

struct ReadingSettingsSheet {
    original: Settings,
    // Keep the Vec header off the always-live X3 ReaderActivity allocation.
    #[allow(clippy::box_collection)]
    original_page_images: Option<Box<Vec<(ImageId, images::PageImage)>>>,
    draft_font: ReadSize,
    draft_tones: ImageTones,
    selected: u8,
    failure: ReadingSettingsFailure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadingSettingsFailure {
    None,
    Preview,
    Cancel,
}

impl ReadingSettingsSheet {
    fn new(settings: Settings) -> Self {
        Self {
            original: settings,
            original_page_images: None,
            draft_font: settings.font_size,
            draft_tones: settings.image_tones,
            selected: 0,
            failure: ReadingSettingsFailure::None,
        }
    }

    fn failed(&self) -> bool {
        self.failure != ReadingSettingsFailure::None
    }

    fn select(&mut self, model: DeviceModel, direction: Direction) {
        let count = if model == DeviceModel::X3 { 2 } else { 3 };
        self.selected = match direction {
            Direction::Forward => (self.selected + 1) % count,
            Direction::Backward => (self.selected + count - 1) % count,
        };
        self.failure = ReadingSettingsFailure::None;
    }

    fn adjust(
        &mut self,
        model: DeviceModel,
        mut settings: Settings,
        direction: Direction,
    ) -> Settings {
        match (model, self.selected) {
            (_, 0) => {
                self.draft_font = cycle(&ReadSize::ALL, self.draft_font, direction);
                settings.font_size = self.draft_font;
            }
            (DeviceModel::X4, 1) => {
                settings.text_antialias = !settings.text_antialias;
            }
            _ => {
                self.draft_tones = cycle(&ImageTones::ALL, self.draft_tones, direction);
                settings.image_tones = self.draft_tones;
            }
        }
        self.failure = ReadingSettingsFailure::None;
        settings
    }
}

/// A book open at some page. Boxed by `activities` (it carries the pager's page
/// buffers) rather than widening every other, small `ActivityState` variant.
pub struct ReaderActivity {
    /// Decoder-service generation for this reader.
    decode_id: DecodeId,
    /// Absolute book path — the title and the saved reading place key off it
    /// (for an EPUB this is the `.epub` itself, not its block cache).
    path: String,
    /// Device geometry used when a font-size change reflows this reader.
    model: DeviceModel,
    /// Session-owned progress database. `None` when loading was unavailable,
    /// making it impossible to persist a fallback over saved bookmarks.
    progress: Option<Progress>,
    /// Title shown at the top: the book's OPF title when its metadata declares
    /// one, else the file name without directory or extension. When an author
    /// exists it follows a NUL in the same allocation; `author_at` points past
    /// that separator.
    title: String,
    author_at: u16,
    /// Bounded location-to-percentage basis plus the exact page, when known.
    progress_basis: ProgressBasis,
    reading_progress: ReadingProgress,
    /// Allocated only on first menu open: its page label and optional cover
    /// should not consume decode-peak heap or ordinary TTFR.
    menu_details: Option<Box<MenuDetails>>,
    /// Either the layout engine over readable text or the notice that replaces
    /// it. The two modes cannot overlap or both be absent.
    body: ReaderBody,
    /// Latest service-owned decoder snapshot; never the builder itself.
    build: Option<DecodeState>,
    /// Whether the decoder found a complete cache when this open began. Kept
    /// separate from `build`: a short cold decode can finish before first paint.
    cache_complete_at_open: bool,
    /// Last decode percentage presented in the reader menu. Stored inline so
    /// repeated grayscale passes borrow identical text without allocating.
    decode_status: heapless::String<13>,
    decode_percent_shown: u8,
    /// Decode percentages frozen for one split presentation. The decode
    /// machine may advance while the panel is BUSY, but every grayscale pass
    /// must rebuild the exact same scene as the already-pushed BW base.
    present_progress: Option<(u8, u8)>,
    /// Whether the in-flight presentation snapshot contains a reader page.
    presenting_page: bool,
    /// Neighbour prefetch starts only after a reader page has reached glass.
    page_presented: bool,
    /// The page-map build, run in the background after decode finishes when no
    /// valid map is cached yet. It records every page start and persists them, so
    /// the next open resumes a deeply-read book at once (see [`crate::book::pagemap`]).
    /// `None` for a `.txt`, a notice, while decoding, or once a map exists.
    map_build: Option<()>,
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
    /// Menu visibility, TOC ownership, and the exact background phase Contents
    /// interrupted. The TOC is parsed only when selected, never during open.
    contents: ContentsState,
    /// Book-scoped presentation draft and rollback values. The reader previews
    /// changes immediately; Apply alone hands them back to the app for saving.
    reading_settings: Option<ReadingSettingsSheet>,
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
    page_images: Vec<(ImageId, images::PageImage)>,
    /// Checked fallback sidecars for visible images without pixels. `None`
    /// remembers that no sidecar exists, avoiding one SD lookup per build slice.
    page_alts: Vec<(ImageId, Option<String>)>,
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
    /// Whether the pending EPUB offset carries this cache format's stamp (or
    /// is an explicit benchmark override), so retries may rebuild its target
    /// fragment.
    target_mode: TargetMode,
    /// Effective settings for this reader session, including any live sheet
    /// preview. The app's persisted copy changes only on Apply.
    settings: Settings,
    /// Autosave dirtiness, urgency, and failed-write backoff.
    save: SaveState,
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
    /// One command waiting for the App to hand to the decoder service.
    pending_decode: Option<DecodeCommand>,
    /// The page whose dropped images have all been backfilled (or attempted) —
    /// `None` (or stale, after a page change) means the background loop should
    /// check the visible page for images the fragmented decode dropped and
    /// re-decode them now the heap has recovered (see
    /// [`backfill_page_image`](Self::backfill_page_image)).
    backfilled_at: Option<Position>,
    /// Image ids a post-decode backfill already tried and failed (a hash miss,
    /// an unindexed entry, a genuinely broken image) — skipped so the loop
    /// never re-attempts them forever. Bounded by the book's image count.
    backfill_failed: Vec<ImageId>,
    /// The last backfill attempt's `(id, outcome)` — for the `status` debug
    /// line, so a cover that won't backfill names its failure without a device
    /// in the loop.
    backfill_diag: (ImageId, crate::book::Backfill),
}

impl ReaderActivity {
    /// Open `path`, resuming at its saved place (or the start). `model` fixes
    /// the wrap geometry for the session. The open is bounded: nothing decodes
    /// here (#48) — an EPUB's whole decode, first page included, streams via
    /// [`run_background`] slices, and on a cold cache the reader briefly shows
    /// the progress banner until the first slice reveals content. The reader
    /// pages the cache through a [`SectionedDocument`], and direct text formats
    /// through their streaming documents. The reading fields in `settings`
    /// choose the layout, image tones, and cache policy for this session.
    ///
    /// [`run_background`]: Activity::run_background
    #[allow(clippy::too_many_arguments)] // the open-time facts arrive together
    pub fn open(
        decode_id: DecodeId,
        path: String,
        model: DeviceModel,
        settings: &Settings,
        resume_override: Option<Position>,
        storage: &mut dyn Storage,
    ) -> Self {
        crate::profile_scope!("reader.open");
        let settings = *settings;
        let disable_cache = settings.disable_cache;
        let font_size = settings.font_size;
        let title = display_name(&path).to_string();
        let author_at = 0;
        let mut progress_basis = ProgressBasis::Unknown;
        // The book reads in the Luxi serif face at the chosen size; headings
        // scale with it (see `Font::reading_heading`). UI chrome is unaffected.
        let body_font = Font::Reading(font_size);
        let dimensions = geometry(model, body_font);
        let content_width = dimensions.width;
        let page_height = dimensions.height;
        // The saved place is loaded *before* the EPUB is opened: its section
        // (when section-encoded) steers the decoder to decode that section
        // first, so a deeply-read book restores without decoding the prefix.
        let mut progress = Progress::load(storage).ok();
        if let Some(progress) = &mut progress {
            progress.prepare_for(&path);
        }
        let target_mode = if resume_override.is_some()
            || progress
                .as_ref()
                .and_then(|progress| progress.current_cache_position_for(&path))
                .is_some()
        {
            TargetMode::FastFragment
        } else {
            TargetMode::Canonical
        };
        let saved_pos = resume_override.or_else(|| {
            progress
                .as_ref()
                .and_then(|progress| progress.position_for(&path))
        });
        let target_position =
            saved_pos.and_then(|pos| structured::split_section_position(pos.block));
        let target = target_position.map(|position| RestoreTarget {
            position,
            mode: target_mode,
        });
        // Images are stored at most content-width wide, so the common case
        // blits 1:1 with no per-render resampling.
        let epub = is_epub(&path);
        let options = OpenOptions {
            cache: if disable_cache {
                CachePolicy::Rebuild
            } else {
                CachePolicy::Reuse
            },
            image_width: content_width,
            target,
            index_images: true,
            restore_window: crate::book::RestoreWindow::default(),
        };
        let resolved = resolve_content(&path);
        let build = epub.then_some(DecodeState::default());
        let map_ctx: Option<MapCtx> = None;
        let mut have_map = false;
        let image_dir = None;
        let marker_path = None;
        let body = match resolved {
            None => ReaderBody::Loading,
            Some(content) => {
                let doc: Box<dyn Document + Send> = match content {
                    Content::Text(p) => {
                        if let Ok(len) = storage.len(&p) {
                            progress_basis = ProgressBasis::Bytes(len);
                        }
                        Box::new(TextDocument::new(p))
                    }
                    Content::Markdown(p) => {
                        if let Ok(len) = storage.len(&p) {
                            progress_basis = ProgressBasis::Bytes(len);
                        }
                        Box::new(MarkdownDocument::new(p))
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
                                    .filter(|position| {
                                        build
                                            .as_ref()
                                            .is_none_or(|b| b.is_decoded(position.section))
                                    })
                                    .and_then(|position| {
                                        structured::snap_to_record(
                                            image_dir.as_deref()?,
                                            position.section,
                                            position.local,
                                            storage,
                                        )
                                    });
                                if let Some(block) = snap {
                                    pager.seek(storage, Position { block, within: 0 });
                                }
                                if pager.item_count() == 0 {
                                    let section_start = target_position
                                        .map(|target| Position {
                                            block: structured::section_position(target.section, 0),
                                            within: 0,
                                        })
                                        .unwrap_or_default();
                                    pager.seek(storage, section_start);
                                    if pager.item_count() == 0
                                        && section_start != Position::default()
                                    {
                                        pager.seek(storage, Position::default());
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(map) = &map {
                    if let Some(pages) = PageProgress::from_starts(map.starts(), pager.position()) {
                        if let Some(pages) = crate::book::try_boxed(pages) {
                            progress_basis = ProgressBasis::Pages(pages);
                        }
                    }
                }
                ReaderBody::Pager(pager)
            }
        };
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
                && body.pager().is_none_or(|pager| pager.position() != saved)
        });
        let mut activity = Self {
            decode_id,
            path,
            model,
            progress,
            title,
            author_at,
            progress_basis,
            reading_progress: ReadingProgress::default(),
            menu_details: None,
            body,
            build,
            cache_complete_at_open: !epub,
            decode_status: decoding_status(0),
            decode_percent_shown: 0,
            present_progress: None,
            presenting_page: false,
            page_presented: false,
            map_build: None,
            map_ctx,
            have_map,
            image_dir,
            marker: marker_path,
            contents: ContentsState::Closed(None),
            reading_settings: None,
            page_images: Vec::new(),
            page_alts: Vec::new(),
            page_image_ids: images::PageImageIds::new(),
            prefetched_at: None,
            pending_resume,
            target_mode,
            settings,
            save: SaveState::Clean,
            content_width,
            last_decode_error: None,
            restore_bucket_shown: None,
            fail_stamp: (0, 0),
            decode_retry: None,
            pending_decode: None,
            backfilled_at: None,
            backfill_failed: Vec::new(),
            backfill_diag: (ImageId::NONE, crate::book::Backfill::Ok),
        };
        if epub {
            activity.pending_decode = Some(DecodeCommand::Open {
                id: decode_id,
                path: activity.path.clone(),
                options,
            });
        }
        // If the book is already fully decoded and lacks a valid map, start the
        // background build now (nothing else will trigger it — the decode phase
        // that normally does is already finished).
        activity.ensure_map_build(storage);
        let _ = activity.sync_page_images(storage);
        activity.refresh_reading_progress();
        activity
    }

    pub(crate) fn decode_id(&self) -> DecodeId {
        self.decode_id
    }

    pub(crate) fn take_decode_command(&mut self) -> Option<DecodeCommand> {
        self.pending_decode.take()
    }

    pub(crate) fn cancel_decode(&mut self) -> Option<DecodeCommand> {
        (self.build.is_some() || self.map_build.is_some())
            .then_some(DecodeCommand::Cancel { id: self.decode_id })
    }

    pub(crate) fn apply_decode_update(
        &mut self,
        update: DecodeUpdate,
        storage: &mut dyn Storage,
    ) -> bool {
        match update {
            DecodeUpdate::Opened { id, book, progress } if id == self.decode_id => {
                self.install_decode_book(book, progress, storage)
            }
            DecodeUpdate::Stepped {
                id,
                step,
                before,
                progress,
            } if id == self.decode_id => {
                self.build = Some(DecodeState { progress });
                self.apply_decode_step(Ok(step), before, progress.done, storage)
                    .repaint
            }
            DecodeUpdate::Failed {
                id,
                failure,
                stalled_at,
                alloc_site,
                alloc_size,
            } if id == self.decode_id => {
                self.fail_stamp = (alloc_site, alloc_size);
                self.apply_decode_step(Err(failure), stalled_at, stalled_at, storage)
                    .repaint
            }
            DecodeUpdate::OpenFailed { id, failure } if id == self.decode_id => {
                if let Some(stalled_at) = self.decode_retry.as_ref().map(|retry| retry.stalled_at())
                {
                    return self
                        .apply_decode_step(Err(failure), stalled_at, stalled_at, storage)
                        .repaint;
                }
                let (message, retryable) = match failure {
                    DecodeFailure::NoStorage => ("No SD card", true),
                    DecodeFailure::Storage => ("Storage error", true),
                    DecodeFailure::OutOfMemory => ("Book too large to open", false),
                    DecodeFailure::InvalidMimetype => ("Invalid EPUB file", false),
                    DecodeFailure::Malformed | DecodeFailure::Zip => {
                        ("Can't open this EPUB", false)
                    }
                };
                self.build = None;
                self.body = ReaderBody::Notice { message, retryable };
                true
            }
            DecodeUpdate::Cancelled { id, map } if id == self.decode_id => {
                if map {
                    self.map_build = None;
                } else {
                    self.build = None;
                }
                false
            }
            DecodeUpdate::MapReady { id, available } if id == self.decode_id => {
                self.map_build = None;
                self.have_map = false;
                let starts = self
                    .map_ctx
                    .as_ref()
                    .filter(|_| available)
                    .and_then(|ctx| PageMap::load(&ctx.cache_dir, ctx.key(), storage));
                if let Some(map) = starts {
                    self.have_map = true;
                    self.install_page_progress(map.starts())
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn install_decode_book(
        &mut self,
        book: DecodeBook,
        progress: Option<DecodeProgress>,
        storage: &mut dyn Storage,
    ) -> bool {
        let DecodeBook {
            cache_dir,
            marker,
            fragment,
            meta,
            complete,
        } = book;
        self.cache_complete_at_open = complete;
        if let Some(book_title) = meta.title {
            self.title = book_title;
            self.author_at = 0;
        }
        if let Some(author) = meta.author {
            let packed_len = self
                .title
                .len()
                .checked_add(1)
                .and_then(|start| u16::try_from(start).ok());
            if let Some(start) =
                packed_len.filter(|_| self.title.try_reserve_exact(author.len() + 1).is_ok())
            {
                self.title.push('\0');
                self.title.push_str(&author);
                self.author_at = start;
            }
        }

        let mut saved = self.pending_resume;
        if let Some(pos) = saved {
            if structured::split_section_position(pos.block).is_none() {
                if let Some(block) =
                    structured::translate_flat(&cache_dir, &marker, pos.block, storage)
                {
                    saved = Some(Position {
                        block,
                        within: pos.within,
                    });
                }
            }
        }
        self.pending_resume = saved;
        self.image_dir = Some(cache_dir.clone());
        self.marker = Some(marker.clone());
        let dimensions = geometry(self.model, Font::Reading(self.settings.font_size));
        if !self.settings.disable_cache {
            self.map_ctx = Some(MapCtx {
                cache_dir: cache_dir.clone(),
                marker: marker.clone(),
                content_width: dimensions.width,
                page_height: dimensions.height,
                font_size: self.settings.font_size,
            });
        }
        let fragment = fragment.map(|fragment| crate::book::TargetFragment {
            section: fragment.section,
            start: fragment.start,
            path: fragment.path,
        });
        let doc = Box::new(SectionedDocument::with_fragment(
            cache_dir, marker, fragment, storage,
        ));
        let mut pager = Pager::open(
            doc,
            dimensions.width,
            dimensions.height,
            Font::Reading(self.settings.font_size),
            storage,
        );
        let map = self
            .map_ctx
            .as_ref()
            .filter(|_| complete)
            .and_then(|ctx| PageMap::load(&ctx.cache_dir, ctx.key(), storage));
        self.have_map = map.is_some();
        if let Some(saved) = saved {
            if let Some(map) = &map {
                pager.resume_from_starts(storage, saved, map.starts());
            } else {
                pager.seek(storage, saved);
                if pager.item_count() == 0 {
                    let section_start = structured::split_section_position(saved.block)
                        .map(|position| Position {
                            block: structured::section_position(position.section, 0),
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
        if let Some(map) = &map {
            if let Some(pages) = PageProgress::from_starts(map.starts(), pager.position()) {
                if let Some(pages) = crate::book::try_boxed(pages) {
                    self.progress_basis = ProgressBasis::Pages(pages);
                }
            }
        }
        self.build = progress.map(|progress| DecodeState { progress });
        self.pending_resume = saved.filter(|saved| {
            *saved != Position::default()
                && self.build.is_some()
                && (pager.item_count() == 0 || pager.position() != *saved)
        });
        self.body = ReaderBody::Pager(pager);
        if complete {
            self.ensure_map_build(storage);
        }
        let _ = self.sync_page_images(storage);
        self.refresh_reading_progress();
        true
    }

    fn pager(&self) -> Option<&Pager> {
        self.body.pager()
    }

    fn pager_mut(&mut self) -> Option<&mut Pager> {
        self.body.pager_mut()
    }

    fn book_title(&self) -> &str {
        if self.author_at == 0 {
            return self.title.as_str();
        }
        self.title
            .get(..usize::from(self.author_at - 1))
            .unwrap_or(self.title.as_str())
    }

    fn author(&self) -> Option<&str> {
        (self.author_at != 0)
            .then(|| self.title.get(usize::from(self.author_at)..))
            .flatten()
    }

    fn page_numbers(&self) -> Option<(u32, u32)> {
        let ProgressBasis::Pages(pages) = &self.progress_basis else {
            return None;
        };
        Some((pages.current_page()?, pages.total_pages()))
    }

    fn jump_preparing(&self) -> bool {
        self.build.is_some()
            || self.decode_retry.is_some()
            || self.map_build.is_some()
            || matches!(&self.contents, ContentsState::MenuDecode { .. })
    }

    fn jump_menu_status(&self) -> &str {
        if self.have_map {
            ""
        } else if self.jump_preparing() {
            self.decode_status()
        } else {
            "Unavailable"
        }
    }

    fn decode_status(&self) -> &str {
        self.decode_status.as_str()
    }

    fn open_jump(&mut self, storage: &mut dyn Storage) {
        let position = self.pager().map(Pager::position);
        let map = self
            .map_ctx
            .as_ref()
            .filter(|_| self.have_map)
            .and_then(|ctx| PageMap::load(&ctx.cache_dir, ctx.key(), storage));
        let dialog = map
            .zip(position)
            .and_then(|(map, position)| JumpDialog::ready(map, position))
            .unwrap_or_else(|| {
                if self.build.is_some()
                    || self.decode_retry.is_some()
                    || matches!(&self.contents, ContentsState::MenuDecode { .. })
                {
                    JumpDialog::unavailable(
                        "Book decoding is still in progress",
                        "Keep reading and try again shortly",
                    )
                } else if self.map_build.is_some() {
                    JumpDialog::unavailable(
                        "Book pagination is still in progress",
                        "Keep reading and try again shortly",
                    )
                } else if self.have_map {
                    JumpDialog::unavailable(
                        "Page map could not be loaded",
                        "Back returns to the reader menu",
                    )
                } else {
                    JumpDialog::unavailable(
                        "Page numbers are unavailable",
                        "This book has no completed page map",
                    )
                }
            });
        if self.menu_details.is_none() {
            self.menu_details = crate::book::try_boxed(MenuDetails::default());
        }
        if let Some(details) = self.menu_details.as_deref_mut() {
            details.jump = Some(dialog);
        }
    }

    fn adjust_jump(&mut self, delta: i32) -> Outcome {
        let Some(before) = self.jump_dialog().and_then(JumpDialog::draft) else {
            return Outcome::Stay(RenderRequest::None);
        };
        let Some(draft) = self.jump_dialog().and_then(|dialog| dialog.adjusted(delta)) else {
            return Outcome::Stay(RenderRequest::None);
        };
        if draft == before {
            return Outcome::Stay(RenderRequest::None);
        }
        if let Some(dialog) = self.jump_dialog_mut() {
            dialog.set_draft(draft);
        }
        Outcome::Stay(RenderRequest::Fast)
    }

    fn menu_cover(&self) -> Option<&CoverImage> {
        self.menu_details
            .as_deref()
            .and_then(|details| details.cover.as_ref())
    }

    fn jump_dialog(&self) -> Option<&JumpDialog> {
        self.menu_details
            .as_deref()
            .and_then(|details| details.jump.as_ref())
    }

    fn jump_dialog_mut(&mut self) -> Option<&mut JumpDialog> {
        self.menu_details
            .as_deref_mut()
            .and_then(|details| details.jump.as_mut())
    }

    fn close_jump(&mut self) {
        if let Some(details) = self.menu_details.as_deref_mut() {
            details.jump = None;
        }
    }

    fn menu_page_text(&self) -> &str {
        self.menu_details
            .as_deref()
            .map_or("", |details| details.page_text.as_str())
    }

    fn refresh_reading_progress(&mut self) {
        let Some(pager) = self.pager() else {
            self.reading_progress.set(None);
            return;
        };
        let position = pager.position();
        let at_end = pager.at_end();
        let complete = self.build.is_none() && self.decode_retry.is_none();
        let percent = match &mut self.progress_basis {
            ProgressBasis::Unknown => (complete && at_end).then_some(100),
            ProgressBasis::Bytes(total) => {
                let percent = if complete && at_end {
                    100
                } else if *total == 0 {
                    0
                } else {
                    position
                        .block
                        .saturating_add(u64::from(position.within))
                        .saturating_mul(100)
                        .checked_div(*total)
                        .unwrap_or(0)
                        .min(99) as u8
                };
                Some(percent)
            }
            ProgressBasis::Pages(pages) => {
                let _ = pages.refresh_current_page(position);
                Some(if complete && at_end {
                    100
                } else {
                    pages.percent_at(position)
                })
            }
        };
        self.reading_progress.set(percent);
    }

    fn note_page_turn(&mut self, direction: Direction) {
        if let ProgressBasis::Pages(pages) = &mut self.progress_basis {
            pages.turn(direction);
        }
        self.refresh_reading_progress();
    }

    fn note_jump(&mut self, page: Option<u32>) {
        if let ProgressBasis::Pages(pages) = &mut self.progress_basis {
            if let Some(page) = page {
                pages.set_current_page(page);
            } else {
                pages.clear_current_page();
            }
        }
        self.refresh_reading_progress();
    }

    fn install_page_progress(&mut self, starts: &[Position]) -> bool {
        let Some(position) = self.pager().map(Pager::position) else {
            return false;
        };
        let Some(pages) = PageProgress::from_starts(starts, position) else {
            return false;
        };
        let Some(pages) = crate::book::try_boxed(pages) else {
            return false;
        };
        let previous = self.reading_progress.percent;
        self.progress_basis = ProgressBasis::Pages(pages);
        self.refresh_reading_progress();
        self.reading_progress.percent != previous
            && !self
                .page_image_ids
                .iter()
                .any(|&id| self.page_image(id).has_gray())
    }

    /// The background autosave (and the shell's sleep intercept): persist the
    /// place if any turns are unsaved. A no-op while a restore is pending —
    /// the reader is parked, not where the user was reading, and writing now
    /// would overwrite the real bookmark.
    pub fn save_place(&mut self, storage: &mut dyn Storage) {
        if !self.save.is_dirty() || self.pending_resume.is_some() {
            return;
        }
        self.persist_place(storage);
    }

    pub(crate) fn begin_present(&mut self) {
        self.presenting_page = self.pager().is_some();
        self.present_progress = self.build.as_ref().map(|build| {
            let overall = build.percent();
            let (consumed, size) = build.section_progress();
            let section = (consumed.saturating_mul(100))
                .checked_div(size)
                .unwrap_or(0)
                .min(100) as u8;
            (overall, section)
        });
        if let Some((overall, _)) = self.present_progress {
            self.decode_percent_shown = overall;
            self.decode_status = decoding_status(overall);
        } else if self.map_build.is_some() {
            self.decode_percent_shown = 100;
            self.decode_status = decoding_status(100);
        }
    }

    pub(crate) fn end_present(&mut self) {
        self.present_progress = None;
        self.presenting_page = false;
    }

    pub(crate) fn commit_present(&mut self) {
        self.page_presented |= self.presenting_page;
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
            ^ u64::from(self.map_build.is_some()).rotate_left(53)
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
                    usize::from(build.percent())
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
            self.save.turns(),
            self.save.is_due(),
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
            self.backfill_diag.0.raw(),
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

    /// Whether the page reached during a normal book open is ready to present.
    /// Progress/restore screens stay fast; this waits for the first page without
    /// a decode banner or recoverable image placeholder.
    pub(crate) fn open_page_ready(&self) -> bool {
        if self.pending_resume.is_some() {
            return false;
        }
        let Some(pager) = self.pager() else {
            return matches!(self.body, ReaderBody::Notice { .. });
        };
        if pager.errored() || (pager.item_count() == 0 && self.build.is_none()) {
            return true;
        }
        if pager.item_count() == 0 || (self.build.is_some() && pager.at_end()) {
            return false;
        }
        self.visible_page_images_ready() || (self.build.is_none() && !self.wants_image_backfill())
    }

    pub(crate) fn cache_complete_at_open(&self) -> bool {
        self.cache_complete_at_open
    }

    pub(crate) fn open_handoff_ready(&self) -> bool {
        !self.page_presented
            && match &self.body {
                ReaderBody::Pager(pager) => {
                    self.target_mode == TargetMode::FastFragment && pager.item_count() > 0
                }
                ReaderBody::Notice { .. } => true,
                ReaderBody::Loading => false,
            }
    }

    fn visible_page_images_ready(&self) -> bool {
        self.page_image_ids
            .iter()
            .all(|&id| self.has_page_image(id))
    }

    /// Whether all persistent artifacts needed by a warm-cache TTFR open were
    /// present at construction. Neighbour prefetch deliberately does not count:
    /// it runs after the visible restored page is already complete and therefore
    /// cannot affect either TTFR milestone.
    pub(crate) fn benchmark_cache_ready(&self) -> Option<bool> {
        if matches!(self.body, ReaderBody::Loading) {
            return None;
        }
        Some(
            self.build.is_none()
                && self.map_build.is_none()
                && self.have_map
                && self.pending_resume.is_none()
                && self.decode_retry.is_none()
                && !self.wants_image_backfill(),
        )
    }

    /// The book, resolved page start, and bookmark policy used by this open.
    pub(crate) fn open_identity(&self) -> Option<(&str, Position, TargetMode)> {
        Some((
            self.path.as_str(),
            self.pager()
                .map_or_else(|| self.pending_resume.unwrap_or_default(), Pager::position),
            self.target_mode,
        ))
    }

    pub(crate) fn contents_state(&self) -> crate::app::ReaderContentsState {
        use crate::app::ReaderContentsState;
        match &self.contents {
            ContentsState::Closed(_) | ContentsState::ParkedDecode(_) => {
                ReaderContentsState::Closed
            }
            ContentsState::Menu { .. } | ContentsState::MenuDecode { .. } => {
                ReaderContentsState::Menu
            }
            ContentsState::LoadingDecode | ContentsState::LoadingMap => {
                ReaderContentsState::Loading
            }
            ContentsState::Open(_) | ContentsState::OpenDecode(_) | ContentsState::OpenMap(_) => {
                ReaderContentsState::Open
            }
            ContentsState::ResumingDecode | ContentsState::ResumingMap => {
                ReaderContentsState::Resuming
            }
        }
    }

    pub(crate) fn decode_active(&self) -> bool {
        self.build.is_some()
    }

    pub(crate) fn text_antialias(&self) -> bool {
        self.settings.text_antialias
    }

    /// Close a loaded Contents sheet without dropping its TOC or restarting
    /// the decoder. The serial benchmark uses this one parked state to measure
    /// the real retained-TOC reopen path before a normal Back resumes decoding.
    pub(crate) fn park_contents_for_benchmark(&mut self) -> bool {
        let state = core::mem::replace(&mut self.contents, ContentsState::Closed(None));
        match state {
            ContentsState::OpenDecode(sheet) => {
                self.contents = ContentsState::ParkedDecode(sheet.toc);
                true
            }
            state => {
                self.contents = state;
                false
            }
        }
    }

    /// Start the background page-map build when it is both possible and needed:
    /// there is a cache directory (EPUB), decoding has finished, and no valid map
    /// is cached yet. A no-op otherwise, so it is safe to call on open and again
    /// when decoding completes.
    fn ensure_map_build(&mut self, _storage: &mut dyn Storage) {
        if self.have_map
            || self.build.is_some()
            || self.map_build.is_some()
            || self.decode_retry.is_some()
            || matches!(
                &self.contents,
                ContentsState::LoadingDecode
                    | ContentsState::OpenDecode(_)
                    | ContentsState::ParkedDecode(_)
                    | ContentsState::MenuDecode { .. }
                    | ContentsState::ResumingDecode
            )
        {
            return;
        }
        let Some(ctx) = &self.map_ctx else {
            return; // a .txt or a notice: no cache directory to hold a map
        };
        if self.pending_decode.is_none() {
            self.pending_decode = Some(DecodeCommand::BuildMap(DecodeMap {
                id: self.decode_id,
                cache_dir: ctx.cache_dir.clone(),
                marker: ctx.marker.clone(),
                key: ctx.key(),
                body_font: ctx.body_font(),
            }));
            self.map_build = Some(());
        }
    }

    /// Persist the current place unconditionally (the caller has decided a
    /// save is appropriate — see [`exit`](Self::exit) and
    /// [`save_place`](Self::save_place) for the gates).
    fn persist_place(&mut self, storage: &mut dyn Storage) {
        let saved = match (&self.body, &mut self.progress) {
            (ReaderBody::Pager(pager), Some(progress)) => {
                progress.set_with_percent(
                    &self.path,
                    pager.position(),
                    self.reading_progress.percent,
                );
                progress.save(storage).is_ok()
            }
            (ReaderBody::Loading | ReaderBody::Notice { .. }, _) => true,
            (ReaderBody::Pager(_), None) => false,
        };
        if saved {
            self.save.mark_saved();
        } else {
            // `exit` persists even without a page turn. Keep that failed intent
            // dirty too, so closing the reader cannot forget it.
            self.save.mark_failed();
        }
    }

    fn close_save_pending(&self) -> bool {
        self.save.is_dirty() && self.progress.is_some() && self.pending_resume.is_none()
    }

    /// The background loop owes a place-save: turns are unsaved and either a
    /// trigger fired (the turn cap or dwell heartbeat), or storage has gone
    /// fully idle — in which case the save runs immediately rather than waiting
    /// out the 20-turn cap.
    fn owes_save(&self) -> bool {
        self.save.is_dirty()
            && self.progress.is_some()
            && !self.save.waiting_for_retry()
            && self.pending_resume.is_none()
            && (self.save.is_due()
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

    /// Detach a closing reader only while a failed exit save is pending. The
    /// decoder service owns and cancels its machines independently.
    pub(crate) fn begin_close(&mut self) -> bool {
        let save_pending = self.close_save_pending();
        self.page_images = Vec::new();
        self.page_alts = Vec::new();
        self.map_build = None;
        self.build = None;
        save_pending
    }

    pub(crate) fn close_has_background_work(&self) -> bool {
        !self.close_save_pending() || !self.save.waiting_for_retry()
    }

    pub(crate) fn rearm_close_save(&mut self) {
        if self.close_save_pending() {
            self.save.mark_due();
        }
    }

    /// Retry a failed exit save. Returns whether the detached reader can drop.
    pub(crate) fn run_close(&mut self, storage: &mut dyn Storage) -> bool {
        if self.close_save_pending() && !self.save.waiting_for_retry() {
            self.persist_place(storage);
        }
        !self.close_save_pending()
    }

    pub(crate) fn poll_close(&mut self, _cx: &mut core::task::Context<'_>) -> core::task::Poll<()> {
        core::task::Poll::Ready(())
    }

    fn has_contents(&self) -> bool {
        self.image_dir.is_some()
    }

    fn menu_item_count(&self) -> usize {
        3 + usize::from(self.has_contents())
    }

    fn open_reading_settings(&mut self) {
        self.reading_settings = Some(ReadingSettingsSheet::new(self.settings));
    }

    fn close_reading_settings(&mut self) {
        self.reading_settings = None;
        if matches!(&self.contents, ContentsState::ParkedDecode(_)) {
            self.close_contents();
        }
    }

    fn handle_reading_settings(&mut self, event: Event, storage: &mut dyn Storage) -> Outcome {
        match event {
            Event::Action(InputEvent::Press(
                Button::Back | Button::Left | Button::Right | Button::Up | Button::Down,
            ))
            | Event::Action(InputEvent::LongPress(Button::Back)) => {}
            Event::Action(InputEvent::Press(Button::Confirm)) => {
                if self
                    .reading_settings
                    .as_ref()
                    .is_some_and(|sheet| sheet.failure == ReadingSettingsFailure::Cancel)
                {
                    return self.cancel_reading_settings(storage);
                }
                return self.apply_reading_settings(storage);
            }
            Event::Tick => {
                self.save.mark_due();
                if let Some(retry) = &mut self.decode_retry {
                    retry.tick();
                }
                return Outcome::Stay(RenderRequest::None);
            }
            _ => return Outcome::Stay(RenderRequest::None),
        }

        if matches!(
            event,
            Event::Action(InputEvent::Press(Button::Back) | InputEvent::LongPress(Button::Back))
        ) {
            return self.cancel_reading_settings(storage);
        }
        let Some(sheet) = &self.reading_settings else {
            return Outcome::Stay(RenderRequest::None);
        };
        if sheet.failed() {
            return Outcome::Stay(RenderRequest::None);
        }
        match event {
            Event::Action(InputEvent::Press(Button::Left | Button::Right)) => {
                if let Some(sheet) = &mut self.reading_settings {
                    let direction =
                        if matches!(event, Event::Action(InputEvent::Press(Button::Right))) {
                            Direction::Forward
                        } else {
                            Direction::Backward
                        };
                    sheet.select(self.model, direction);
                }
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Down)) => {
                let direction = if matches!(event, Event::Action(InputEvent::Press(Button::Down))) {
                    Direction::Forward
                } else {
                    Direction::Backward
                };
                let target = self
                    .reading_settings
                    .as_mut()
                    .map(|sheet| sheet.adjust(self.model, self.settings, direction))
                    .unwrap_or(self.settings);
                let _ =
                    self.preview_reading_settings(target, storage, ReadingSettingsFailure::Preview);
            }
            _ => return Outcome::Stay(RenderRequest::None),
        }
        Outcome::Stay(RenderRequest::Fast)
    }

    fn snapshot_reading_page_images(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(sheet) = &self.reading_settings else {
            return false;
        };
        if sheet.original_page_images.is_some() {
            return true;
        }
        let Some(snapshot) = self.banded_visible_page_images(storage) else {
            return false;
        };
        let Some(mut original) = crate::book::try_boxed(Vec::new()) else {
            return false;
        };
        *original = snapshot;

        self.page_images.clear();
        let _ = self.sync_page_images(storage);
        if original.iter().any(|(id, _)| !self.has_page_image(*id)) {
            self.page_images = *original;
            return false;
        }
        if let Some(sheet) = &mut self.reading_settings {
            sheet.original_page_images = Some(original);
        }
        true
    }

    fn restore_reading_page_images(&mut self, storage: &mut dyn Storage) {
        if let Some(images) = self
            .reading_settings
            .as_mut()
            .and_then(|sheet| sheet.original_page_images.take())
        {
            self.page_images = *images;
        }
        self.prefetched_at = None;
        self.backfilled_at = None;
        self.backfill_failed.clear();
        let _ = self.sync_page_images(storage);
    }

    fn cancel_reading_settings(&mut self, storage: &mut dyn Storage) -> Outcome {
        let Some(original) = self.reading_settings.as_ref().map(|sheet| sheet.original) else {
            return Outcome::Stay(RenderRequest::None);
        };
        let images_available = self
            .reading_settings
            .as_ref()
            .and_then(|sheet| sheet.original_page_images.as_deref())
            .is_none_or(|images| {
                self.page_image_cache_available(images, original.image_tones, storage)
            });
        if !images_available {
            if let Some(sheet) = &mut self.reading_settings {
                sheet.failure = ReadingSettingsFailure::Cancel;
            }
            return Outcome::Stay(RenderRequest::Fast);
        }

        if self.settings.font_size != original.font_size {
            if self.map_build.take().is_some() {
                self.pending_decode = Some(DecodeCommand::Cancel { id: self.decode_id });
            }
            let font = Font::Reading(original.font_size);
            let geometry = geometry(self.model, font);
            let position = self.pager().map(Pager::position);
            let reflowed = position.is_some_and(|position| {
                self.pager_mut().is_some_and(|pager| {
                    pager.reflow(storage, geometry.width, geometry.height, font, position)
                })
            });
            if !reflowed {
                if let Some(sheet) = &mut self.reading_settings {
                    sheet.failure = ReadingSettingsFailure::Cancel;
                }
                return Outcome::Stay(RenderRequest::Fast);
            }
            self.content_width = geometry.width;
        }

        self.settings = original;
        self.restore_reading_page_images(storage);
        self.close_reading_settings();
        self.ensure_map_build(storage);
        Outcome::Stay(RenderRequest::Fast)
    }

    fn preview_reading_settings(
        &mut self,
        target: Settings,
        storage: &mut dyn Storage,
        failure: ReadingSettingsFailure,
    ) -> bool {
        let current = self.settings;
        let font_changed = target.font_size != current.font_size;
        let tones_changed = target.image_tones != current.image_tones;

        if (font_changed || tones_changed) && !self.snapshot_reading_page_images(storage) {
            if let Some(sheet) = &mut self.reading_settings {
                sheet.failure = failure;
            }
            return false;
        }

        let previous_images = if tones_changed {
            let previous = core::mem::take(&mut self.page_images);
            self.settings.image_tones = target.image_tones;
            let _ = self.sync_page_images(storage);
            if previous.iter().any(|(id, _)| !self.has_page_image(*id)) {
                self.page_images = previous;
                self.settings = current;
                if let Some(sheet) = &mut self.reading_settings {
                    sheet.failure = failure;
                }
                return false;
            }
            Some(previous)
        } else {
            None
        };

        if font_changed {
            // Bound the fallible page snapshot exactly as Apply did: visible
            // images stay drawable, while off-page residents leave room for
            // the transactional reflow.
            if self.map_build.take().is_some() {
                self.pending_decode = Some(DecodeCommand::Cancel { id: self.decode_id });
            }
            self.park_page_images(storage);
            let new_font = Font::Reading(target.font_size);
            let new_geometry = geometry(self.model, new_font);
            let position = self.pager().map(Pager::position);
            let reflowed = position.is_some_and(|position| {
                self.pager_mut().is_some_and(|pager| {
                    pager.reflow(
                        storage,
                        new_geometry.width,
                        new_geometry.height,
                        new_font,
                        position,
                    )
                })
            });
            if !reflowed {
                if let Some(previous) = previous_images {
                    self.page_images = previous;
                }
                self.settings = current;
                if let Some(sheet) = &mut self.reading_settings {
                    sheet.failure = failure;
                }
                return false;
            }
            self.content_width = new_geometry.width;
        }

        self.settings = target;
        if let Some(sheet) = &mut self.reading_settings {
            sheet.draft_font = target.font_size;
            sheet.draft_tones = target.image_tones;
            sheet.failure = ReadingSettingsFailure::None;
        }
        if font_changed || tones_changed {
            self.prefetched_at = None;
            self.backfilled_at = None;
            self.backfill_failed.clear();
            let _ = self.sync_page_images(storage);
        }
        true
    }

    fn apply_reading_settings(&mut self, storage: &mut dyn Storage) -> Outcome {
        let Some((original, draft_font, draft_tones)) = self
            .reading_settings
            .as_ref()
            .map(|sheet| (sheet.original, sheet.draft_font, sheet.draft_tones))
        else {
            return Outcome::Stay(RenderRequest::None);
        };
        let draft = Settings {
            font_size: draft_font,
            image_tones: draft_tones,
            ..self.settings
        };
        if !self.preview_reading_settings(draft, storage, ReadingSettingsFailure::Preview) {
            return Outcome::Stay(RenderRequest::Fast);
        }
        if draft == original {
            self.restore_reading_page_images(storage);
            self.close_reading_settings();
            self.ensure_map_build(storage);
            return Outcome::Stay(RenderRequest::Fast);
        }

        let font_changed = draft.font_size != original.font_size;

        if self.pending_resume.is_none() {
            self.persist_place(storage);
        }
        if font_changed {
            if self.map_build.take().is_some() {
                self.pending_decode = Some(DecodeCommand::Cancel { id: self.decode_id });
            }
            let new_geometry = geometry(self.model, Font::Reading(draft.font_size));
            if matches!(&self.progress_basis, ProgressBasis::Pages(_)) {
                self.progress_basis = ProgressBasis::Unknown;
            }
            self.have_map = false;
            if let Some(ctx) = &mut self.map_ctx {
                ctx.content_width = new_geometry.width;
                ctx.page_height = new_geometry.height;
                ctx.font_size = draft.font_size;
            }
            if let Some(details) = self.menu_details.as_deref_mut() {
                details.page_text.clear();
                details.jump = None;
            }
        }

        self.refresh_reading_progress();
        self.close_reading_settings();
        self.ensure_map_build(storage);
        Outcome::UpdateSettings(draft)
    }

    fn load_contents(
        &mut self,
        toc: Option<crate::book::Toc>,
        release_pager: bool,
        storage: &mut dyn Storage,
        pool: &mut InflatePool,
    ) -> Result<ContentsSheet, &'static str> {
        let position = self.pager().map_or(Position::default(), Pager::position);
        let toc = match toc {
            Some(toc) => toc,
            None => {
                if let Some(pager) = self.pager_mut().filter(|_| release_pager) {
                    pager.release_page_buffers();
                }
                let loaded = crate::book::load_toc(&self.path, storage, pool);
                if release_pager && !self.restore_pager_after_contents(storage) {
                    drop(loaded);
                    let _ = self.restore_pager_after_contents(storage);
                    return Err("Not enough memory for contents");
                }
                let mut toc = loaded.map_err(|error| {
                    if matches!(error, crate::book::EpubError::OutOfMemory) {
                        "Not enough memory for contents"
                    } else {
                        "Couldn't load contents"
                    }
                })?;
                if let Some(pager) = self.pager_mut() {
                    toc::resolve_targets(&mut toc, pager, storage);
                }
                toc
            }
        };
        if toc.is_empty() {
            return Err("No table of contents");
        }
        let current = toc::current_entry(&toc, position);
        Ok(toc::sheet(
            toc,
            current,
            None,
            Some(current),
            self.content_width,
        ))
    }

    fn restore_pager_after_contents(&mut self, storage: &mut dyn Storage) -> bool {
        self.pager_mut()
            .is_none_or(|pager| pager.restore_page_buffers(storage))
    }

    fn close_contents(&mut self) {
        let state = core::mem::replace(&mut self.contents, ContentsState::Closed(None));
        self.contents = match state {
            ContentsState::Menu { toc, .. } => ContentsState::Closed(toc),
            ContentsState::Open(sheet) => ContentsState::Closed(Some(sheet.toc)),
            ContentsState::LoadingDecode
            | ContentsState::OpenDecode(_)
            | ContentsState::MenuDecode { .. }
            | ContentsState::ParkedDecode(_) => ContentsState::ResumingDecode,
            ContentsState::LoadingMap | ContentsState::OpenMap(_) => ContentsState::ResumingMap,
            state @ (ContentsState::Closed(_)
            | ContentsState::ResumingDecode
            | ContentsState::ResumingMap) => state,
        };
    }

    fn jump_to(
        &mut self,
        target: Position,
        page: Option<u32>,
        storage: &mut dyn Storage,
    ) -> RenderRequest {
        let Some(pager) = self.body.pager_mut() else {
            return RenderRequest::None;
        };
        let before = pager.position();
        pager.seek(storage, target);
        if pager.item_count() == 0 {
            pager.seek(storage, before);
            if self.build.is_some() {
                self.pending_resume = Some(target);
            }
            return RenderRequest::Fast;
        }
        self.pending_resume = None;
        let changed = pager.position() != before;
        if changed {
            self.save.note_change();
        }
        if changed || page.is_some() {
            self.note_jump(page);
        }
        let _ = self.sync_page_images(storage);
        if changed {
            RenderRequest::Navigate
        } else {
            RenderRequest::Fast
        }
    }

    fn handle_jump(&mut self, event: Event, storage: &mut dyn Storage) -> Outcome {
        if matches!(
            event,
            Event::Action(InputEvent::Press(Button::Back) | InputEvent::LongPress(Button::Back))
        ) {
            self.close_jump();
            return Outcome::Stay(RenderRequest::Fast);
        }
        if matches!(event, Event::Tick) {
            self.save.mark_due();
            if let Some(retry) = &mut self.decode_retry {
                retry.tick();
            }
            return Outcome::Stay(RenderRequest::None);
        }
        match event {
            Event::PhysicalInput(InputEvent::Press(Button::Up))
            | Event::Action(InputEvent::Press(Button::Up)) => self.adjust_jump(-1),
            Event::PhysicalInput(InputEvent::Press(Button::Down))
            | Event::Action(InputEvent::Press(Button::Down)) => self.adjust_jump(1),
            Event::Action(InputEvent::Press(Button::Left)) => self.adjust_jump(-10),
            Event::Action(InputEvent::Press(Button::Right)) => self.adjust_jump(10),
            Event::Action(InputEvent::Press(Button::Confirm)) => {
                let Some((target, page)) = self.jump_dialog().and_then(JumpDialog::target) else {
                    return Outcome::Stay(RenderRequest::None);
                };
                self.close_jump();
                self.close_contents();
                Outcome::Stay(self.jump_to(target, Some(page), storage))
            }
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn handle_contents(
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
            self.close_contents();
            return Outcome::Stay(RenderRequest::Fast);
        }
        if matches!(event, Event::Tick) {
            self.save.mark_due();
            if let Some(retry) = &mut self.decode_retry {
                retry.tick();
            }
            return Outcome::Stay(RenderRequest::None);
        }

        let has_contents = self.has_contents();
        let menu_item_count = self.menu_item_count();
        let jump_index = usize::from(has_contents);
        let settings_index = jump_index + 1;
        let clean_index = settings_index + 1;
        let state = core::mem::replace(&mut self.contents, ContentsState::Closed(None));
        match state {
            ContentsState::Menu {
                mut selected,
                message,
                toc,
            } => match event {
                Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                    selected = selected.checked_sub(1).unwrap_or(menu_item_count - 1);
                    self.contents = ContentsState::Menu {
                        selected,
                        message,
                        toc,
                    };
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                    selected = (selected + 1) % menu_item_count;
                    self.contents = ContentsState::Menu {
                        selected,
                        message,
                        toc,
                    };
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Confirm)) => {
                    if selected == jump_index {
                        self.contents = ContentsState::Menu {
                            selected,
                            message,
                            toc,
                        };
                        self.open_jump(storage);
                        return Outcome::Stay(RenderRequest::Fast);
                    }
                    if selected == settings_index {
                        self.contents = ContentsState::Closed(toc);
                        self.open_reading_settings();
                        return Outcome::Stay(RenderRequest::Fast);
                    }
                    if selected == clean_index {
                        self.contents = ContentsState::Closed(toc);
                        return Outcome::Stay(RenderRequest::Full);
                    }
                    if !has_contents || selected != 0 {
                        self.contents = ContentsState::Menu {
                            selected,
                            message,
                            toc,
                        };
                        return Outcome::Stay(RenderRequest::None);
                    }
                    if toc.is_none() {
                        // A page map is only a future-open accelerator. Drop it
                        // so the foreground TOC gets the heap, then rebuild it
                        // after the sheet closes.
                        if self.map_build.is_some() {
                            self.pending_decode =
                                Some(DecodeCommand::Cancel { id: self.decode_id });
                            self.contents = ContentsState::LoadingMap;
                            return Outcome::Stay(RenderRequest::None);
                        }
                        if self.build.is_some() {
                            if self.visible_page_images_ready() {
                                self.pending_decode =
                                    Some(DecodeCommand::Cancel { id: self.decode_id });
                            }
                            self.contents = ContentsState::LoadingDecode;
                            return Outcome::Stay(RenderRequest::None);
                        }
                        self.park_page_images(storage);
                    }
                    self.contents = match self.load_contents(toc, false, storage, pool) {
                        Ok(sheet) => ContentsState::Open(sheet),
                        Err(message) => ContentsState::Menu {
                            selected: 0,
                            message: Some(message),
                            toc: None,
                        },
                    };
                    Outcome::Stay(RenderRequest::Fast)
                }
                _ => {
                    self.contents = ContentsState::Menu {
                        selected,
                        message,
                        toc,
                    };
                    Outcome::Stay(RenderRequest::None)
                }
            },
            ContentsState::MenuDecode { mut selected, toc } => match event {
                Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                    selected = selected.checked_sub(1).unwrap_or(menu_item_count - 1);
                    self.contents = ContentsState::MenuDecode { selected, toc };
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                    selected = (selected + 1) % menu_item_count;
                    self.contents = ContentsState::MenuDecode { selected, toc };
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Confirm)) if selected == 0 => {
                    self.contents = match self.load_contents(Some(toc), false, storage, pool) {
                        Ok(sheet) => ContentsState::OpenDecode(sheet),
                        Err(message) => {
                            let _ = self.resume_after_contents(storage, pool);
                            ContentsState::Menu {
                                selected: 0,
                                message: Some(message),
                                toc: None,
                            }
                        }
                    };
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Confirm)) if selected == jump_index => {
                    self.contents = ContentsState::MenuDecode { selected, toc };
                    self.open_jump(storage);
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Confirm)) if selected == settings_index => {
                    self.contents = ContentsState::ParkedDecode(toc);
                    self.open_reading_settings();
                    Outcome::Stay(RenderRequest::Fast)
                }
                Event::Action(InputEvent::Press(Button::Confirm)) if selected == clean_index => {
                    self.contents = ContentsState::ParkedDecode(toc);
                    Outcome::Stay(RenderRequest::Full)
                }
                _ => {
                    self.contents = ContentsState::MenuDecode { selected, toc };
                    Outcome::Stay(RenderRequest::None)
                }
            },
            ContentsState::Open(sheet) => {
                let (sheet, action) = sheet.handle(event, self.content_width);
                match action {
                    SheetAction::Stay(request) => {
                        self.contents = ContentsState::Open(sheet);
                        Outcome::Stay(request)
                    }
                    SheetAction::Jump(target) => {
                        let request = self.jump_to(target, None, storage);
                        self.contents = ContentsState::Closed(Some(sheet.toc));
                        Outcome::Stay(request)
                    }
                }
            }
            ContentsState::OpenDecode(sheet) => {
                let (sheet, action) = sheet.handle(event, self.content_width);
                match action {
                    SheetAction::Stay(request) => {
                        self.contents = ContentsState::OpenDecode(sheet);
                        Outcome::Stay(request)
                    }
                    SheetAction::Jump(target) => {
                        let request = self.jump_to(target, None, storage);
                        drop(sheet);
                        self.contents = ContentsState::ResumingDecode;
                        Outcome::Stay(request)
                    }
                }
            }
            ContentsState::OpenMap(sheet) => {
                let (sheet, action) = sheet.handle(event, self.content_width);
                match action {
                    SheetAction::Stay(request) => {
                        self.contents = ContentsState::OpenMap(sheet);
                        Outcome::Stay(request)
                    }
                    SheetAction::Jump(target) => {
                        let request = self.jump_to(target, None, storage);
                        drop(sheet);
                        self.contents = ContentsState::ResumingMap;
                        Outcome::Stay(request)
                    }
                }
            }
            state @ (ContentsState::LoadingDecode | ContentsState::LoadingMap) => {
                self.contents = state;
                Outcome::Stay(RenderRequest::None)
            }
            state => {
                self.contents = state;
                Outcome::Stay(RenderRequest::None)
            }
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
        if self.reading_settings.is_some() {
            return self.handle_reading_settings(event, storage);
        }
        if self.jump_dialog().is_some() {
            return self.handle_jump(event, storage);
        }
        if self.contents.is_overlay_visible() {
            return self.handle_contents(event, storage, pool);
        }
        if back_pressed && matches!(&self.contents, ContentsState::ParkedDecode(_)) {
            self.close_contents();
            return Outcome::Stay(RenderRequest::Fast);
        }
        if matches!(self.body, ReaderBody::Loading) {
            return if back_pressed {
                Outcome::Pop
            } else {
                Outcome::Stay(RenderRequest::None)
            };
        }
        if let ReaderBody::Notice { retryable, .. } = &self.body {
            return if back_pressed {
                Outcome::Pop
            } else if *retryable
                && matches!(event, Event::Action(InputEvent::Press(Button::Confirm)))
            {
                Outcome::Replace(ActivityKind::Reader {
                    path: self.path.clone(),
                })
            } else {
                Outcome::Stay(RenderRequest::None)
            };
        }
        if self.pager().is_some_and(Pager::errored) {
            return if back_pressed {
                self.exit(storage)
            } else if matches!(event, Event::Action(InputEvent::Press(Button::Confirm))) {
                Outcome::Replace(ActivityKind::Reader {
                    path: self.path.clone(),
                })
            } else {
                Outcome::Stay(RenderRequest::None)
            };
        }
        if matches!(event, Event::Action(InputEvent::Press(Button::Confirm))) {
            self.ensure_cover(storage);
            let state = core::mem::replace(&mut self.contents, ContentsState::Closed(None));
            self.contents = match state {
                ContentsState::Closed(toc) => ContentsState::Menu {
                    selected: 0,
                    message: None,
                    toc,
                },
                ContentsState::ParkedDecode(toc) => ContentsState::MenuDecode { selected: 0, toc },
                state => state,
            };
            return Outcome::Stay(RenderRequest::Fast);
        }
        if !matches!(&self.contents, ContentsState::Closed(_)) {
            return Outcome::Stay(RenderRequest::None);
        }

        let decoding = self.build.is_some();
        let Some(pager) = self.pager_mut() else {
            // A notice screen: only Back does anything (return to the list).
            return if back_pressed {
                Outcome::Pop
            } else {
                Outcome::Stay(RenderRequest::None)
            };
        };

        let (turned, direction) = match event {
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                // Pick up any page the background decode produced silently, then
                // advance only onto a fully-decoded page — never a half-drawn one.
                if pager.at_end() {
                    pager.refresh_tail(storage);
                }
                (
                    pager.advance_if_complete(storage, decoding),
                    Direction::Forward,
                )
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                (pager.prev_page(storage), Direction::Backward)
            }
            // The shell's dwell heartbeat: the user has settled on this page —
            // let the next background slice persist it even while storage is
            // busy with the decode.
            Event::Tick => {
                self.save.mark_due();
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
            self.save.note_change();
            if self.save.turns() >= AUTOSAVE_TURNS {
                self.save.mark_due();
            }
            let _ = self.sync_page_images(storage);
            self.note_page_turn(direction);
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
        if let Some(sheet) = &self.reading_settings {
            if sheet.failed() {
                ButtonLabels {
                    back: Some("Cancel"),
                    confirm: Some("Retry"),
                    left: None,
                    right: None,
                }
            } else {
                ButtonLabels {
                    back: Some("Cancel"),
                    confirm: Some("Apply"),
                    left: Some("Up"),
                    right: Some("Down"),
                }
            }
        } else if let Some(jump) = self.jump_dialog() {
            if jump.is_ready() {
                ButtonLabels {
                    back: Some("Cancel"),
                    confirm: Some("Jump"),
                    left: Some("-10 pages"),
                    right: Some("+10 pages"),
                }
            } else {
                ButtonLabels {
                    back: Some("Back"),
                    confirm: None,
                    left: None,
                    right: None,
                }
            }
        } else if self.contents.is_overlay_visible() {
            ButtonLabels {
                back: Some("Back"),
                confirm: Some("Select"),
                left: Some("Up"),
                right: Some("Down"),
            }
        } else if matches!(self.body, ReaderBody::Loading) {
            ButtonLabels {
                back: Some("Back"),
                confirm: None,
                left: None,
                right: None,
            }
        } else if let ReaderBody::Notice { retryable, .. } = &self.body {
            ButtonLabels {
                back: Some("Back"),
                confirm: retryable.then_some("Retry"),
                left: None,
                right: None,
            }
        } else if self.pager().is_some_and(Pager::errored) {
            ButtonLabels {
                back: Some("Back"),
                confirm: Some("Retry"),
                left: None,
                right: None,
            }
        } else {
            ButtonLabels {
                back: Some("Back"),
                confirm: Some("Menu"),
                left: Some("Prev"),
                right: Some("Next"),
            }
        }
    }

    fn side_buttons(&self) -> SideButtons {
        if self
            .reading_settings
            .as_ref()
            .is_some_and(|sheet| !sheet.failed())
        {
            SideButtons {
                left: Some("-"),
                right: Some("+"),
            }
        } else if self.jump_dialog().is_some_and(JumpDialog::is_ready) {
            SideButtons {
                left: Some("-1 page"),
                right: Some("+1 page"),
            }
        } else {
            SideButtons::NONE
        }
    }

    fn has_background_work(&self) -> bool {
        if self.reading_settings.is_some() || self.contents.owns_foreground() {
            return false;
        }
        self.contents.is_transition()
            || self.build.is_some()
            || self.map_build.is_some()
            || self.wants_prefetch()
            || self.owes_save()
            || self.decode_retry.as_ref().is_some_and(|r| r.due)
            || self.wants_image_backfill()
    }

    fn poll_machines(&mut self, cx: &mut core::task::Context<'_>) -> core::task::Poll<Background> {
        let _ = cx;
        core::task::Poll::Ready(Background::default())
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
        if self.save.is_due() && self.owes_save() {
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

        // Contents owns the decoder's pooled buffers while visible. Stop the
        // decoder cooperatively, load the TOC, then rebuild from its on-card
        // marker after the sheet closes.
        if self.contents.is_transition() && self.build.is_none() {
            let state = core::mem::replace(&mut self.contents, ContentsState::Closed(None));
            let repaint = match state {
                ContentsState::LoadingDecode => {
                    self.park_page_images(storage);
                    self.contents = match self.load_contents(None, true, storage, pool) {
                        Ok(sheet) => ContentsState::OpenDecode(sheet),
                        Err(message) => {
                            let _ = self.resume_after_contents(storage, pool);
                            ContentsState::Menu {
                                selected: 0,
                                message: Some(message),
                                toc: None,
                            }
                        }
                    };
                    true
                }
                ContentsState::LoadingMap => {
                    self.park_page_images(storage);
                    self.contents = match self.load_contents(None, false, storage, pool) {
                        Ok(sheet) => ContentsState::OpenMap(sheet),
                        Err(message) => {
                            self.ensure_map_build(storage);
                            ContentsState::Menu {
                                selected: 0,
                                message: Some(message),
                                toc: None,
                            }
                        }
                    };
                    true
                }
                ContentsState::ResumingDecode => {
                    let repaint = self.resume_after_contents(storage, pool);
                    self.contents = ContentsState::Closed(None);
                    repaint
                }
                ContentsState::ResumingMap => {
                    self.ensure_map_build(storage);
                    self.contents = ContentsState::Closed(None);
                    false
                }
                ContentsState::Closed(_)
                | ContentsState::Menu { .. }
                | ContentsState::Open(_)
                | ContentsState::OpenDecode(_)
                | ContentsState::OpenMap(_)
                | ContentsState::ParkedDecode(_)
                | ContentsState::MenuDecode { .. } => unreachable!(),
            };
            return Background {
                repaint,
                more: self.has_background_work(),
            };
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

        // Phase 4 — the service-owned page-map machine is still running.
        if self.map_build.is_some() {
            return Background {
                repaint: false,
                more: true,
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
        let settings = Settings::default();
        ReaderActivity::open(
            1,
            String::from("/book.txt"),
            DeviceModel::X4,
            &settings,
            None,
            storage,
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
    fn bookmark_stamp_selects_the_restore_target_mode() {
        let position = Position {
            block: structured::section_position(0, 42),
            within: 0,
        };
        for (stamp, expected) in [
            (String::new(), TargetMode::Canonical),
            (
                std::format!("@{}", crate::book::CACHE_FORMAT),
                TargetMode::FastFragment,
            ),
        ] {
            let mut memory = MemStorage::default();
            memory.seed("/book.txt", b"one page");
            memory.seed(
                PROGRESS_PATH,
                std::format!("{position}{stamp} /book.txt\n").as_bytes(),
            );
            let mut storage = SyncEnv::new(memory);
            let reader = open_text(&mut storage);
            assert_eq!(reader.target_mode, expected);
        }
    }

    #[test]
    fn save_state_keeps_dirty_transitions_exclusive_and_compact() {
        let mut save = SaveState::Clean;
        save.note_change();
        assert_eq!(
            save,
            SaveState::Dirty {
                turns: 1,
                phase: SavePhase::Idle
            }
        );

        save.mark_due();
        save.note_change();
        assert_eq!(
            save,
            SaveState::Dirty {
                turns: 2,
                phase: SavePhase::Due
            },
            "another turn must not clear an already-due save"
        );

        save.mark_failed();
        assert!(save.waiting_for_retry());
        save.note_change();
        assert_eq!(
            save,
            SaveState::Dirty {
                turns: 3,
                phase: SavePhase::Idle
            },
            "user activity rearms a failed save without making it urgent"
        );
        save.mark_due();
        assert!(save.is_due());
        save.mark_saved();
        assert_eq!(save, SaveState::Clean);
        assert!(core::mem::size_of::<SaveState>() <= core::mem::size_of::<(u16, bool, bool)>());
    }

    #[test]
    fn failed_progress_save_waits_for_a_tick_then_retries_once() {
        let mut memory = MemStorage::default();
        memory.seed("/book.txt", b"one page");
        let mut storage = SyncEnv::new(memory);
        let mut reader = open_text(&mut storage);
        reader.save.note_change();
        reader.save.mark_due();
        storage.with_sync(|memory, _| memory.fail_next_write = Some(StorageError::Io));

        reader.save_place(&mut storage);

        assert_eq!(reader.save.turns(), 1);
        assert!(!reader.save.is_due());
        assert!(reader.save.waiting_for_retry());
        assert!(!reader.has_background_work(), "a failed save must not spin");

        tick(&mut reader, &mut storage);
        assert!(
            reader.has_background_work(),
            "the heartbeat rearms the save"
        );
        let mut pool = InflatePool::new();
        let _ = reader.run_background(&mut storage, &mut pool);

        assert_eq!(reader.save, SaveState::Clean);
        assert!(
            !reader.has_background_work(),
            "a successful retry is acknowledged"
        );
        storage.with_sync(|memory, _| {
            assert!(memory.files.contains_key(PROGRESS_PATH));
        });
    }

    #[test]
    fn page_map_waits_while_decode_is_paused() {
        let mut memory = MemStorage::default();
        memory.seed("/book.txt", b"one page");
        let mut records = std::vec::Vec::new();
        crate::doc::structured::write_paragraph(&mut records, "cached page", &[], &[], false)
            .unwrap();
        memory.seed(
            "/cache.don",
            std::format!("{} 1 1", crate::book::CACHE_FORMAT).as_bytes(),
        );
        memory.seed(&crate::book::section_file("/cache", 0), &records);
        let mut storage = SyncEnv::new(memory);
        let mut reader = open_text(&mut storage);
        let font = Font::Reading(reader.settings.font_size);
        let dimensions = geometry(DeviceModel::X4, font);
        reader.map_ctx = Some(MapCtx {
            cache_dir: String::from("/cache"),
            marker: String::from("/cache.don"),
            content_width: dimensions.width,
            page_height: dimensions.height,
            font_size: reader.settings.font_size,
        });

        reader.contents = ContentsState::ResumingDecode;
        reader.ensure_map_build(&mut storage);
        assert!(
            reader.map_build.is_none(),
            "a paused decoder does not spawn a partial page map"
        );

        reader.contents = ContentsState::Closed(None);
        reader.ensure_map_build(&mut storage);
        assert!(
            reader.map_build.is_some(),
            "the completed cache can start its page map"
        );
    }
}
