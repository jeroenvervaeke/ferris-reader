//! Prioritized book decoding owned outside the application/activity tree.
//!
//! The firmware keeps this service in its Embassy worker. The UI exchanges
//! [`DecodeCommand`]s and [`DecodeEvent`]s with it; no activity owns or polls a
//! [`Builder`](crate::book::Builder). The emulator drives the same service one
//! bounded slice at a time without channels.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::task::{Context, Poll};

use ferris_hal::{DeviceModel, Storage};

use crate::book::pagemap::{self, MapBuilder, MapKey};
use crate::book::{
    Builder, CachePolicy, EnvFactory, EpubError, OpenOptions, RestoreTarget, RestoreWindow, Step,
    StepState, TargetMode, ZipError,
};
use crate::doc::structured;
use crate::progress::Progress;
use crate::recents::RecentBooks;
use crate::typography::Font;
use crate::ui::METRICS;

/// Reader/service identity. A new reader gets a new id, so late events from a
/// cancelled book cannot mutate its replacement.
pub type DecodeId = u32;

/// Why an EPUB could not be opened or why its running decoder stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeFailure {
    NoStorage,
    Storage,
    OutOfMemory,
    InvalidMimetype,
    Malformed,
    Zip,
}

impl DecodeFailure {
    fn from_error(error: &EpubError) -> Self {
        match error {
            EpubError::Zip(ZipError::Storage(ferris_hal::StorageError::NotAvailable)) => {
                Self::NoStorage
            }
            EpubError::Zip(ZipError::Storage(_)) => Self::Storage,
            EpubError::Zip(_) => Self::Zip,
            EpubError::OutOfMemory => Self::OutOfMemory,
            EpubError::InvalidMimetype => Self::InvalidMimetype,
            EpubError::Malformed => Self::Malformed,
        }
    }
}

/// Temporary target stream produced while the canonical section rebuilds.
pub struct DecodeFragment {
    pub(crate) section: usize,
    pub(crate) start: u64,
    pub(crate) path: String,
}

/// Cache files and metadata established by the service's EPUB open.
pub struct DecodeBook {
    pub(crate) cache_dir: String,
    pub(crate) marker: String,
    pub(crate) fragment: Option<DecodeFragment>,
    pub(crate) meta: crate::book::BookMeta,
    pub(crate) complete: bool,
}

/// Builder facts the reader needs for progress, restore, and diagnostics.
/// It is a value snapshot, never a handle into the worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeProgress {
    pub done: usize,
    pub total: usize,
    pub section_done: u64,
    pub section_total: u64,
    pub image_id: u32,
    pub image_steps: u32,
    pub fragment_complete: bool,
    pub target_decoded: bool,
}

impl DecodeProgress {
    fn from_builder(builder: &Builder, target_section: Option<usize>) -> Self {
        let (done, total) = builder.progress();
        let (section_done, section_total) = builder.section_progress();
        let (image_id, image_steps) = builder.image_debug();
        Self {
            done,
            total,
            section_done,
            section_total,
            image_id,
            image_steps,
            fragment_complete: builder.target_fragment_complete(),
            target_decoded: target_section.is_some_and(|section| builder.is_decoded(section)),
        }
    }
}

/// Page-map parameters. Page maps are background pagination, but their async
/// machine shares the same worker and pool policy as EPUB decoding.
pub struct DecodeMap {
    pub id: DecodeId,
    pub cache_dir: String,
    pub marker: String,
    pub key: MapKey,
    pub body_font: Font,
}

/// Commands sent from the application to the decoder worker.
pub enum DecodeCommand {
    ConfigurePredecode {
        enabled: bool,
    },
    Open {
        id: DecodeId,
        path: String,
        options: OpenOptions,
    },
    BuildMap(DecodeMap),
    Cancel {
        id: DecodeId,
    },
    TargetPageReady {
        id: DecodeId,
    },
    Prioritize {
        path: String,
    },
}

