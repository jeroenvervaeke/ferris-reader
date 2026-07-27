//! The activity model: one screen = one activity, arranged in a stack.
//!
//! A classic enter / update / exit lifecycle, but as a pure state machine:
//! activities receive [`Event`]s and answer with an [`Outcome`]. No activity
//! ever touches hardware or time directly.

use alloc::string::String;

use ferris_hal::{BatteryReading, Clock, DeviceModel, InputEvent, Storage};

use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::settings::Settings;

/// Per-event context handed to an activity: immutable device facts plus the
/// user-visible file store. It carries a `&mut dyn Storage`, so it is
/// neither `Copy` nor `'static` — the app builds a fresh `Ctx` for each
/// event and render rather than holding one. Capabilities are derived from
/// the model ([`DeviceModel::caps`]), never stored, so a contradictory
/// pairing cannot exist.
pub struct Ctx<'a> {
    pub model: DeviceModel,
    /// The SD card / emulated host directory. Event handlers browse and
    /// persist through this; `render` must not touch it (renders stay a
    /// pure function of activity state).
    pub storage: &'a mut dyn Storage,
    /// The session-lifetime DEFLATE window pool. Lives beside the storage in
    /// the shell's decode env (#41); the shell derives both from one held
    /// guard for the duration of the call.
    pub pool: &'a mut crate::book::InflatePool,
    /// The erased decode env — what machine construction captures so build
    /// futures can reach storage on their own later (see
    /// [`crate::book::EnvFactory`]).
    pub env: &'a dyn crate::book::EnvFactory,
}

/// Events the shell delivers to the app. Configurable front input is remapped
/// exactly once at the app boundary into an [`Event::Action`]; controls that
/// depend on hardware position remain [`Event::PhysicalInput`]. Internal
/// automation emits `Action` directly and therefore cannot be changed by user
/// mappings.
/// [`Event::Battery`], [`Event::Clock`], and [`Event::ClockWritten`] are
/// ambient shell state handled by [`crate::App`] and never reach an activity.
/// Sleep requests and physical Power short-presses are likewise app-owned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A hardware-position event from a driver, emulator, or serial injection.
    PhysicalInput(InputEvent),
    /// An already-logical action, either mapped by the app or emitted by
    /// internal benchmark choreography.
    Action(InputEvent),
    /// Coarse heartbeat from the shell (e.g. boot splash timeout). The shell
    /// decides *when* ticks happen; activities only decide what they mean.
    /// This keeps time out of the core so tests stay deterministic.
    Tick,
    /// The shell's configured inactivity deadline elapsed. This only enters
    /// sleep; waking remains a physical Power press.
    InactivityTimeout,
    /// Latest fuel-gauge sample, polled by the shell (firmware BQ27220 task /
    /// emulator). The app stores it for the battery indicator; it does not
    /// repaint on its own (see [`crate::App::set_battery`]).
    Battery(BatteryReading),
    /// Latest wall-clock reading, polled by the shell (firmware DS3231 task /
    /// emulator host clock). The app stores it for the clock indicator and,
    /// unlike battery, repaints on a minute rollover — a *quiet* refresh that
    /// presents but doesn't feed the escalation (see [`crate::App::set_clock`]).
    Clock(Clock),
    /// The shell successfully wrote this user-set value to the RTC. Matching
    /// the value prevents an older completion from clearing a newer request.
    ClockWritten(Clock),
}

impl From<InputEvent> for Event {
    fn from(event: InputEvent) -> Self {
        Event::PhysicalInput(event)
    }
}

/// Which activity to construct when navigating. A closed enum (rather than a
/// dynamic registry) keeps navigation exhaustively checkable.
///
/// Not `Copy`: [`ActivityKind::Reader`] carries the book path it opens, which
/// is how navigation passes data to a constructed activity (all other
/// variants are dataless).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityKind {
    Boot,
    Home,
    /// The file browser over the storage medium.
    Library,
    /// The recently-opened-books list.
    RecentBooks,
    Settings,
    DeveloperSettings,
    /// Front-button remap wizard (raw physical input, like the C++
    /// `ButtonRemapActivity`).
    ButtonRemap,
    About,
    /// The grayscale test card — four labelled tone bands driving the 4-level
    /// grayscale pipeline. Reached from the serial debug channel (`gray`) and
    /// the emulator API, not from any menu.
    GrayCard,
    /// The wall-clock setter (RTC-capable models only), reached from Settings.
    SetClock,
    /// The TXT reader, opened on the book at this absolute path.
    Reader {
        path: String,
    },
}

/// Result of handling an event: either stay (with an optional screen
/// update), or navigate. Navigation always repaints with a *counting* Fast
/// (see [`RenderRequest::Navigate`]) — cheap per step, but feeding the
/// ghost-clearing streak so the periodic full flash still fires. That policy
/// is structural here, not something each activity re-decides.
///
/// Not `Copy` because [`Outcome::Push`] can carry an owned book path (see
/// [`ActivityKind`]); it is moved through `App::handle_event`, never copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Stay on this activity, updating the screen as requested
    /// (`Stay(RenderRequest::None)` = event consumed, nothing to redraw).
    Stay(RenderRequest),
    /// Push a child activity (Back pops it).
    Push(ActivityKind),
    /// Pop back to the parent activity.
    Pop,
    /// Replace this activity (no way back), e.g. boot -> home.
    Replace(ActivityKind),
    /// Stay, and commit new settings (the app stores them, flags them for
    /// the shell to persist, and repaints fast). Emitted only on an actual
    /// value change, so persistence is naturally change-guarded.
    UpdateSettings(Settings),
    /// Commit new settings and pop back to the parent in one step — how the
    /// remap wizard finishes (the C++ one saves and `finish()`es together).
    UpdateSettingsAndPop(Settings),
    /// Set the wall clock and pop back to the parent — how the clock setter
    /// finishes. The app updates the indicator immediately and hands the value
    /// to the shell to write to the RTC (see
    /// [`crate::App::pending_clock_write`]).
    SetClockAndPop(Clock),
}

