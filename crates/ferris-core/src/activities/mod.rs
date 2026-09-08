//! Built-in activities (library browser, reader, settings, and network flows
//! to come), added as the project grows.
//!
//! Activities are dispatched through the closed [`ActivityState`] enum
//! instead of `Box<dyn Activity>`: navigation is then allocation-free with a
//! statically bounded stack — heap fragmentation from screen churn is the
//! C++ firmware's #1 documented crash cause, and this design makes it
//! unrepresentable. If a future activity carries large state (the reader),
//! `Box` that one variant rather than reverting to trait objects.

mod about;
mod boot;
mod gray_card;
mod home;
mod library;
mod reader;
mod recent_books;
mod remap;
mod set_clock;
mod settings;

use alloc::boxed::Box;

use ferris_hal::{Clock, DeviceModel, Storage};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome};
use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::settings::Settings;

pub use about::AboutActivity;
pub use boot::BootActivity;
pub use gray_card::GrayCardActivity;
pub use home::HomeActivity;
pub use library::LibraryActivity;
pub use reader::ReaderActivity;
pub use recent_books::RecentBooksActivity;
pub use remap::ButtonRemapActivity;
pub use set_clock::SetClockActivity;
pub use settings::SettingsActivity;

/// A live activity on the stack. One variant per [`ActivityKind`]. The
/// reader is boxed: it carries a page-window buffer and offset bookkeeping,
/// so keeping it behind a `Box` stops that bulk from widening every other
/// (small) variant — exactly the "box the large variant" note this module's
/// header calls for.
pub enum ActivityState {
    Boot(BootActivity),
    Home(HomeActivity),
    Library(LibraryActivity),
    RecentBooks(RecentBooksActivity),
    Settings(SettingsActivity),
    ButtonRemap(ButtonRemapActivity),
    About(AboutActivity),
    GrayCard(GrayCardActivity),
    SetClock(SetClockActivity),
    Reader(Box<ReaderActivity>),
}

impl ActivityState {
    /// Construct an activity by kind — the single place navigation targets
    /// are wired up. `model` fixes device geometry for screens that lay out
    /// against it at construction (the reader); `settings` is the app's live
    /// copy, for activities that display or edit it; `storage` lets
    /// browse/recents/reader screens read their content on entry.
    #[allow(clippy::too_many_arguments)] // construction wiring, one site
    pub fn create(
        kind: ActivityKind,
        decode_id: crate::decoder::DecodeId,
        model: DeviceModel,
        settings: &Settings,
        clock: Option<Clock>,
        storage: &mut dyn Storage,
        _pool: &mut crate::book::InflatePool,
        _env: &dyn crate::book::EnvFactory,
    ) -> Self {
        match kind {
            ActivityKind::Boot => ActivityState::Boot(BootActivity),
            ActivityKind::Home => ActivityState::Home(HomeActivity::new(storage)),
            ActivityKind::Library => ActivityState::Library(LibraryActivity::new(storage)),
            ActivityKind::RecentBooks => ActivityState::RecentBooks(RecentBooksActivity::new(
                storage,
                settings.predecode_books && !settings.disable_cache,
            )),
            ActivityKind::Settings => {
                ActivityState::Settings(SettingsActivity::new(*settings, model, clock))
            }
            ActivityKind::DeveloperSettings => {
                ActivityState::Settings(SettingsActivity::developer(*settings, model, clock))
            }
            ActivityKind::ButtonRemap => {
                ActivityState::ButtonRemap(ButtonRemapActivity::new(*settings))
            }
            ActivityKind::About => ActivityState::About(AboutActivity),
            ActivityKind::GrayCard => ActivityState::GrayCard(GrayCardActivity),
            ActivityKind::SetClock => ActivityState::SetClock(SetClockActivity::new(clock)),
            ActivityKind::Reader { path } => ActivityState::Reader(Box::new(ReaderActivity::open(
                decode_id, path, model, settings, None, storage,
            ))),
        }
    }

    fn as_dyn(&self) -> &dyn Activity {
        match self {
            ActivityState::Boot(a) => a,
            ActivityState::Home(a) => a,
            ActivityState::Library(a) => a,
            ActivityState::RecentBooks(a) => a,
            ActivityState::Settings(a) => a,
            ActivityState::ButtonRemap(a) => a,
            ActivityState::About(a) => a,
            ActivityState::GrayCard(a) => a,
            ActivityState::SetClock(a) => a,
            ActivityState::Reader(a) => a.as_ref(),
        }
    }