/// One result returned by the worker. Maintenance updates carry no reader
/// payload; they still advance the token and keep power policy informed.
pub enum DecodeUpdate {
    Opened {
        id: DecodeId,
        book: DecodeBook,
        progress: Option<DecodeProgress>,
    },
    Stepped {
        id: DecodeId,
        step: Step,
        before: usize,
        progress: DecodeProgress,
    },
    Failed {
        id: DecodeId,
        failure: DecodeFailure,
        stalled_at: usize,
        alloc_site: u8,
        alloc_size: u32,
    },
    OpenFailed {
        id: DecodeId,
        failure: DecodeFailure,
    },
    Cancelled {
        id: DecodeId,
        map: bool,
    },
    MapReady {
        id: DecodeId,
        available: bool,
    },
    Maintenance,
}

impl DecodeUpdate {
    #[must_use]
    pub fn id(&self) -> Option<DecodeId> {
        match self {
            Self::Opened { id, .. }
            | Self::Stepped { id, .. }
            | Self::Failed { id, .. }
            | Self::OpenFailed { id, .. }
            | Self::Cancelled { id, .. }
            | Self::MapReady { id, .. } => Some(*id),
            Self::Maintenance => None,
        }
    }
}

/// Result envelope used by both the Embassy channel and deterministic host.
pub struct DecodeEvent {
    pub update: DecodeUpdate,
    pub busy: bool,
    pub token: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goal {
    Launch,
    Full,
}

struct MaintenanceRequest {
    path: String,
    goal: Goal,
    priority: bool,
}

struct ReaderRequest {
    id: DecodeId,
    path: String,
    options: OpenOptions,
}

enum Owner {
    Reader(DecodeId),
    Maintenance(MaintenanceRequest),
}

struct EpubJob {
    owner: Owner,
    builder: Builder,
    target_section: Option<usize>,
    revealed: bool,
    goal_met: bool,
}

struct MapJob {
    id: DecodeId,
    cache_dir: String,
    key: MapKey,
    builder: MapBuilder,
}

enum Active {
    Epub(EpubJob),
    Map(MapJob),
}

enum Pending {
    Epub {
        result: Result<Step, EpubError>,
        before: usize,
    },
    Map {
        done: bool,
    },
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelMode {
    Reader,
    Preempt,
    MaintenanceDefer,
    MaintenanceDone,
    MaintenanceDrop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Load,
    RecentLaunch,
    LibraryLaunch,
    RecentFull,
    LibraryFull,
    Done,
}

enum ScanStep {
    Book(String),
    More,
    Done,
}

/// Depth-first library walk retaining only one directory's books plus the
/// outstanding directory frontier.
struct Scanner {
    dirs: Vec<String>,
    books: Vec<String>,
    started: bool,
    failed: bool,
}

impl Scanner {
    fn new() -> Self {
        Self {
            dirs: Vec::new(),
            books: Vec::new(),
            started: false,
            failed: false,
        }
    }