/// Result of one bounded slice of background work (see
/// [`Activity::run_background`]): whether the screen should repaint (new content
/// appeared) and whether more work remains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Background {
    pub repaint: bool,
    pub more: bool,
}

/// How the screen should update after an event that stays on-screen.
///
/// There is deliberately no `Half` variant: the scrub waveform is a
/// panel-internal concern (e.g. the X3's wake transition — see the firmware
/// panel driver), never something a screen requests. Activities can only
/// ask for a fast differential or a full flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderRequest {
    None,
    /// A quiet, in-place Fast update (a cursor/highlight move, a value cycle).
    /// Presents a Fast differential but does **not** count toward the
    /// ghost-clearing streak (see [`RefreshPolicy`](crate::refresh)) — a run of
    /// cursor moves never triggers a full-screen flash.
    Fast,
    /// A content navigation *within* one activity that swaps most of the screen
    /// — a reader page turn, a Library directory change. Presents a Fast but
    /// **counts** toward the streak, exactly like an activity change: it accrues
    /// real ghosting, so it earns its share of the periodic full flash.
    Navigate,
    /// Full flash (e.g. a screen decides it accumulated too much ghosting).
    Full,
}

/// Labels for the bottom button-sheet, per *logical role*. The app places
/// each label on the
/// physical button currently holding that role, so the sheet always tells
/// the truth under any remap. `None` renders as a short unlabeled stub tab;
/// all-`None` (the boot splash) draws no sheet at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ButtonLabels {
    pub back: Option<&'static str>,
    pub confirm: Option<&'static str>,
    pub left: Option<&'static str>,
    pub right: Option<&'static str>,
}

impl ButtonLabels {
    pub const NONE: ButtonLabels = ButtonLabels {
        back: None,
        confirm: None,
        left: None,
        right: None,
    };
}

/// Labels for the on-screen side-button tabs — the `-`/`+` affordances the app
/// draws flush against the left and right screen edges, level with the physical
/// side (Up/Down) buttons. A screen opts in by returning non-`None` sides from
/// [`Activity::side_buttons`]; each side is independently optional, and the text
/// is whatever the screen wants. All-`None` (the default) draws nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SideButtons {
    pub left: Option<&'static str>,
    pub right: Option<&'static str>,
}

impl SideButtons {
    pub const NONE: SideButtons = SideButtons {
        left: None,
        right: None,
    };
}

/// One screen of UI.
pub trait Activity {
    /// Stable name, used by tests and debug overlays.
    fn name(&self) -> &'static str;

    /// Handle one event. `ctx` carries the file store (`ctx.storage`) for
    /// screens that browse or persist there — most screens ignore it.
    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome;

    /// Build the screen body as a [`Widget`] tree. A pure function of the
    /// activity's current state and the render context `ctx` (device model +
    /// logical screen size) — no framebuffer, no storage — so a screen's layout
    /// logic is testable data ([`crate::layout`]). The app lays the body into the
    /// area above the button sheet and appends the sheet chrome itself, so a
    /// screen no longer reserves the bottom `ui::METRICS.sheet_height` pixels by
    /// hand.
    fn scene(&self, ctx: RenderCtx) -> Widget<'_>;

    /// Button-sheet labels for this screen, by logical role.
    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels::NONE
    }

    /// Side-button tab labels for this screen (the `-`/`+` edge affordances).
    /// Default: none — the app draws side buttons only for screens that opt in
    /// (the clock setter).
    fn side_buttons(&self) -> SideButtons {
        SideButtons::NONE
    }

    /// Whether this activity has resumable background work pending — the shell
    /// polls this to decide whether to spend idle time on [`run_background`].
    ///
    /// [`run_background`]: Activity::run_background
    fn has_background_work(&self) -> bool {
        false
    }

    /// Advance background work by one bounded slice (kept short so the UI stays
    /// responsive between slices). The shell calls this during idle time — it is
    /// *not* an event, so it never flows through the activity state machine or
    /// carries time into the core. Only the reader implements it (streaming an
    /// EPUB's block cache while the user reads).
    fn run_background(
        &mut self,
        _storage: &mut dyn Storage,
        _pool: &mut crate::book::InflatePool,
    ) -> Background {
        Background::default()
    }

    /// Advance the activity's decode machines by one poll — **no storage or
    /// pool**: machines carry their env, so the shell calls this outside any
    /// storage borrow (the host: a noop waker outside the env's `RefCell`;
    /// the firmware: the decode task, under a short App lock, with a real
    /// waker). Outcomes needing storage (landing the first page, persisting
    /// the map) are stashed and applied by the next
    /// [`run_background`](Activity::run_background) call.
    fn poll_machines(&mut self, _cx: &mut core::task::Context<'_>) -> core::task::Poll<Background> {
        core::task::Poll::Ready(Background::default())
    }
}