    fn as_dyn_mut(&mut self) -> &mut dyn Activity {
        match self {
            ActivityState::Boot(a) => a,
            ActivityState::Home(a) => a,
            ActivityState::Library(a) => a,
            ActivityState::RecentBooks(a) => a,
            ActivityState::Settings(a) => a,
            ActivityState::ButtonRemap(a) => a,
            ActivityState::About(a) => a,
            ActivityState::GrayCard(a) => a,
            ActivityState::SetClock(a) => a,
            ActivityState::Reader(a) => a.as_mut(),
        }
    }

    pub fn name(&self) -> &'static str {
        self.as_dyn().name()
    }

    /// The data-free discriminant of this live activity (see
    /// [`ActivityTag`](crate::activity::ActivityTag)).
    pub fn tag(&self) -> crate::activity::ActivityTag {
        use crate::activity::ActivityTag;
        match self {
            ActivityState::Boot(_) => ActivityTag::Boot,
            ActivityState::Home(_) => ActivityTag::Home,
            ActivityState::Library(_) => ActivityTag::Library,
            ActivityState::RecentBooks(_) => ActivityTag::RecentBooks,
            // Distinguishes the main and developer pages, like `name()`.
            ActivityState::Settings(a) => a.tag(),
            ActivityState::ButtonRemap(_) => ActivityTag::ButtonRemap,
            ActivityState::About(_) => ActivityTag::About,
            ActivityState::GrayCard(_) => ActivityTag::GrayCard,
            ActivityState::SetClock(_) => ActivityTag::SetClock,
            ActivityState::Reader(_) => ActivityTag::Reader,
        }
    }

    pub fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        self.as_dyn_mut().on_event(ctx, event)
    }

    pub fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        self.as_dyn().scene(ctx)
    }

    pub fn button_labels(&self) -> ButtonLabels {
        self.as_dyn().button_labels()
    }

    pub fn side_buttons(&self) -> crate::activity::SideButtons {
        self.as_dyn().side_buttons()
    }

    pub fn book_hint(&self) -> Option<&str> {
        self.as_dyn().book_hint()
    }

    pub fn has_background_work(&self) -> bool {
        self.as_dyn().has_background_work()
    }

    pub(crate) fn benchmark_cache_ready(&self) -> Option<bool> {
        match self {
            ActivityState::Reader(reader) => reader.benchmark_cache_ready(),
            _ => None,
        }
    }

    pub(crate) fn reader_contents_state(&self) -> Option<crate::app::ReaderContentsState> {
        match self {
            ActivityState::Reader(reader) => Some(reader.contents_state()),
            _ => None,
        }
    }

    pub(crate) fn benchmark_decode_active(&self) -> bool {
        matches!(self, ActivityState::Reader(reader) if reader.decode_active())
    }

    pub(crate) fn reader_text_antialias(&self) -> Option<bool> {
        match self {
            ActivityState::Reader(reader) => Some(reader.text_antialias()),
            _ => None,
        }
    }

    pub(crate) fn park_contents_for_benchmark(&mut self) -> bool {
        match self {
            ActivityState::Reader(reader) => reader.park_contents_for_benchmark(),
            _ => false,
        }
    }

    pub fn poll_machines(
        &mut self,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<crate::activity::Background> {
        self.as_dyn_mut().poll_machines(cx)
    }

    pub fn run_background(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) -> crate::activity::Background {
        self.as_dyn_mut().run_background(storage, pool)
    }

    /// Propagate a settings change committed by a child activity, so this
    /// screen's copy is current when it repaints after the child pops.
    pub fn on_settings_changed(&mut self, settings: Settings) {
        if let ActivityState::Settings(a) = self {
            a.on_settings_changed(settings);
        }
    }

    /// Propagate a clock set by the setter, so the revealed Settings screen's
    /// "Set clock" row shows the new time rather than its opening snapshot.
    pub fn on_clock_changed(&mut self, clock: Clock) {
        if let ActivityState::Settings(a) = self {
            a.on_clock_changed(clock);
        }
    }

    /// Refresh storage-backed state when navigation reveals an existing parent.
    pub fn on_revealed(&mut self, storage: &mut dyn Storage) {
        match self {
            ActivityState::Home(a) => a.reload(storage),
            ActivityState::RecentBooks(a) => a.reload(storage),
            _ => {}
        }
    }
}