    fn step(&mut self, storage: &mut dyn Storage) -> ScanStep {
        if let Some(path) = self.books.pop() {
            return ScanStep::Book(path);
        }
        if self.failed {
            return ScanStep::Done;
        }
        if !self.started {
            self.started = true;
            if push_string(&mut self.dirs, "/").is_none() {
                self.failed = true;
                return ScanStep::Done;
            }
            return ScanStep::More;
        }
        let Some(dir) = self.dirs.pop() else {
            return ScanStep::Done;
        };
        let at_root = dir == "/";
        let dirs = &mut self.dirs;
        let books = &mut self.books;
        let mut failed = false;
        let read = storage.read_dir(&dir, &mut |entry| {
            if failed
                || entry.name.starts_with('.')
                || (at_root && entry.is_dir && entry.name == "ferris")
                || (!entry.is_dir && !is_epub(entry.name))
            {
                return;
            }
            let Some(path) = child_path(&dir, entry.name) else {
                failed = true;
                return;
            };
            let reserved = if entry.is_dir {
                dirs.try_reserve(1)
            } else {
                books.try_reserve(1)
            };
            if reserved.is_err() {
                failed = true;
            } else if entry.is_dir {
                dirs.push(path);
            } else {
                books.push(path);
            }
        });
        if read.is_err() || failed {
            self.failed = true;
            self.dirs.clear();
            self.books.clear();
            return ScanStep::Done;
        }
        ScanStep::More
    }
}

struct Maintenance {
    enabled: bool,
    pass: Pass,
    recent_index: usize,
    recents: RecentBooks,
    progress: Option<Progress>,
    scanner: Scanner,
    urgent: Option<String>,
    last_urgent_done: Option<String>,
    deferred: Option<MaintenanceRequest>,
}

impl Maintenance {
    fn new() -> Self {
        Self {
            enabled: false,
            pass: Pass::Done,
            recent_index: 0,
            recents: RecentBooks::default(),
            progress: None,
            scanner: Scanner::new(),
            urgent: None,
            last_urgent_done: None,
            deferred: None,
        }
    }

    fn configure(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            self.pass = Pass::Load;
            self.recent_index = 0;
            self.recents = RecentBooks::default();
            self.progress = None;
            self.scanner = Scanner::new();
            self.last_urgent_done = None;
            self.deferred = None;
        } else {
            self.pass = Pass::Done;
            self.urgent = None;
            self.deferred = None;
            self.progress = None;
        }
    }

    fn prioritize(&mut self, path: String) {
        if self.enabled
            && is_epub(&path)
            && self.last_urgent_done.as_deref() != Some(path.as_str())
            && self.urgent.as_deref() != Some(path.as_str())
        {
            self.urgent = Some(path);
        }
    }

    fn has_work(&self) -> bool {
        self.enabled
            && (self.urgent.is_some() || self.deferred.is_some() || self.pass != Pass::Done)
    }

    fn finish(&mut self, request: MaintenanceRequest) {
        if request.priority {
            self.last_urgent_done = Some(request.path);
        }
    }

    fn next(&mut self, storage: &mut dyn Storage) -> Option<MaintenanceRequest> {
        if !self.enabled {
            return None;
        }
        if let Some(path) = self.urgent.take() {
            return Some(MaintenanceRequest {
                path,
                goal: Goal::Launch,
                priority: true,
            });
        }
        if let Some(request) = self.deferred.take() {
            return Some(request);
        }
        match self.pass {
            Pass::Load => {
                self.recents = RecentBooks::load(storage).unwrap_or_default();
                self.progress = Progress::load(storage).ok();
                self.pass = Pass::RecentLaunch;
                self.recent_index = 0;
                None
            }
            Pass::RecentLaunch | Pass::RecentFull => {
                while let Some(path) = self.recents.paths().get(self.recent_index) {
                    self.recent_index += 1;
                    if !is_epub(path) {
                        continue;
                    }
                    let Some(path) = owned(path) else {
                        self.pass = Pass::Done;
                        return None;
                    };
                    return Some(MaintenanceRequest {
                        path,
                        goal: if self.pass == Pass::RecentLaunch {
                            Goal::Launch
                        } else {
                            Goal::Full
                        },
                        priority: false,
                    });
                }
                if self.pass == Pass::RecentLaunch {
                    self.pass = Pass::LibraryLaunch;
                } else {
                    self.pass = Pass::LibraryFull;
                }
                self.scanner = Scanner::new();
                self.recent_index = 0;
                None
            }
            Pass::LibraryLaunch | Pass::LibraryFull => match self.scanner.step(storage) {
                ScanStep::Book(path) => {
                    if self.recents.paths().iter().any(|recent| recent == &path)
                        || (self.pass == Pass::LibraryLaunch
                            && self.last_urgent_done.as_ref() == Some(&path))
                    {
                        return None;
                    }
                    Some(MaintenanceRequest {
                        path,
                        goal: if self.pass == Pass::LibraryLaunch {
                            Goal::Launch
                        } else {
                            Goal::Full
                        },
                        priority: false,
                    })
                }
                ScanStep::More => None,
                ScanStep::Done if self.pass == Pass::LibraryLaunch => {
                    self.pass = Pass::RecentFull;
                    self.recent_index = 0;
                    None
                }
                ScanStep::Done => {
                    self.pass = Pass::Done;
                    self.progress = None;
                    None
                }
            },
            Pass::Done => None,
        }
    }

    fn target(&self, path: &str) -> Option<RestoreTarget> {
        let progress = self.progress.as_ref()?;
        let pos = progress.position_for(path)?;
        let position = structured::split_section_position(pos.block)?;
        let mode = if progress.current_cache_position_for(path).is_some() {
            TargetMode::FastFragment
        } else {
            TargetMode::Canonical
        };
        Some(RestoreTarget { position, mode })
    }
}

/// The decoder worker's complete state. It owns the only active EPUB or page
/// map machine and all maintenance scheduling.
pub struct DecodeService {
    env: Box<dyn EnvFactory>,
    model: DeviceModel,
    maintenance: Maintenance,
    reader: Option<ReaderRequest>,
    map: Option<DecodeMap>,
    active: Option<Active>,
    pending: Option<Pending>,
    cancel: Option<CancelMode>,
    notice: Option<DecodeUpdate>,
    output: Option<DecodeUpdate>,
    token: u64,
}

impl DecodeService {
    #[must_use]
    pub fn new(model: DeviceModel, env: &dyn EnvFactory) -> Self {
        Self {
            env: env.clone_box(),
            model,
            maintenance: Maintenance::new(),
            reader: None,
            map: None,
            active: None,
            pending: None,
            cancel: None,
            notice: None,
            output: None,
            token: 0,
        }
    }

    /// Queue or coalesce one command. Actual cancellation/opening stays inside
    /// the bounded worker step.
    pub fn command(&mut self, command: DecodeCommand) {
        match command {
            DecodeCommand::ConfigurePredecode { enabled } => {
                self.maintenance.configure(enabled);
                if !enabled && self.active_is_maintenance() {
                    self.cancel = Some(CancelMode::MaintenanceDrop);
                }
            }
            DecodeCommand::Open { id, path, options } => {
                self.reader = Some(ReaderRequest { id, path, options });
                self.map = None;
                if let Some(active) = &self.active {
                    self.cancel = Some(match active {
                        Active::Epub(EpubJob {
                            owner: Owner::Maintenance(_),
                            ..
                        }) => CancelMode::MaintenanceDefer,
                        _ => CancelMode::Preempt,
                    });
                }
            }
            DecodeCommand::BuildMap(map) => {
                let id = map.id;
                self.map = Some(map);
                if matches!(&self.active, Some(Active::Epub(job)) if matches!(job.owner, Owner::Maintenance(_)))
                {
                    self.cancel = Some(CancelMode::MaintenanceDefer);
                } else if matches!(&self.active, Some(Active::Map(job)) if job.id != id) {
                    self.cancel = Some(CancelMode::Preempt);
                }
            }
            DecodeCommand::Cancel { id } => {
                if self.reader.as_ref().is_some_and(|request| request.id == id) {
                    self.reader = None;
                    self.notice = Some(DecodeUpdate::Cancelled { id, map: false });
                }
                if self.map.as_ref().is_some_and(|request| request.id == id) {
                    self.map = None;
                    self.notice = Some(DecodeUpdate::Cancelled { id, map: true });
                }
                if self.active_id() == Some(id) {
                    self.cancel = Some(CancelMode::Reader);
                }
            }
            DecodeCommand::TargetPageReady { id } => {
                if let Some(Active::Epub(job)) = &self.active {
                    if matches!(job.owner, Owner::Reader(active) if active == id) {
                        job.builder.target_page_complete();
                    }
                }
            }
            DecodeCommand::Prioritize { path } => {
                self.maintenance.prioritize(path);
                if self.active_is_maintenance() {
                    self.cancel = Some(CancelMode::MaintenanceDefer);
                }
            }
        }
        // Even a stale cancel/page-ready or a deduplicated hint must answer:
        // App marks the worker busy when it publishes a command and only an
        // event can clear that power-policy bit.
        if !self.has_work() {
            self.notice = Some(DecodeUpdate::Maintenance);
        }
    }

    #[must_use]
    pub fn has_work(&self) -> bool {
        self.output.is_some()
            || self.notice.is_some()
            || self.pending.is_some()
            || self.active.is_some()
            || self.reader.is_some()
            || self.map.is_some()
            || self.maintenance.has_work()
    }

    /// Poll at most one active async machine slice.
    pub fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.output.is_some() || self.notice.is_some() || self.pending.is_some() {
            return Poll::Ready(());
        }
        let Some(active) = &mut self.active else {
            return Poll::Ready(());
        };
        if self.cancel.is_some() {
            return match active {
                Active::Epub(job) => match job.builder.poll_cancel(cx) {
                    Poll::Ready(()) => {
                        self.pending = Some(Pending::Cancelled);
                        Poll::Ready(())
                    }
                    Poll::Pending => Poll::Pending,
                },
                Active::Map(_) => {
                    self.pending = Some(Pending::Cancelled);
                    Poll::Ready(())
                }
            };
        }
        match active {
            Active::Epub(job) => {
                let (before, _) = job.builder.progress();
                match job.builder.poll_step(cx) {
                    Poll::Ready(result) => {
                        self.pending = Some(Pending::Epub { result, before });
                        Poll::Ready(())
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
            Active::Map(job) => match job.builder.poll_step(cx) {
                Poll::Ready(state) => {
                    self.pending = Some(Pending::Map {
                        done: state == StepState::Done,
                    });
                    Poll::Ready(())
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }

    /// Apply the polled outcome or perform one storage-owning schedule/open
    /// phase. Call only after [`poll`](Self::poll) returned `Ready`.
    pub fn run(&mut self, storage: &mut dyn Storage, pool: &mut crate::book::InflatePool) {
        if self.output.is_some() {
            return;
        }
        if let Some(notice) = self.notice.take() {
            self.output = Some(notice);
            return;
        }
        if let Some(pending) = self.pending.take() {
            self.apply_pending(pending, storage);
            return;
        }
        if self.active.is_some() {
            return;
        }
        if let Some(request) = self.reader.take() {
            self.open_reader(request, storage, pool);
            return;
        }
        if let Some(request) = self.map.take() {
            self.open_map(request, storage);
            return;
        }
        if let Some(request) = self.maintenance.next(storage) {
            self.open_maintenance(request, storage, pool);
        } else {
            self.output = Some(DecodeUpdate::Maintenance);
        }
    }

    /// Take the one event produced by [`run`](Self::run).
    pub fn take_event(&mut self) -> Option<DecodeEvent> {
        let update = self.output.take()?;
        self.token = self.token.wrapping_add(1);
        Some(DecodeEvent {
            update,
            busy: self.has_work(),
            token: self.token,
        })
    }

    fn apply_pending(&mut self, pending: Pending, storage: &mut dyn Storage) {
        match pending {
            Pending::Cancelled => self.finish_cancel(),
            Pending::Map { done } => {
                if !done {
                    self.output = Some(DecodeUpdate::Maintenance);
                    return;
                }
                let Some(Active::Map(job)) = self.active.take() else {
                    return;
                };
                let available = job.builder.is_complete()
                    && pagemap::save(&job.cache_dir, job.key, job.builder.starts(), storage)
                        .is_ok();
                self.output = Some(DecodeUpdate::MapReady {
                    id: job.id,
                    available,
                });
            }
            Pending::Epub { result, before } => self.apply_epub(result, before),
        }
    }

    fn apply_epub(&mut self, result: Result<Step, EpubError>, before: usize) {
        let Some(Active::Epub(job)) = &mut self.active else {
            return;
        };
        let result = match result {
            Ok(step) => step,
            Err(error) => {
                let owner = self.active.take();
                self.cancel = None;
                match owner {
                    Some(Active::Epub(EpubJob {
                        owner: Owner::Reader(id),
                        ..
                    })) => {
                        self.output = Some(DecodeUpdate::Failed {
                            id,
                            failure: DecodeFailure::from_error(&error),
                            stalled_at: before,
                            alloc_site: crate::book::last_big_alloc_site(),
                            alloc_size: crate::book::last_big_alloc_size(),
                        });
                    }
                    Some(Active::Epub(EpubJob {
                        owner: Owner::Maintenance(request),
                        ..
                    })) => {
                        self.maintenance.finish(request);
                        self.output = Some(DecodeUpdate::Maintenance);
                    }
                    _ => {}
                }
                return;
            }
        };
        job.revealed |= result.revealed;
        let progress = DecodeProgress::from_builder(&job.builder, job.target_section);
        match &mut job.owner {
            Owner::Reader(id) => {
                let id = *id;
                if result.finished {
                    self.active = None;
                }
                self.output = Some(DecodeUpdate::Stepped {
                    id,
                    step: result,
                    before,
                    progress,
                });
            }
            Owner::Maintenance(request) => {
                let warm = match request.goal {
                    Goal::Full => result.finished,
                    Goal::Launch => result.finished || progress.target_decoded || job.revealed,
                };
                if warm {
                    job.goal_met = true;
                }
                if result.finished {
                    let Some(Active::Epub(EpubJob {
                        owner: Owner::Maintenance(request),
                        ..
                    })) = self.active.take()
                    else {
                        return;
                    };
                    self.maintenance.finish(request);
                } else if warm {
                    self.cancel = Some(CancelMode::MaintenanceDone);
                }
                self.output = Some(DecodeUpdate::Maintenance);
            }
        }
    }

    fn finish_cancel(&mut self) {
        let mode = self.cancel.take();
        let active = self.active.take();
        match active {
            Some(Active::Epub(EpubJob {
                owner: Owner::Reader(id),
                ..
            })) => {
                self.output = Some(DecodeUpdate::Cancelled { id, map: false });
            }
            Some(Active::Map(job)) => {
                self.output = Some(DecodeUpdate::Cancelled {
                    id: job.id,
                    map: true,
                });
            }
            Some(Active::Epub(EpubJob {
                owner: Owner::Maintenance(request),
                goal_met,
                ..
            })) => {
                if goal_met || mode == Some(CancelMode::MaintenanceDone) {
                    self.maintenance.finish(request);
                } else if mode != Some(CancelMode::MaintenanceDrop) && self.maintenance.enabled {
                    self.maintenance.deferred = Some(request);
                }
                self.output = Some(DecodeUpdate::Maintenance);
            }
            None => {}
        }
    }

    fn open_reader(
        &mut self,
        request: ReaderRequest,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) {
        let target_section = request.options.target.map(|target| target.position.section);
        match self
            .env
            .open_epub(&request.path, storage, request.options, pool)
        {
            Ok(mut prepared) => {
                let progress = prepared
                    .build
                    .as_ref()
                    .map(|builder| DecodeProgress::from_builder(builder, target_section));
                let complete = prepared.build.is_none();
                let book = DecodeBook {
                    cache_dir: prepared.cache_dir,
                    marker: prepared.marker,
                    fragment: prepared.fragment.map(|fragment| DecodeFragment {
                        section: fragment.section,
                        start: fragment.start,
                        path: fragment.path,
                    }),
                    meta: prepared.meta,
                    complete,
                };
                if let Some(builder) = prepared.build.take() {
                    self.active = Some(Active::Epub(EpubJob {
                        owner: Owner::Reader(request.id),
                        builder,
                        target_section,
                        revealed: false,
                        goal_met: false,
                    }));
                }
                self.output = Some(DecodeUpdate::Opened {
                    id: request.id,
                    book,
                    progress,
                });
            }
            Err(error) => {
                self.output = Some(DecodeUpdate::OpenFailed {
                    id: request.id,
                    failure: DecodeFailure::from_error(&error),
                });
            }
        }
    }

    fn open_map(&mut self, request: DecodeMap, storage: &mut dyn Storage) {
        let save_dir = owned(&request.cache_dir);
        let builder = self.env.map_builder(
            request.cache_dir,
            request.marker,
            u32::from(request.key.content_width),
            u32::from(request.key.page_height),
            request.body_font,
            storage,
        );
        match (save_dir, builder) {
            (Some(cache_dir), Some(builder)) => {
                self.active = Some(Active::Map(MapJob {
                    id: request.id,
                    cache_dir,
                    key: request.key,
                    builder,
                }));
                self.output = Some(DecodeUpdate::Maintenance);
            }
            _ => {
                self.output = Some(DecodeUpdate::MapReady {
                    id: request.id,
                    available: false,
                });
            }
        }
    }

    fn open_maintenance(
        &mut self,
        request: MaintenanceRequest,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) {
        let target = self.maintenance.target(&request.path);
        let target_section = target.map(|target| target.position.section);
        let width = self
            .model
            .geometry()
            .height()
            .saturating_sub(2 * METRICS.margin as u32);
        let opened = self.env.open_epub(
            &request.path,
            storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: width,
                target,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            pool,
        );
        let Ok(mut prepared) = opened else {
            self.maintenance.finish(request);
            self.output = Some(DecodeUpdate::Maintenance);
            return;
        };
        let Some(builder) = prepared.build.take() else {
            self.maintenance.finish(request);
            self.output = Some(DecodeUpdate::Maintenance);
            return;
        };
        let progress = DecodeProgress::from_builder(&builder, target_section);
        let already_warm = request.goal == Goal::Launch
            && (progress.target_decoded || (target_section.is_none() && progress.done > 0));
        self.active = Some(Active::Epub(EpubJob {
            owner: Owner::Maintenance(request),
            builder,
            target_section,
            revealed: false,
            goal_met: already_warm,
        }));
        if already_warm {
            self.cancel = Some(CancelMode::MaintenanceDone);
        }
        self.output = Some(DecodeUpdate::Maintenance);
    }

    fn active_id(&self) -> Option<DecodeId> {
        match &self.active {
            Some(Active::Epub(EpubJob {
                owner: Owner::Reader(id),
                ..
            })) => Some(*id),
            Some(Active::Map(job)) => Some(job.id),
            _ => None,
        }
    }

    fn active_is_maintenance(&self) -> bool {
        matches!(
            &self.active,
            Some(Active::Epub(EpubJob {
                owner: Owner::Maintenance(_),
                ..
            }))
        )
    }
}

pub(crate) fn is_epub(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("epub"))
}

fn owned(value: &str) -> Option<String> {
    let mut out = String::new();
    out.try_reserve_exact(value.len()).ok()?;
    out.push_str(value);
    Some(out)
}

fn push_string(target: &mut Vec<String>, value: &str) -> Option<()> {
    let value = owned(value)?;
    target.try_reserve(1).ok()?;
    target.push(value);
    Some(())
}

fn child_path(dir: &str, name: &str) -> Option<String> {
    let prefix = if dir == "/" {
        1
    } else {
        dir.len().checked_add(1)?
    };
    let len = prefix.checked_add(name.len())?;
    let mut path = String::new();
    path.try_reserve_exact(len).ok()?;
    if dir != "/" {
        path.push_str(dir);
    }
    path.push('/');
    path.push_str(name);
    Some(path)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::book::{InflatePool, SyncEnv};
    use crate::test_support::MemStorage;

    fn next(maintenance: &mut Maintenance, storage: &mut dyn Storage) -> MaintenanceRequest {
        for _ in 0..64 {
            if let Some(request) = maintenance.next(storage) {
                return request;
            }
        }
        panic!("maintenance schedule made no progress")
    }

    fn storage_with_recents() -> MemStorage {
        let mut storage = MemStorage::default();
        storage.seed("/recent-first.epub", b"first");
        storage.seed("/recent-second.epub", b"second");
        storage.seed("/library.epub", b"library");
        let mut recents = RecentBooks::default();
        recents.record("/recent-second.epub");
        recents.record("/recent-first.epub");
        recents.save(&mut storage).expect("save recents");
        storage
    }

    #[test]
    fn selected_book_precedes_recent_books_in_mru_order() {
        let mut storage = storage_with_recents();
        storage.seed("/selected.epub", b"selected");
        let mut maintenance = Maintenance::new();
        maintenance.configure(true);
        maintenance.prioritize(String::from("/selected.epub"));

        let selected = next(&mut maintenance, &mut storage);
        assert_eq!(selected.path, "/selected.epub");
        assert_eq!(selected.goal, Goal::Launch);
        assert!(selected.priority);
        maintenance.finish(selected);

        let first = next(&mut maintenance, &mut storage);
        let second = next(&mut maintenance, &mut storage);
        assert_eq!(first.path, "/recent-first.epub");
        assert_eq!(second.path, "/recent-second.epub");
        assert_eq!(first.goal, Goal::Launch);
        assert_eq!(second.goal, Goal::Launch);
    }

    #[test]
    fn every_launch_pass_finishes_before_full_book_decoding() {
        let mut storage = storage_with_recents();
        let mut maintenance = Maintenance::new();
        maintenance.configure(true);

        let first = next(&mut maintenance, &mut storage);
        let second = next(&mut maintenance, &mut storage);
        let library = next(&mut maintenance, &mut storage);
        let first_full = next(&mut maintenance, &mut storage);

        assert_eq!(first.path, "/recent-first.epub");
        assert_eq!(second.path, "/recent-second.epub");
        assert_eq!(library.path, "/library.epub");
        assert_eq!(first.goal, Goal::Launch);
        assert_eq!(second.goal, Goal::Launch);
        assert_eq!(library.goal, Goal::Launch);
        assert_eq!(first_full.path, "/recent-first.epub");
        assert_eq!(first_full.goal, Goal::Full);
    }

    #[test]
    fn reader_open_is_scheduled_before_maintenance() {
        let storage = storage_with_recents();
        let mut storage = SyncEnv::new(storage);
        let env = storage.clone();
        let mut decoder = DecodeService::new(DeviceModel::X3, &env);
        decoder.command(DecodeCommand::ConfigurePredecode { enabled: true });
        decoder.command(DecodeCommand::Prioritize {
            path: String::from("/library.epub"),
        });
        decoder.command(DecodeCommand::Open {
            id: 7,
            path: String::from("/missing.epub"),
            options: OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
        });

        decoder.run(&mut storage, &mut InflatePool::new());
        let event = decoder.take_event().expect("reader result");
        assert!(matches!(
            event.update,
            DecodeUpdate::OpenFailed { id: 7, .. }
        ));
        assert!(event.busy, "maintenance remains queued after reader open");
    }

    #[test]
    fn stale_commands_acknowledge_idle_to_the_app() {
        let mut storage = SyncEnv::new(MemStorage::default());
        let env = storage.clone();
        let mut decoder = DecodeService::new(DeviceModel::X3, &env);
        decoder.command(DecodeCommand::TargetPageReady { id: 99 });
        assert!(decoder.has_work());
        decoder.run(&mut storage, &mut InflatePool::new());
        let event = decoder.take_event().expect("idle acknowledgement");
        assert!(matches!(event.update, DecodeUpdate::Maintenance));
        assert!(!event.busy);
    }
}
