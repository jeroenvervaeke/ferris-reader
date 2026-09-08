//! The application state machine: an activity stack plus render policy.
//!
//! `App` is fully synchronous and deterministic. Shells feed it an
//! [`Event`], then present the frame: [`App::render_if_needed`] renders and
//! pushes to an [`EinkPanel`] (which may await real hardware busy waits);
//! headless tests can also inspect state between the two steps.
//!
//! The stack is a root activity plus a fixed-capacity overlay `Vec` — never
//! empty *by construction* (no runtime "stack never empty" checks), and
//! navigation never touches the heap (see the `activities` module docs for
//! why that matters on this hardware).

use alloc::{string::String, vec::Vec};
use core::{fmt::Write as _, marker::PhantomData};

use ferris_hal::{
    BatteryReading, BusyHook, Button, Clock, DeviceModel, EinkPanel, GrayPlane, InputEvent,
    RefreshMode, Storage,
};

use crate::activities::{ActivityState, ReaderActivity};
use crate::activity::{ActivityKind, Ctx, Event, Outcome, RenderRequest};
use crate::decoder::{DecodeCommand, DecodeEvent, DecodeId};
use crate::doc::Position;
use crate::framebuffer::{FrameBuffer, Rotation};
use crate::layout::{ElementSink, Rect};
use crate::refresh::RefreshPolicy;
use crate::render::{execute_with_text_aa, Dimensions, Element, RenderCtx};
use crate::settings::Settings;
use crate::typography::Font;
use crate::ui::METRICS;

/// Deepest legal activity nesting (root + overlays). The deepest real flow
/// is ~4 (home -> reader -> menu -> sub-dialog); 8 leaves
/// headroom and turns a runaway push loop into a visible dropped navigation
/// instead of memory growth.
pub const MAX_STACK_DEPTH: usize = 8;
const OVERLAY_DEPTH: usize = MAX_STACK_DEPTH - 1;

/// What is ready on the restored reader page represented by the current app
/// scene. The shell samples this only after `render_if_needed` returns, making
/// it a description of pixels already on glass rather than pending app state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderPageState {
    /// The saved position has landed (the restore banner alone is not enough).
    pub restored: bool,
    /// At least one reading-face text element is on the page.
    pub text_present: bool,
    /// Visible image elements on this page.
    pub images: u16,
    /// Visible images still rendered as placeholders.
    pub missing_images: u16,
}

/// Reader overlay state exposed for the serial device Contents benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderContentsState {
    Closed,
    Menu,
    Loading,
    Open,
    Resuming,
}

impl ReaderPageState {
    /// TTFR-readable boundary: restored page text has reached the display.
    #[must_use]
    pub const fn readable(self) -> bool {
        self.restored && self.text_present
    }

    /// TTFR-complete boundary: readable plus every visible image has pixels.
    #[must_use]
    pub const fn complete(self) -> bool {
        self.readable() && self.missing_images == 0
    }
}

/// A prepared presentation whose framebuffer contains its BW base. The
/// variants make the grayscale path explicit without allocating another
/// 52-KB frame.
pub enum PreparedPresent {
    Bw(BwPresent),
    Gray(GrayPresent<GrayBaseReady>),
}

#[derive(Clone, Copy)]
struct PresentState {
    mode: RefreshMode,
    clean: bool,
    gray: bool,
    text_antialias: bool,
    reader_page: Option<ReaderPageState>,
    images_drawn: bool,
    base_hash: u32,
}

/// A BW-only presentation ready for its one hardware push.
pub struct BwPresent(PresentState);

/// A grayscale presentation at phase `S`. Marker states expose only the next
/// legal operation, so base/LSB/MSB/refresh/rebase cannot be reordered.
pub struct GrayPresent<S> {
    state: PresentState,
    phase: PhantomData<S>,
}

pub struct GrayBaseReady;
pub struct RenderGrayLsb;
pub struct GrayLsbReady;
pub struct RenderGrayMsb;
pub struct GrayMsbReady;
pub struct RefreshGray;
pub struct RenderGrayRebase;
pub struct GrayRebaseReady;

/// Successful hardware completion waiting for the short App-state commit.
pub struct PresentCommit(PresentState);

impl PreparedPresent {
    #[must_use]
    pub fn mode(&self) -> RefreshMode {
        match self {
            Self::Bw(job) => job.0.mode,
            Self::Gray(job) => job.state.mode,
        }
    }
}

impl PresentState {
    fn gray<S>(self) -> GrayPresent<S> {
        GrayPresent {
            state: self,
            phase: PhantomData,
        }
    }

    async fn push_base<P: EinkPanel>(
        &self,
        fb: &FrameBuffer,
        panel: &mut P,
    ) -> Result<(), P::Error> {
        if let Some(frame) = fb.packed() {
            if self.clean {
                panel.clean_frame(frame).await?;
            } else {
                panel.push_frame(frame, self.mode).await?;
            }
        }
        Ok(())
    }

    async fn push_base_overlapping<P: EinkPanel>(
        &self,
        fb: &FrameBuffer,
        panel: &mut P,
        overlap: BusyHook<'_>,
    ) -> Result<(), P::Error> {
        if let Some(frame) = fb.packed() {
            if self.clean {
                panel.clean_frame_overlapping(frame, overlap).await?;
            } else {
                panel
                    .push_frame_overlapping(frame, self.mode, overlap)
                    .await?;
            }
        } else {
            overlap();
        }
        Ok(())
    }
}

impl BwPresent {
    pub async fn push<P: EinkPanel>(
        self,
        fb: &FrameBuffer,
        panel: &mut P,
    ) -> Result<PresentCommit, P::Error> {
        self.0.push_base(fb, panel).await?;
        Ok(PresentCommit(self.0))
    }

    pub async fn push_overlapping<P: EinkPanel>(
        self,
        fb: &FrameBuffer,
        panel: &mut P,
        overlap: BusyHook<'_>,
    ) -> Result<PresentCommit, P::Error> {
        self.0.push_base_overlapping(fb, panel, overlap).await?;
        Ok(PresentCommit(self.0))
    }
}

impl GrayPresent<GrayBaseReady> {
    pub async fn push_base<P: EinkPanel>(
        self,
        fb: &FrameBuffer,
        panel: &mut P,
    ) -> Result<GrayPresent<RenderGrayLsb>, P::Error> {
        self.state.push_base(fb, panel).await?;
        Ok(self.state.gray())
    }

    pub async fn push_base_overlapping<P: EinkPanel>(
        self,
        fb: &FrameBuffer,
        panel: &mut P,
        overlap: BusyHook<'_>,
    ) -> Result<GrayPresent<RenderGrayLsb>, P::Error> {
        self.state.push_base_overlapping(fb, panel, overlap).await?;
        Ok(self.state.gray())
    }
}

impl GrayPresent<GrayLsbReady> {
    pub async fn push_lsb<P: EinkPanel>(
        self,
        fb: &FrameBuffer,
        panel: &mut P,
    ) -> Result<GrayPresent<RenderGrayMsb>, P::Error> {
        if let Some(frame) = fb.packed() {
            panel.push_gray_plane(GrayPlane::Lsb, frame).await?;
        }
        Ok(self.state.gray())
    }
}

impl GrayPresent<GrayMsbReady> {
    pub async fn push_msb<P: EinkPanel>(
        self,
        fb: &FrameBuffer,
        panel: &mut P,
    ) -> Result<GrayPresent<RefreshGray>, P::Error> {
        if let Some(frame) = fb.packed() {
            panel.push_gray_plane(GrayPlane::Msb, frame).await?;
        }
        Ok(self.state.gray())
    }
}

impl GrayPresent<RefreshGray> {
    pub async fn refresh<P: EinkPanel>(
        self,
        panel: &mut P,
    ) -> Result<GrayPresent<RenderGrayRebase>, P::Error> {
        panel.refresh_gray().await?;
        Ok(self.state.gray())
    }
}

impl GrayPresent<GrayRebaseReady> {
    pub async fn rebase<P: EinkPanel>(
        self,
        fb: &FrameBuffer,
        panel: &mut P,
    ) -> Result<PresentCommit, P::Error> {
        if let Some(frame) = fb.packed() {
            panel.rebase_gray(frame).await?;
        }
        Ok(PresentCommit(self.state))
    }
}

pub struct App {
    /// The device model. `Ctx` (which also carries a borrowed `Storage`) is
    /// rebuilt from this per event/render rather than stored — a mutable
    /// borrow can't live in the app across calls.
    model: DeviceModel,
    settings: Settings,
    /// Set when an activity committed new settings; cleared when the shell
    /// acknowledges them via [`App::ack_settings_saved`].
    settings_dirty: bool,
    /// The bottom of the stack. Kept separate from `overlay` so an empty
    /// stack is unrepresentable and popping the root is structurally a
    /// no-op.
    root: ActivityState,
    overlay: heapless::Vec<ActivityState, OVERLAY_DEPTH>,
    /// A reader already removed from the visible stack whose failed exit save
    /// or local page work is waiting for a retry.
    closing_reader: Option<alloc::boxed::Box<ReaderActivity>>,
    /// Commands waiting for the shell-owned decoder service. Boxed because
    /// firmware statics otherwise reduce the main stack reservation.
    decode_commands: alloc::boxed::Box<heapless::Deque<DecodeCommand, 8>>,
    decode_busy: bool,
    decode_token: u64,
    next_decode_id: DecodeId,
    decode_hint: Option<u64>,
    /// Coalesces refresh requests and escalates Fast streaks to a ghost-clearing
    /// Full flash. Independent of the stack — see [`RefreshPolicy`].
    refresh: RefreshPolicy,
    /// Latest fuel-gauge sample from the shell, drawn as the battery indicator.
    /// `None` until the first poll arrives (and always on fuel-gauge-less
    /// models, whose shells never send one).
    battery: Option<BatteryReading>,
    battery_label: heapless::String<4>,
    /// Latest wall-clock reading from the shell, drawn as the clock indicator.
    /// `None` until the first poll arrives (and always on clock-less models,
    /// whose shells never send one).
    clock: Option<Clock>,
    clock_label: heapless::String<5>,
    /// A time the user set via the clock setter, waiting for the shell to write
    /// it to the RTC. Cleared only by a matching successful acknowledgement.
    clock_write_pending: Option<Clock>,
    /// Set when an event pushed, popped, or replaced an activity — a route
    /// change, as opposed to an in-screen update. Collected by
    /// [`take_navigated`](Self::take_navigated); shells normally present route
    /// changes immediately instead of debouncing them. A Reader open waits
    /// until its decoder hands back something worth presenting.
    navigated: bool,
    /// Whether physical buttons are locked behind the bottom lock badge. A
    /// Power short-press toggles this; the app and transparent MCU light sleep
    /// otherwise keep running.
    buttons_locked: bool,
    /// True after a Power long-press requests real power-off. The panel holds
    /// the power-off frame at zero power, input is swallowed, background work
    /// pauses, and the shell mirrors this onto the panel typestate before
    /// deep-sleeping the MCU.
    sleeping: bool,
    /// Logical screen rotation, applied to the framebuffer each render. The
    /// app owns it (not the shell) so one path serves both a manual control
    /// — the emulator's rotate buttons — and a future IMU-driven auto-rotate,
    /// which would map [`ferris_hal::Orientation`] to a `Rotation` and call
    /// [`set_rotation`](Self::set_rotation).
    rotation: Rotation,
    /// Session-lifetime scratch for the banded image draw (one band of `.fim`
    /// rows, ≤ [`BandImage::BAND_SCRATCH_BYTES`](crate::book::image::BandImage)).
    /// Carved once at boot while the heap is whole and reused by every render
    /// pass, so presenting a banded page allocates nothing — banded presents
    /// run *mid-decode* (a cover during "Decoding N%"), exactly the trough
    /// where transient allocations kept failing (#53). Best-effort: an empty
    /// vec just means the draw fills it lazily on first use.
    band_scratch: Vec<u8>,
    /// Reader state from the exact scene whose panel present completed.
    presented_reader_page: Option<ReaderPageState>,
    /// A normal book open still waiting for its first presentable decoder
    /// handoff. Cleared when the settled page is queued for presentation.
    reader_open_pending: bool,
    /// The next Full presentation needs the panel's strongest cleaning
    /// sequence, either for the reader's explicit Refresh action or a
    /// black/white lock or power-off transition.
    clean_refresh_pending: bool,
    /// User rotation parked while direct benchmark mode fixes presentation.
    benchmark_rotation_original: Option<Rotation>,
    /// User refresh state parked so pending/gray residue cannot taint a run.
    benchmark_refresh_original: Option<RefreshPolicy>,
}

impl App {
    /// `ctx` supplies the device model and the storage medium; `settings`
    /// is whatever the shell loaded from storage (or `Settings::default()`
    /// on first boot / corrupt blob). Storage is only borrowed to construct
    /// the root activity — the app never owns it (shells pass a fresh `Ctx`
    /// in per event and render).
    #[must_use]
    pub fn new(ctx: Ctx, settings: Settings) -> Self {
        let Ctx {
            model,
            storage,
            pool,
            env,
        } = ctx;
        let mut refresh = RefreshPolicy::default();
        // The boot splash needs an initial full paint.
        refresh.request(Some(RefreshMode::Full));
        let mut app = Self {
            model,
            settings,
            settings_dirty: false,
            root: ActivityState::create(
                ActivityKind::Boot,
                0,
                model,
                &settings,
                None,
                storage,
                pool,
                env,
            ),
            overlay: heapless::Vec::new(),
            closing_reader: None,
            decode_commands: alloc::boxed::Box::new(heapless::Deque::new()),
            decode_busy: false,
            decode_token: 0,
            next_decode_id: 1,
            decode_hint: None,
            refresh,
            battery: None,
            battery_label: heapless::String::new(),
            clock: None,
            clock_label: heapless::String::new(),
            clock_write_pending: None,
            navigated: false,
            buttons_locked: false,
            sleeping: false,
            rotation: Rotation::default(),
            band_scratch: crate::render::warm_band_scratch(),
            presented_reader_page: None,
            reader_open_pending: false,
            clean_refresh_pending: false,
            benchmark_rotation_original: None,
            benchmark_refresh_original: None,
        };
        if settings.predecode_books && !settings.disable_cache {
            app.queue_decode(DecodeCommand::ConfigurePredecode { enabled: true });
        }
        app
    }

    /// Replace the boot splash with the screen retained across MCU deep sleep.
    /// Reader construction uses the normal open path, so its persisted bookmark
    /// is restored exactly like a fresh Library open.
    pub fn restore_after_deep_sleep(
        &mut self,
        target: ActivityKind,
        rotation: Rotation,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
        env: &dyn crate::book::EnvFactory,
    ) -> bool {
        if !self.is_booting() {
            return false;
        }
        let target = match target {
            ActivityKind::Boot => ActivityKind::Home,
            target => target,
        };
        let reader = matches!(&target, ActivityKind::Reader { .. });
        self.root = ActivityState::create(
            ActivityKind::Home,
            0,
            self.model,
            &self.settings,
            self.clock,
            storage,
            pool,
            env,
        );
        if !matches!(&target, ActivityKind::Home) {
            let state = self.create_activity(target, storage, pool, env);
            if self.overlay.push(state).is_err() {
                return false;
            }
            self.collect_top_decode_command();
        }
        self.rotation = rotation;
        self.reader_open_pending = reader;
        self.presented_reader_page = None;
        self.refresh.request(Some(RefreshMode::Full));
        true
    }

    /// The device model this app was built for.
    #[must_use]
    pub fn model(&self) -> DeviceModel {
        self.model
    }

    /// The live settings (already reflecting any in-session edits).
    #[must_use]
    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Store the latest fuel-gauge sample for the battery indicator.
    ///
    /// Deliberately does *not* request a repaint: the indicator refreshes with
    /// the next real screen update (page turn, navigation). An e-reader must
    /// never flash the panel just because the state of charge ticked, and the
    /// value drifts slowly enough that being one screen stale is invisible.
    /// Shells feed this on a poll timer (the firmware BQ27220 task) or on
    /// [`Event::Battery`] via [`handle_event`](Self::handle_event).
    pub fn set_battery(&mut self, reading: BatteryReading) {
        self.battery = Some(reading);
        self.battery_label.clear();
        let _ = write!(self.battery_label, "{}%", reading.percent.min(100));
    }

    /// The last fuel-gauge sample, if any has arrived.
    #[must_use]
    pub fn battery(&self) -> Option<BatteryReading> {
        self.battery
    }

    /// Store the latest wall-clock reading for the clock indicator.
    ///
    /// Unlike [`set_battery`](Self::set_battery), a *minute rollover* requests a
    /// repaint: a stale minute is visibly wrong in a way a stale battery percent
    /// is not. That repaint is *quiet* — a Fast that redraws only the
    /// `HH:MM` corner and is exempt from the ghost-clearing escalation (see
    /// [`RefreshPolicy`](crate::refresh)), so a once-a-minute clock tick never
    /// flashes the whole panel. Suppressed only while powered off; the lock
    /// badge leaves the clock visible. Same-minute readings (from a sub-minute
    /// poll) store silently.
    pub fn set_clock(&mut self, clock: Clock) {
        let minute_rolled = self.clock != Some(clock);
        self.clock = Some(clock);
        self.clock_label.clear();
        let _ = write!(self.clock_label, "{clock}");
        if minute_rolled && !self.sleeping {
            self.refresh.request_quiet();
        }
    }

    /// The last wall-clock reading, if any has arrived.
    #[must_use]
    pub fn clock(&self) -> Option<Clock> {
        self.clock
    }

    /// The latest user-set time still awaiting a successful RTC write.
    #[must_use]
    pub fn pending_clock_write(&self) -> Option<Clock> {
        self.clock_write_pending
    }

    /// Acknowledge a successful RTC write. An older completion cannot clear a
    /// newer pending value.
    pub fn ack_clock_write(&mut self, written: Clock) {
        if self.clock_write_pending == Some(written) {
            self.clock_write_pending = None;
        }
    }

    /// True while the device sleeps (see the `sleeping` field). Shells read
    /// this after each event to mirror the state onto the panel typestate.
    #[must_use]
    pub fn is_sleeping(&self) -> bool {
        self.sleeping
    }

    /// True while buttons are locked or the device is entering deep sleep.
    #[must_use]
    pub fn is_standby(&self) -> bool {
        self.buttons_locked || self.sleeping
    }

    /// The current logical screen rotation.
    #[must_use]
    pub fn rotation(&self) -> Rotation {
        self.rotation
    }

    /// Set the logical screen rotation. A change queues a Full flash so the
    /// whole screen repaints in the new orientation (no-op if unchanged).
    /// While powered off it only stores the value; waking already queues the
    /// Full flash that paints the retained screen in the new rotation.
    pub fn set_rotation(&mut self, rotation: Rotation) {
        if rotation == self.rotation {
            return;
        }
        self.rotation = rotation;
        if !self.sleeping {
            self.refresh.request(Some(RefreshMode::Full));
        }
    }

    /// Push the grayscale test card (see
    /// [`GrayCardActivity`](crate::activities::GrayCardActivity)) — the serial
    /// debug channel's `gray` command and the emulator API land here; no menu
    /// reaches it. A navigation like any push (Fast, counting, presented
    /// immediately); dropped while asleep, like every other input, and if the
    /// card is already on top (so a repeated `gray` doesn't stack copies).
    pub fn open_gray_card(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
        env: &dyn crate::book::EnvFactory,
    ) {
        if self.sleeping || matches!(self.top(), ActivityState::GrayCard(_)) {
            return;
        }
        let state = self.create_activity(ActivityKind::GrayCard, storage, pool, env);
        let pushed = self.overlay.push(state);
        debug_assert!(pushed.is_ok(), "activity stack overflow: gray card dropped");
        if pushed.is_ok() {
            self.navigated = true;
            self.refresh.request(Some(RefreshMode::Fast));
        }
    }

    /// Open `path` directly for the serial TTFR harness, independent of the
    /// visible activity, saved progress, and user settings.
    pub fn open_book_for_benchmark(
        &mut self,
        path: &str,
        position: Position,
        disable_cache: bool,
        storage: &mut dyn Storage,
        _pool: &mut crate::book::InflatePool,
        _env: &dyn crate::book::EnvFactory,
    ) -> bool {
        crate::profile_scope!(AppOpenBook);
        if self.sleeping || self.closing_reader.is_some() {
            return false;
        }
        let settings = Settings {
            disable_cache,
            ..Settings::default()
        };
        self.benchmark_rotation_original
            .get_or_insert(self.rotation);
        self.rotation = Rotation::default();
        self.benchmark_refresh_original = Some(core::mem::take(&mut self.refresh));
        self.presented_reader_page = None;
        let decode_id = self.next_decode_id();
        let pushed = self
            .overlay
            .push(ActivityState::Reader(alloc::boxed::Box::new(
                ReaderActivity::open(
                    decode_id,
                    String::from(path),
                    self.model,
                    &settings,
                    Some(position),
                    storage,
                ),
            )));
        debug_assert!(pushed.is_ok(), "benchmark reader push failed");
        if pushed.is_ok() {
            self.collect_top_decode_command();
            self.reader_open_pending = !disable_cache;
            self.navigated = true;
            // Benchmark opens are always a Fast differential. Quiet means the
            // periodic ghost-clearing counter cannot promote this request to
            // Full; the device harness also records and rejects Half/Full.
            if disable_cache {
                self.refresh.request_quiet();
            }
            true
        } else {
            if let Some(rotation) = self.benchmark_rotation_original.take() {
                self.rotation = rotation;
            }
            if let Some(refresh) = self.benchmark_refresh_original.take() {
                self.refresh = refresh;
            }
            false
        }
    }

    /// Leave a direct benchmark without invoking reader exit/persistence.
    pub fn close_benchmark(&mut self) {
        let _ = self.pop_overlay();
        self.reader_open_pending = false;
        self.presented_reader_page = None;
        if let Some(rotation) = self.benchmark_rotation_original.take() {
            self.rotation = rotation;
        }
        if let Some(refresh) = self.benchmark_refresh_original.take() {
            self.refresh = refresh;
        }
        self.navigated = true;
        self.refresh.request_quiet();
    }

    /// Leave a direct benchmark and clean the restored user screen. The Full
    /// refresh is outside every measured interval and prevents repeated
    /// Fast-only benchmark transitions from leaving ghosted glass.
    pub fn close_benchmark_clean(&mut self) {
        self.close_benchmark();
        self.refresh.request(Some(RefreshMode::Full));
    }

    /// True only when the open reader had every persistent artifact that can
    /// affect warm-cache TTFR. Post-open neighbour prefetch is intentionally
    /// excluded because the restored visible page is already complete.
    #[must_use]
    pub fn benchmark_cache_ready(&self) -> Option<bool> {
        self.top().benchmark_cache_ready()
    }

    /// The path, resolved page start, and bookmark policy of the active reader.
    #[must_use]
    pub fn reader_open_identity(&self) -> Option<(&str, Position, crate::book::TargetMode)> {
        match self.top() {
            ActivityState::Reader(reader) => reader.open_identity(),
            _ => None,
        }
    }

    /// Whether a retired reader or its service-owned decoder still needs to
    /// finish cleanup before a benchmark can open another reader.
    #[must_use]
    pub fn reader_cleanup_pending(&self) -> bool {
        self.closing_reader.is_some() || self.decode_busy
    }

    /// Current Contents/menu state for the serial device benchmark.
    #[must_use]
    pub fn reader_contents_state(&self) -> Option<ReaderContentsState> {
        self.top().reader_contents_state()
    }

    /// Whether the active benchmark reader is still decoding its EPUB.
    #[must_use]
    pub fn benchmark_decode_active(&self) -> bool {
        self.top().benchmark_decode_active()
    }

    /// Park a loaded Contents sheet for the serial warm-reopen measurement.
    pub fn park_contents_for_benchmark(&mut self) -> bool {
        self.top_mut().park_contents_for_benchmark()
    }

    /// The latest settings still awaiting successful persistence.
    #[must_use]
    pub fn pending_settings(&self) -> Option<Settings> {
        self.settings_dirty.then_some(self.settings)
    }

    /// Acknowledge a successful settings write. A stale completion cannot
    /// clear settings changed again while the write was in flight.
    pub fn ack_settings_saved(&mut self, saved: Settings) {
        if self.settings_dirty && self.settings == saved {
            self.settings_dirty = false;
        }
    }

    fn top(&self) -> &ActivityState {
        self.overlay.last().unwrap_or(&self.root)
    }

    fn next_decode_id(&mut self) -> DecodeId {
        let id = self.next_decode_id;
        self.next_decode_id = self.next_decode_id.wrapping_add(1).max(1);
        id
    }

    fn create_activity(
        &mut self,
        kind: ActivityKind,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
        env: &dyn crate::book::EnvFactory,
    ) -> ActivityState {
        let decode_id = if matches!(&kind, ActivityKind::Reader { .. }) {
            self.next_decode_id()
        } else {
            0
        };
        ActivityState::create(
            kind,
            decode_id,
            self.model,
            &self.settings,
            self.clock,
            storage,
            pool,
            env,
        )
    }

    fn queue_decode(&mut self, command: DecodeCommand) {
        self.decode_busy = true;
        let queued = self.decode_commands.push_back(command);
        debug_assert!(queued.is_ok(), "decoder command queue overflow");
    }

    fn collect_top_decode_command(&mut self) {
        let command = match self.top_mut() {
            ActivityState::Reader(reader) => reader.take_decode_command(),
            _ => None,
        };
        if let Some(command) = command {
            self.queue_decode(command);
        }
    }

    /// Take one command for the shell-owned decoder service.
    pub fn take_decode_command(&mut self) -> Option<DecodeCommand> {
        self.decode_commands.pop_front()
    }

    #[must_use]
    pub fn has_decode_commands(&self) -> bool {
        !self.decode_commands.is_empty()
    }

    /// Put back a command when a shell's bounded transport is temporarily
    /// full. It returns to the front so cancel/open ordering is preserved.
    pub fn return_decode_command(&mut self, command: DecodeCommand) {
        let queued = self.decode_commands.push_front(command);
        debug_assert!(queued.is_ok(), "decoder command queue overflow");
    }

    /// Apply one result from the shell-owned decoder service and route reader
    /// payloads by session id. Late results for a closed reader are ignored.
    pub fn handle_decode_event(&mut self, event: DecodeEvent, storage: &mut dyn Storage) {
        // A completion can race a newer command still waiting in the bounded
        // App queue. Keep the worker live until that command is acknowledged.
        self.decode_busy = event.busy || self.has_decode_commands();
        self.decode_token = event.token;
        let Some(id) = event.update.id() else {
            return;
        };
        let visible =
            matches!(self.top(), ActivityState::Reader(reader) if reader.decode_id() == id);
        let index = self.overlay.iter().rposition(
            |state| matches!(state, ActivityState::Reader(reader) if reader.decode_id() == id),
        );
        let update = event.update;
        let (repaint, command) = if let Some(index) = index {
            match self.overlay.get_mut(index) {
                Some(ActivityState::Reader(reader)) => {
                    let repaint = reader.apply_decode_update(update, storage);
                    (repaint, reader.take_decode_command())
                }
                _ => (false, None),
            }
        } else {
            match &mut self.root {
                ActivityState::Reader(reader) if reader.decode_id() == id => {
                    let repaint = reader.apply_decode_update(update, storage);
                    (repaint, reader.take_decode_command())
                }
                _ => (false, None),
            }
        };
        if let Some(command) = command {
            self.queue_decode(command);
        }
        if repaint && visible && !self.sleeping {
            let direct_open =
                self.reader_open_pending && self.benchmark_rotation_original.is_some();
            let open_handoff = self.reader_open_pending
                && self.benchmark_rotation_original.is_none()
                && matches!(self.top(), ActivityState::Reader(reader) if reader.open_handoff_ready());
            let open_ready = self.reader_open_pending
                && self.benchmark_rotation_original.is_none()
                && matches!(self.top(), ActivityState::Reader(reader) if reader.open_page_ready());
            if open_handoff || open_ready {
                self.navigated = true;
            }
            if direct_open {
                self.reader_open_pending = false;
                self.navigated = true;
                self.refresh.request_quiet();
            } else if open_ready {
                self.finish_reader_open();
            } else {
                self.refresh.request_quiet();
            }
        }
    }

    /// True while the boot splash is still the root activity. Sleep is
    /// refused during boot: the splash is dismissed by a one-shot shell tick,
    /// and sleeping would swallow it — stranding the splash after wake. A
    /// Power press during boot instead falls through to the splash, which
    /// treats any press as "skip to Home".
    fn is_booting(&self) -> bool {
        matches!(self.root, ActivityState::Boot(_))
    }

    fn has_decode_work(&self) -> bool {
        self.decode_busy
            || self.top().benchmark_decode_active()
            || self
                .closing_reader
                .as_ref()
                .is_some_and(|reader| reader.decode_active())
    }

    fn finish_reader_open(&mut self) {
        let mode = match self.top() {
            ActivityState::Reader(reader) if reader.cache_complete_at_open() => RefreshMode::Fast,
            _ => RefreshMode::Full,
        };
        self.reader_open_pending = false;
        self.refresh.request(Some(mode));
    }

    fn top_mut(&mut self) -> &mut ActivityState {
        self.overlay.last_mut().unwrap_or(&mut self.root)
    }

    fn sync_decode_hint(&mut self) {
        if !self.settings.predecode_books || self.settings.disable_cache {
            self.decode_hint = None;
            return;
        }
        let Some(hint) = self.top().book_hint() else {
            self.decode_hint = None;
            return;
        };
        let key = hint.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        if self.decode_hint == Some(key) {
            return;
        }
        let mut path = String::new();
        if path.try_reserve_exact(hint.len()).is_err() {
            return;
        }
        path.push_str(hint);
        self.decode_hint = Some(key);
        self.queue_decode(DecodeCommand::Prioritize { path });
    }

    /// Remove the top overlay, retaining a reader only while its local close
    /// work is unfinished. Decoder cancellation crosses the worker channel.
    fn pop_overlay(&mut self) -> bool {
        let Some(state) = self.overlay.pop() else {
            return false;
        };
        if let ActivityState::Reader(mut reader) = state {
            let cancel = reader.cancel_decode();
            if reader.begin_close() {
                // A new reader is not allowed to open until this slot clears,
                // so two retiring decoders cannot coexist.
                if self.closing_reader.is_some() {
                    let _ = self.overlay.push(ActivityState::Reader(reader));
                    return false;
                }
                self.closing_reader = Some(reader);
            }
            if let Some(cancel) = cancel {
                self.queue_decode(cancel);
            }
        }
        true
    }

    /// Persist the place of an open reader anywhere on the stack (topmost
    /// wins; a debug overlay like the gray card may sit above it). A no-op
    /// when no book is open or nothing is unsaved.
    fn save_reader_place(&mut self, storage: &mut dyn Storage) {
        for state in self.overlay.iter_mut().rev() {
            if let ActivityState::Reader(reader) = state {
                reader.save_place(storage);
                return;
            }
        }
    }

    /// Name of the activity currently on top of the stack (for tests and
    /// debug output).
    #[must_use]
    pub fn current_activity(&self) -> &'static str {
        self.top().name()
    }

    /// Typed discriminant of the activity currently on top of the stack —
    /// what the firmware persists for resume-after-sleep, so it never has to
    /// reverse-map [`current_activity`](Self::current_activity)'s strings.
    #[must_use]
    pub fn current_activity_tag(&self) -> crate::activity::ActivityTag {
        self.top().tag()
    }

    /// One-line internal state of the active screen for the `status` debug
    /// command — reader-aware (decode/retry/autosave internals), other
    /// screens report just their name.
    #[must_use]
    pub fn debug_status(&self) -> heapless::String<256> {
        use core::fmt::Write as _;
        match self.top() {
            ActivityState::Reader(reader) => reader.debug_status(),
            other => {
                let mut out = heapless::String::new();
                let _ = write!(out, "activity={}", other.name());
                out
            }
        }
    }

    #[must_use]
    pub fn stack_depth(&self) -> usize {
        1 + self.overlay.len()
    }

    /// Feed one event through the active activity and apply any navigation.
    /// Every navigation repaints with a Fast differential, same as an
    /// in-screen update: on the X3 the Half "scrub" waveform is a
    /// full-screen repaint that measures ~2-3s (as slow as a Full flash),
    /// so paying it on every screen change makes the whole UI crawl. Fast
    /// can carry faint ghosting from the outgoing screen, but the
    /// refresh-frequency policy (every Nth consecutive Fast escalates to a
    /// Full flash — navigations now count toward that streak too) clears it
    /// within a few operations. A no-op event costs nothing. `storage` is
    /// the user-visible file store, passed through to activities that
    /// browse or persist there.
    pub fn handle_event(
        &mut self,
        event: Event,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
        env: &dyn crate::book::EnvFactory,
    ) {
        // Battery samples are ambient device state, not input: store the latest
        // and stop here — activities never see them, and the indicator repaints
        // lazily with the next real screen update (see `set_battery`). Stored
        // even while sleeping, so the indicator is current on wake.
        if let Event::Battery(reading) = event {
            self.set_battery(reading);
            return;
        }
        // Wall-clock readings are ambient like battery, and also stop here.
        // `set_clock` decides whether the minute changed (and requests an
        // quiet repaint if so); stored even while sleeping so the clock is
        // current on wake.
        if let Event::Clock(clock) = event {
            self.set_clock(clock);
            return;
        }
        if let Event::ClockWritten(clock) = event {
            self.ack_clock_write(clock);
            return;
        }
        // Power and button-lock policy live here, above every activity and the
        // front-button remap. Short Power toggles the lock badge; long Power requests
        // real panel/MCU deep sleep.
        if self.sleeping {
            // Deep asleep, everything but the wake press is swallowed. Firmware
            // actually reboots on that edge; this branch gives the emulator the
            // same observable wake behavior.
            if event == Event::PhysicalInput(InputEvent::Press(Button::Power)) {
                self.sleeping = false;
                self.buttons_locked = false;
                // The shell deep-slept the panel, whose RAM does not survive:
                // a differential is impossible, and a Full flash also clears
                // any ghosting accumulated before sleep.
                self.refresh.request(Some(RefreshMode::Full));
            }
            return;
        }
        // Configured automatic power-off waits for decode work to drain. Long
        // Power remains explicit user intent and powers off immediately.
        if event == Event::InactivityTimeout && self.has_decode_work() {
            return;
        }
        if event == Event::PhysicalInput(InputEvent::LongPress(Button::Power))
            || event == Event::InactivityTimeout && !self.is_booting()
        {
            self.save_reader_place(storage);
            self.sleeping = true;
            // The X3 Full waveform assumes a white old-frame baseline. Make
            // that true on glass before driving the black power-off frame,
            // otherwise old black chrome ghosts back as white.
            self.clean_refresh_pending = true;
            self.refresh.request(Some(RefreshMode::Full));
            return;
        }
        if event == Event::PhysicalInput(InputEvent::Press(Button::Power)) && !self.is_booting() {
            self.buttons_locked = !self.buttons_locked;
            if self.buttons_locked {
                // Locking is "I put the book down": make the current place
                // durable before covering it with the lock badge.
                self.save_reader_place(storage);
            }
            // Scrub before both lock transitions so the broad black badge does
            // not retain stale button-sheet chrome.
            self.clean_refresh_pending = true;
            self.refresh.request(Some(RefreshMode::Full));
            return;
        }
        if self.buttons_locked && matches!(event, Event::PhysicalInput(_)) {
            return;
        }
        if event == Event::Tick {
            if let Some(reader) = &mut self.closing_reader {
                reader.rearm_close_save();
            }
        }
        // Physical→logical front-button remap, applied exactly once here.
        // The remap wizard keeps every raw position; the clock setter keeps
        // its position-bound side controls. Internal benchmark actions arrive
        // as `Action` and bypass user mappings.
        let event = match event {
            Event::PhysicalInput(input)
                if matches!(self.top(), ActivityState::ButtonRemap(_))
                    || matches!(self.top(), ActivityState::SetClock(_))
                        && matches!(
                            input,
                            InputEvent::Press(Button::Up | Button::Down)
                                | InputEvent::LongPress(Button::Up | Button::Down)
                        ) =>
            {
                Event::PhysicalInput(input)
            }
            Event::PhysicalInput(input) => Event::Action(self.settings.map_input(input)),
            other => other,
        };
        // The reborrow lives only for on_event; `storage` is free again for
        // the create/persist paths in the arms below.
        let ctx = Ctx {
            model: self.model,
            storage: &mut *storage,
            pool: &mut *pool,
            env,
        };
        match self.top_mut().on_event(ctx, event) {
            // A screen's own update: a quiet in-place Fast (cursor move, value
            // cycle) that presents but doesn't count, a `Navigate` Fast (reader
            // page turn, Library directory change) that counts like an activity
            // change, or a full flash. See [`RenderRequest`].
            Outcome::Stay(request) => match request {
                RenderRequest::None => {}
                RenderRequest::Fast => self.refresh.request_quiet(),
                RenderRequest::Navigate => {
                    let open_ready = self.reader_open_pending
                        && matches!(self.top(), ActivityState::Reader(reader) if reader.open_page_ready());
                    if open_ready {
                        self.finish_reader_open();
                    } else {
                        self.refresh.request(Some(RefreshMode::Fast));
                    }
                }
                RenderRequest::Full => {
                    self.clean_refresh_pending = true;
                    self.refresh.request(Some(RefreshMode::Full));
                }
            },
            Outcome::Push(kind) => {
                // A cold book queues a debounced Preparing frame. Its first
                // readable page gets a clean Full pass while a ready book uses
                // the normal counting Fast navigation path.
                let opening_book = matches!(kind, ActivityKind::Reader { .. });
                // A push beyond MAX_STACK_DEPTH is dropped on hardware — a
                // bounded, visible failure (nothing happens on screen)
                // instead of unbounded growth. The emulator's debug builds
                // turn it into a test failure so a runaway loop is caught.
                let state = self.create_activity(kind, storage, pool, env);
                let pushed = self.overlay.push(state);
                debug_assert!(
                    pushed.is_ok(),
                    "activity stack overflow: navigation dropped"
                );
                if pushed.is_ok() {
                    self.collect_top_decode_command();
                    self.navigated = true;
                    if opening_book {
                        self.reader_open_pending = true;
                        let open_ready = matches!(self.top(), ActivityState::Reader(reader) if reader.open_page_ready());
                        if open_ready {
                            self.finish_reader_open();
                        } else {
                            self.refresh.request_quiet();
                        }
                    } else {
                        self.refresh.request(Some(RefreshMode::Fast));
                    }
                }
            }
            Outcome::Pop => {
                // Popping with no overlay (i.e. at the root) is a no-op and
                // must not burn a refresh.
                let closing_reader = matches!(self.top(), ActivityState::Reader(_));
                if self.pop_overlay() {
                    if closing_reader {
                        self.reader_open_pending = false;
                    }
                    self.top_mut().on_revealed(storage);
                    self.navigated = true;
                    self.refresh.request(Some(RefreshMode::Fast));
                }
            }
            Outcome::Replace(kind) => {
                let opening_book = matches!(kind, ActivityKind::Reader { .. });
                let cancel = match self.top_mut() {
                    ActivityState::Reader(reader) => reader.cancel_decode(),
                    _ => None,
                };
                if let Some(cancel) = cancel {
                    self.queue_decode(cancel);
                }
                let state = self.create_activity(kind, storage, pool, env);
                *self.top_mut() = state;
                self.collect_top_decode_command();
                self.navigated = true;
                if opening_book {
                    self.reader_open_pending = true;
                    if matches!(self.top(), ActivityState::Reader(reader) if reader.open_page_ready())
                    {
                        self.finish_reader_open();
                    } else {
                        self.refresh.request_quiet();
                    }
                } else {
                    self.refresh.request(Some(RefreshMode::Fast));
                }
            }
            Outcome::UpdateSettings(settings) => {
                let reader_reflowed = matches!(self.top(), ActivityState::Reader(_));
                let predecode_was = self.settings.predecode_books && !self.settings.disable_cache;
                self.settings = settings;
                let predecode_now = settings.predecode_books && !settings.disable_cache;
                if predecode_was != predecode_now {
                    self.queue_decode(DecodeCommand::ConfigurePredecode {
                        enabled: predecode_now,
                    });
                }
                self.top_mut().on_settings_changed(settings);
                self.settings_dirty = true;
                if reader_reflowed {
                    self.refresh.request(Some(RefreshMode::Fast));
                } else {
                    // A value cycle stays on the same screen, changing one row —
                    // quiet, so toggling settings never drives a full flash.
                    self.refresh.request_quiet();
                }
            }
            Outcome::UpdateSettingsAndPop(settings) => {
                let predecode_was = self.settings.predecode_books && !self.settings.disable_cache;
                self.settings = settings;
                let predecode_now = settings.predecode_books && !settings.disable_cache;
                if predecode_was != predecode_now {
                    self.queue_decode(DecodeCommand::ConfigurePredecode {
                        enabled: predecode_now,
                    });
                }
                self.settings_dirty = true;
                if self.overlay.pop().is_some() {
                    // The revealed parent may display the settings (the
                    // Settings screen under the wizard) — re-sync its copy.
                    self.top_mut().on_settings_changed(settings);
                    self.navigated = true;
                }
                self.refresh.request(Some(RefreshMode::Fast));
            }
            Outcome::SetClockAndPop(clock) => {
                // Update the indicator immediately (a real change repaints via
                // `set_clock`'s quiet Fast) and hand the value to the shell
                // to write to the RTC; then return to the parent (Settings).
                self.set_clock(clock);
                self.clock_write_pending = Some(clock);
                if self.overlay.pop().is_some() {
                    // Refresh the revealed Settings screen's "Set clock" row.
                    self.top_mut().on_clock_changed(clock);
                    self.navigated = true;
                    self.refresh.request(Some(RefreshMode::Fast));
                }
            }
        }
        self.collect_top_decode_command();
        self.sync_decode_hint();
    }

    /// True if an event since the last render requested a screen update.
    #[must_use]
    pub fn needs_render(&self) -> bool {
        self.refresh.needs_render()
    }

    /// Whether an observed Reader navigation is still waiting for its decoder
    /// handoff. Ready pages and direct benchmark opens stay immediate.
    #[must_use]
    pub fn defer_navigation_presentation(&self) -> bool {
        self.reader_open_pending
            && self.benchmark_rotation_original.is_none()
            && match self.top() {
                ActivityState::Reader(reader) => !reader.open_handoff_ready(),
                _ => true,
            }
    }

    /// Whether an event since the last call pushed, popped, or replaced an
    /// activity — a route change. Cleared on read. Shells normally present a
    /// route change immediately instead of arming the render debounce; see
    /// [`defer_navigation_presentation`](Self::defer_navigation_presentation)
    /// for the cold Reader exception.
    pub fn take_navigated(&mut self) -> bool {
        core::mem::take(&mut self.navigated)
    }

    /// Whether the top activity has resumable background work — the shell polls
    /// this to decide whether to spend idle time on [`run_background`].
    /// Always false while sleeping: background decoding pauses so the MCU can
    /// park on its event channel, and resumes on wake (the work is resumable
    /// by design — see the book cache).
    ///
    /// [`run_background`]: Self::run_background
    #[must_use]
    pub fn has_background_work(&self) -> bool {
        if self.sleeping {
            return false;
        }
        if let Some(reader) = &self.closing_reader {
            return reader.close_has_background_work() || self.decode_busy;
        }
        self.decode_busy || self.top().has_background_work()
    }

    /// Compact progress fingerprint for proving a decode machine advanced
    /// while a hardware presentation future owned no App lock.
    #[must_use]
    pub fn background_progress_token(&self) -> u64 {
        let visible = match self.top() {
            ActivityState::Reader(reader) => reader.machine_progress_token(),
            _ => 0,
        };
        visible.rotate_left(1) ^ self.decode_token
    }

    /// Poll storage-free local activity work. EPUB and page-map machines live
    /// in [`DecodeService`](crate::decoder::DecodeService), outside `App`.
    pub fn poll_machines(&mut self, cx: &mut core::task::Context<'_>) -> core::task::Poll<bool> {
        if self.sleeping {
            return core::task::Poll::Ready(false);
        }
        if let Some(reader) = &mut self.closing_reader {
            if reader.close_has_background_work() {
                return reader.poll_close(cx).map(|()| true);
            }
        }
        if self.top().has_background_work() {
            return self.top_mut().poll_machines(cx).map(|_| true);
        }
        core::task::Poll::Ready(false)
    }

    pub fn run_background(
        &mut self,
        storage: &mut dyn Storage,
        pool: &mut crate::book::InflatePool,
    ) {
        if let Some(reader) = &mut self.closing_reader {
            if reader.run_close(storage) {
                self.closing_reader = None;
            } else {
                return;
            }
        }
        if self.top().has_background_work() {
            let background = self.top_mut().run_background(storage, pool);
            self.collect_top_decode_command();
            if background.repaint {
                let open_ready = self.reader_open_pending
                    && self.benchmark_rotation_original.is_none()
                    && matches!(self.top(), ActivityState::Reader(reader) if reader.open_page_ready());
                if open_ready {
                    self.finish_reader_open();
                } else {
                    // Decode-progress repaints stay quiet: dozens of slices must not
                    // drive the periodic ghost-clearing counter.
                    self.refresh.request_quiet();
                }
            }
        }
    }

    /// The current on-screen scene as structured [`Element`]s — the activity's
    /// own scene plus the button-sheet or lock chrome, or the full-screen
    /// power-off view, exactly what
    /// [`render_if_needed`](Self::render_if_needed) paints. Lets the serial
    /// debug channel dump the screen as data without scraping pixels. The list
    /// carries no clear element; `execute` clears to white before drawing.
    #[must_use]
    pub fn scene(&self, dimensions: Dimensions) -> Vec<Element<'_>> {
        crate::profile_scope!(AppScene);
        /// Elements the busiest realistic frame produces (a dense reading
        /// page plus chrome measures ~50); one up-front reserve at this
        /// count keeps every push below allocation.
        const SCENE_ELEMENTS_CAP: usize = 96;
        let ctx = RenderCtx {
            model: self.model,
            dimensions,
        };
        // The activity lays itself out into the area between a top margin (so
        // titles clear the panel edge) and the button sheet, so it never has to
        // reserve either by hand; the sheet chrome is composed over the result.
        let body_rect = Rect {
            x: 0,
            y: METRICS.content_top as i32,
            w: dimensions.width,
            h: dimensions
                .height
                .saturating_sub(METRICS.sheet_height + METRICS.content_top),
        };
        // Every allocation in the scene assembly below is fallible; at the
        // decode's heap trough the infallible growths this replaces panicked
        // the executor (first an 896-byte list reserve, then — once that was
        // guarded — the list's doubling past the reserve on a fragment-dense
        // page, and the activity's own tree assembly; #53). Any refusal ends
        // as an *empty* scene, the caller's signal to skip this repaint and
        // retry when the heap breathes (a real scene is never empty — the
        // button sheet alone contributes elements).
        let Some(mut sink) = ElementSink::with_reserve(SCENE_ELEMENTS_CAP) else {
            return Vec::new();
        };
        if self.sleeping {
            crate::ui::widgets::power_off_screen(&mut sink, self.model, self.rotation, dimensions);
            return sink.into_elements().unwrap_or_default();
        }
        self.top().scene(ctx).layout(body_rect, &mut sink);
        if self.buttons_locked {
            crate::ui::widgets::lock_badge(&mut sink, dimensions);
        } else {
            self.append_button_sheet(&mut sink, dimensions);
            // Side-button tabs are app chrome like the sheet: the activity
            // declares labels, the app places them at the model's physical
            // button positions.
            let sides = self.top().side_buttons();
            if sides != crate::activity::SideButtons::NONE {
                crate::ui::widgets::side_buttons(&mut sink, self.model, sides, dimensions);
            }
        }
        // Clock (top-left) and battery (top-right) indicators are app chrome in
        // the top margin, like the sheet at the bottom — both gated on the same
        // "has chrome" condition so the chrome-less boot splash stays clean.
        if self.benchmark_rotation_original.is_none()
            && self.top().button_labels() != crate::activity::ButtonLabels::NONE
        {
            if self.clock.is_some() {
                crate::ui::widgets::clock_indicator(&mut sink, &self.clock_label, dimensions);
            }
            if let Some(reading) = self.battery {
                crate::ui::widgets::battery_indicator(
                    &mut sink,
                    self.model,
                    reading,
                    &self.battery_label,
                    dimensions,
                );
            }
        }
        // A truncated sink (a refused growth, or the activity handing back
        // `Widget::Skip` because its own assembly ran out of memory) is not a
        // whole frame: empty scene, skip the repaint.
        sink.into_elements().unwrap_or_default()
    }

    /// State of the active reader page for TTFR instrumentation. `None` on
    /// non-reader screens. Call this after a successful present when the result
    /// needs to describe glass rather than merely the next scene.
    #[must_use]
    pub fn reader_page_state(&self) -> Option<ReaderPageState> {
        self.presented_reader_page
    }

    /// The active screen's widget tree, *before* layout — what
    /// [`scene`](Self::scene) lowers into positioned elements. The serial debug
    /// channel dumps this to inspect layout structure (nesting, spacing, per-node
    /// measure) rather than only the final positions. The tree is laid into the
    /// full width, so measures match what `scene` produces.
    #[must_use]
    pub fn widget_tree(&self, dimensions: Dimensions) -> crate::layout::Widget<'_> {
        let ctx = RenderCtx {
            model: self.model,
            dimensions,
        };
        self.top().scene(ctx)
    }

    fn begin_present_snapshot(&mut self) {
        if let ActivityState::Reader(reader) = self.top_mut() {
            reader.begin_present();
        }
    }

    fn end_present_snapshot(&mut self) {
        if let ActivityState::Reader(reader) = self.top_mut() {
            reader.end_present();
        }
    }

    fn commit_present_snapshot(&mut self) {
        if let ActivityState::Reader(reader) = self.top_mut() {
            reader.commit_present();
        }
    }

    /// Render the BW base and return an owned hardware job. The job borrows
    /// neither App nor Storage, so firmware can release both locks before
    /// awaiting the panel.
    pub fn prepare_present(
        &mut self,
        fb: &mut FrameBuffer,
        storage: &mut dyn Storage,
    ) -> Option<PreparedPresent> {
        let mode = self
            .refresh
            .take(self.settings.refresh_frequency.updates())?;
        fb.set_rotation(self.rotation);
        let (width, height) = fb.size();
        let dimensions = Dimensions { width, height };
        let restored = match self.top() {
            ActivityState::Reader(reader) => Some(!reader.restore_pending()),
            _ => None,
        };
        self.begin_present_snapshot();
        let mut scratch = core::mem::take(&mut self.band_scratch);
        let elements = self.scene(dimensions);
        if elements.is_empty() {
            drop(elements);
            self.band_scratch = scratch;
            self.end_present_snapshot();
            self.refresh.request(Some(mode));
            return None;
        }
        let clean = self.clean_refresh_pending;
        let text_antialias = self.benchmark_rotation_original.is_none()
            && self.model != DeviceModel::X3
            && self
                .top()
                .reader_text_antialias()
                .unwrap_or(self.settings.text_antialias)
            && !clean;
        let images_drawn =
            execute_with_text_aa(&elements, fb, storage, &mut scratch, text_antialias);
        let gray = crate::render::uses_gray_with_text_aa(&elements, text_antialias);
        let reader_page = restored.map(|restored| {
            let mut state = ReaderPageState {
                restored,
                text_present: false,
                images: 0,
                missing_images: 0,
            };
            for element in &elements {
                match element {
                    Element::Text {
                        font:
                            Font::Reading(_)
                            | Font::ReadingTitle(_)
                            | Font::ReadingHeading(_)
                            | Font::ReadingSubheading(_)
                            | Font::ReadingCode,
                        ..
                    } => state.text_present = true,
                    Element::Image { data, .. } => {
                        state.images = state.images.saturating_add(1);
                        if data.is_missing() {
                            state.missing_images = state.missing_images.saturating_add(1);
                        }
                    }
                    _ => {}
                }
            }
            state
        });
        drop(elements);
        self.band_scratch = scratch;
        let state = PresentState {
            mode,
            clean,
            gray,
            text_antialias,
            reader_page,
            images_drawn,
            base_hash: if gray { fb.content_hash() } else { 0 },
        };
        Some(if gray {
            PreparedPresent::Gray(state.gray())
        } else {
            PreparedPresent::Bw(BwPresent(state))
        })
    }

    fn render_present_pass(
        &mut self,
        fb: &mut FrameBuffer,
        storage: &mut dyn Storage,
        pass: crate::render::RenderPass,
        text_antialias: bool,
    ) -> Option<bool> {
        let (width, height) = fb.size();
        let mut scratch = core::mem::take(&mut self.band_scratch);
        let elements = self.scene(Dimensions { width, height });
        if elements.is_empty() {
            drop(elements);
            self.band_scratch = scratch;
            return None;
        }
        let images_drawn = crate::render::execute_pass_with_text_aa(
            &elements,
            fb,
            pass,
            storage,
            &mut scratch,
            text_antialias,
        );
        drop(elements);
        self.band_scratch = scratch;
        Some(images_drawn)
    }

    pub fn render_gray_lsb(
        &mut self,
        mut job: GrayPresent<RenderGrayLsb>,
        fb: &mut FrameBuffer,
        storage: &mut dyn Storage,
    ) -> Result<GrayPresent<GrayLsbReady>, GrayPresent<RenderGrayLsb>> {
        let Some(images_drawn) = self.render_present_pass(
            fb,
            storage,
            crate::render::RenderPass::GrayLsb,
            job.state.text_antialias,
        ) else {
            return Err(job);
        };
        job.state.images_drawn &= images_drawn;
        Ok(job.state.gray())
    }

    pub fn render_gray_msb(
        &mut self,
        mut job: GrayPresent<RenderGrayMsb>,
        fb: &mut FrameBuffer,
        storage: &mut dyn Storage,
    ) -> Result<GrayPresent<GrayMsbReady>, GrayPresent<RenderGrayMsb>> {
        let Some(images_drawn) = self.render_present_pass(
            fb,
            storage,
            crate::render::RenderPass::GrayMsb,
            job.state.text_antialias,
        ) else {
            return Err(job);
        };
        job.state.images_drawn &= images_drawn;
        Ok(job.state.gray())
    }

    pub fn render_gray_rebase(
        &mut self,
        job: GrayPresent<RenderGrayRebase>,
        fb: &mut FrameBuffer,
        storage: &mut dyn Storage,
    ) -> Result<GrayPresent<GrayRebaseReady>, GrayPresent<RenderGrayRebase>> {
        if self
            .render_present_pass(
                fb,
                storage,
                crate::render::RenderPass::Bw,
                job.state.text_antialias,
            )
            .is_none()
            || fb.content_hash() != job.state.base_hash
        {
            return Err(job);
        }
        Ok(job.state.gray())
    }

    /// Requeue a prepared presentation whose later scene pass could not be
    /// rebuilt. No presented-state fields are committed.
    pub fn cancel_present(&mut self, mode: RefreshMode) {
        self.end_present_snapshot();
        self.refresh.request(Some(mode));
    }

    /// Commit only after every required hardware phase acknowledged success.
    pub fn commit_present(&mut self, commit: PresentCommit) -> RefreshMode {
        let PresentCommit(mut state) = commit;
        if !state.images_drawn {
            if let Some(reader) = &mut state.reader_page {
                if reader.missing_images == 0 {
                    reader.missing_images = 1;
                }
            }
        }
        self.presented_reader_page = state.reader_page;
        if state.clean {
            self.clean_refresh_pending = false;
        }
        if state.gray {
            self.refresh.note_gray_presented();
        }
        self.commit_present_snapshot();
        self.end_present_snapshot();
        state.mode
    }

    /// Compatibility wrapper for synchronous shells and host tests. Firmware
    /// drives the same typed job a phase at a time so its locks are released
    /// during panel waits.
    pub async fn render_if_needed<P: EinkPanel>(
        &mut self,
        fb: &mut FrameBuffer,
        panel: &mut P,
        storage: &mut dyn Storage,
    ) -> Result<Option<RefreshMode>, P::Error> {
        let Some(job) = self.prepare_present(fb, storage) else {
            return Ok(None);
        };
        match job {
            PreparedPresent::Bw(job) => {
                let mode = job.0.mode;
                match job.push(fb, panel).await {
                    Ok(commit) => Ok(Some(self.commit_present(commit))),
                    Err(error) => {
                        self.cancel_present(mode);
                        Err(error)
                    }
                }
            }
            PreparedPresent::Gray(job) => {
                let mode = job.state.mode;
                let job = match job.push_base(fb, panel).await {
                    Ok(job) => job,
                    Err(error) => {
                        self.cancel_present(mode);
                        return Err(error);
                    }
                };
                let job = match self.render_gray_lsb(job, fb, storage) {
                    Ok(job) => job,
                    Err(_) => {
                        self.cancel_present(mode);
                        return Ok(None);
                    }
                };
                let job = match job.push_lsb(fb, panel).await {
                    Ok(job) => job,
                    Err(error) => {
                        self.cancel_present(mode);
                        return Err(error);
                    }
                };
                let job = match self.render_gray_msb(job, fb, storage) {
                    Ok(job) => job,
                    Err(_) => {
                        self.cancel_present(mode);
                        return Ok(None);
                    }
                };
                let job = match job.push_msb(fb, panel).await {
                    Ok(job) => job,
                    Err(error) => {
                        self.cancel_present(mode);
                        return Err(error);
                    }
                };
                let job = match job.refresh(panel).await {
                    Ok(job) => job,
                    Err(error) => {
                        self.cancel_present(mode);
                        return Err(error);
                    }
                };
                let job = match self.render_gray_rebase(job, fb, storage) {
                    Ok(job) => job,
                    Err(_) => {
                        self.cancel_present(mode);
                        return Ok(None);
                    }
                };
                match job.rebase(fb, panel).await {
                    Ok(commit) => Ok(Some(self.commit_present(commit))),
                    Err(error) => {
                        self.cancel_present(mode);
                        Err(error)
                    }
                }
            }
        }
    }

    /// Button-sheet chrome: the activity declares logical labels, the app
    /// places each on the physical button currently holding that role (or
    /// literally, for physical-input screens) and appends the tab commands.
    /// All-`None` (boot splash) appends nothing.
    fn append_button_sheet<'a>(
        &'a self,
        elements: &mut crate::layout::ElementSink<'a>,
        dimensions: Dimensions,
    ) {
        let labels = self.top().button_labels();
        if labels == crate::activity::ButtonLabels::NONE {
            return;
        }
        let mut physical: [Option<&str>; 4] = [None; 4];
        let roles = [
            (ferris_hal::Button::Back, labels.back),
            (ferris_hal::Button::Confirm, labels.confirm),
            (ferris_hal::Button::Left, labels.left),
            (ferris_hal::Button::Right, labels.right),
        ];
        let physical_mode = matches!(self.top(), ActivityState::ButtonRemap(_));
        for (role, label) in roles {
            let Some(label) = label else { continue };
            let position = if physical_mode {
                role
            } else if self.benchmark_rotation_original.is_some() {
                crate::settings::FrontButtonMap::default().position_of(role)
            } else {
                self.settings.front_buttons.position_of(role)
            };
            // `physical` is sized to match FRONT_POSITIONS, so `get_mut` on a
            // position found within it is always `Some`.
            if let Some(slot) = crate::settings::FRONT_POSITIONS
                .iter()
                .position(|&p| p == position)
                .and_then(|i| physical.get_mut(i))
            {
                *slot = Some(label);
            }
        }
        crate::ui::widgets::sheet(elements, self.model, physical, dimensions);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::future::Future;
    use core::task::{Context as TaskContext, Poll, Waker};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Mutex;

    use ferris_hal::{PackedFrame, PanelGeometry, SleepingPanel, StorageError};

    use super::*;
    use crate::test_support::MemStorage;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PanelOp {
        Base,
        Finish,
        Lsb,
        Msb,
        Refresh,
        Rebase,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BoundaryOp {
        Transport,
        Busy,
        Overlap,
        PostTransport,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct PanelError;

    struct RecordingPanel {
        ops: std::vec::Vec<PanelOp>,
        fail_at: Option<usize>,
        pending_base_once: bool,
        pending_trigger: bool,
        boundary: Option<Rc<RefCell<std::vec::Vec<BoundaryOp>>>>,
        base_fingerprint: Option<u64>,
        rebase_fingerprint: Option<u64>,
    }

    impl RecordingPanel {
        fn new(fail_at: Option<usize>) -> Self {
            Self {
                ops: std::vec::Vec::new(),
                fail_at,
                pending_base_once: false,
                pending_trigger: false,
                boundary: None,
                base_fingerprint: None,
                rebase_fingerprint: None,
            }
        }

        fn pending() -> Self {
            Self {
                ops: std::vec::Vec::new(),
                fail_at: None,
                pending_base_once: true,
                pending_trigger: false,
                boundary: None,
                base_fingerprint: None,
                rebase_fingerprint: None,
            }
        }

        fn at_boundary(order: Rc<RefCell<std::vec::Vec<BoundaryOp>>>) -> Self {
            let mut panel = Self::pending();
            panel.boundary = Some(order);
            panel
        }

        async fn wait_base(&mut self) {
            if self.pending_base_once {
                core::future::poll_fn(|cx| {
                    if core::mem::take(&mut self.pending_base_once) {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
            }
        }

        fn finish_base(&mut self, frame: PackedFrame<'_>) -> Result<(), PanelError> {
            self.base_fingerprint = Some(frame_fingerprint(frame));
            self.record(PanelOp::Base)
        }

        fn record(&mut self, op: PanelOp) -> Result<(), PanelError> {
            let index = self.ops.len();
            self.ops.push(op);
            if self.fail_at == Some(index) {
                Err(PanelError)
            } else {
                Ok(())
            }
        }
    }

    struct SleepingRecordingPanel(RecordingPanel);

    impl SleepingPanel for SleepingRecordingPanel {
        type Error = PanelError;
        type Awake = RecordingPanel;

        async fn wake(self) -> Result<Self::Awake, Self::Error> {
            Ok(self.0)
        }
    }

    impl EinkPanel for RecordingPanel {
        type Error = PanelError;
        type Sleeping = SleepingRecordingPanel;

        fn geometry(&self) -> PanelGeometry {
            DeviceModel::X3.geometry()
        }

        async fn push_frame(
            &mut self,
            frame: PackedFrame<'_>,
            _mode: RefreshMode,
        ) -> Result<(), Self::Error> {
            self.finish_frame().await?;
            self.wait_base().await;
            self.finish_base(frame)
        }

        async fn trigger_frame(
            &mut self,
            frame: PackedFrame<'_>,
            _mode: RefreshMode,
        ) -> Result<(), Self::Error> {
            self.finish_frame().await?;
            self.pending_trigger = true;
            self.finish_base(frame)
        }

        async fn finish_frame(&mut self) -> Result<(), Self::Error> {
            if self.pending_trigger {
                self.record(PanelOp::Finish)?;
                self.pending_trigger = false;
            }
            Ok(())
        }

        async fn push_frame_overlapping(
            &mut self,
            frame: PackedFrame<'_>,
            mode: RefreshMode,
            overlap: BusyHook<'_>,
        ) -> Result<(), Self::Error> {
            self.finish_frame().await?;
            let Some(order) = self.boundary.clone() else {
                let result = self.push_frame(frame, mode).await;
                overlap();
                return result;
            };
            order.borrow_mut().push(BoundaryOp::Transport);
            order.borrow_mut().push(BoundaryOp::Busy);
            overlap();
            self.wait_base().await;
            order.borrow_mut().push(BoundaryOp::PostTransport);
            self.finish_base(frame)
        }

        async fn push_gray_plane(
            &mut self,
            plane: GrayPlane,
            _frame: PackedFrame<'_>,
        ) -> Result<(), Self::Error> {
            self.record(match plane {
                GrayPlane::Lsb => PanelOp::Lsb,
                GrayPlane::Msb => PanelOp::Msb,
            })
        }

        async fn refresh_gray(&mut self) -> Result<(), Self::Error> {
            self.record(PanelOp::Refresh)
        }

        async fn rebase_gray(&mut self, frame: PackedFrame<'_>) -> Result<(), Self::Error> {
            self.rebase_fingerprint = Some(frame_fingerprint(frame));
            self.record(PanelOp::Rebase)
        }

        async fn deep_sleep(self) -> Result<Self::Sleeping, Self::Error> {
            Ok(SleepingRecordingPanel(self))
        }
    }

    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = core::pin::pin!(future);
        let mut cx = TaskContext::from_waker(Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("test future unexpectedly pending"),
        }
    }

    fn frame_fingerprint(frame: PackedFrame<'_>) -> u64 {
        frame
            .bits()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
            })
    }

    fn handle(app: &mut App, event: Event, storage: &mut crate::book::SyncEnv<MemStorage>) {
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        app.handle_event(event, storage, &mut pool, &env);
    }

    fn decode_slice(
        app: &mut App,
        decoder: &mut crate::decoder::DecodeService,
        storage: &mut crate::book::SyncEnv<MemStorage>,
        pool: &mut crate::book::InflatePool,
    ) {
        while let Some(command) = app.take_decode_command() {
            decoder.command(command);
        }
        if decoder.has_work() {
            let mut cx = TaskContext::from_waker(Waker::noop());
            if decoder.poll(&mut cx).is_ready() {
                decoder.run(storage, pool);
                if let Some(event) = decoder.take_event() {
                    app.handle_decode_event(event, storage);
                }
            }
        }
        app.run_background(storage, pool);
    }

    fn app(storage: &mut crate::book::SyncEnv<MemStorage>) -> App {
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        App::new(
            Ctx {
                model: DeviceModel::X3,
                storage,
                pool: &mut pool,
                env: &env,
            },
            Settings::default(),
        )
    }

    fn gray_app(storage: &mut crate::book::SyncEnv<MemStorage>) -> App {
        let mut app = app(storage);
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        app.open_gray_card(storage, &mut pool, &env);
        app
    }

    #[test]
    fn deep_sleep_restore_skips_boot_and_reopens_the_reader() {
        let mut memory = MemStorage::default();
        memory.seed("/book.txt", b"one page");
        let mut storage = crate::book::SyncEnv::new(memory);
        let mut app = app(&mut storage);
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();

        assert!(app.restore_after_deep_sleep(
            ActivityKind::Reader {
                path: String::from("/book.txt"),
            },
            Rotation::LandscapeCw,
            &mut storage,
            &mut pool,
            &env,
        ));

        assert_eq!(app.current_activity(), "reader");
        assert_eq!(app.rotation(), Rotation::LandscapeCw);
        assert_eq!(app.stack_depth(), 2);
        assert_eq!(
            app.reader_open_identity().map(|(path, _, _)| path),
            Some("/book.txt")
        );
        assert!(app.needs_render(), "resume must repaint controller RAM");

        handle(
            &mut app,
            Event::PhysicalInput(InputEvent::Press(Button::Back)),
            &mut storage,
        );
        assert_eq!(app.current_activity(), "home");
    }

    #[test]
    fn predecode_work_blocks_automatic_but_not_explicit_power_off() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        let mut app = App::new(
            Ctx {
                model: DeviceModel::X3,
                storage: &mut storage,
                pool: &mut pool,
                env: &env,
            },
            Settings {
                predecode_books: true,
                ..Settings::default()
            },
        );
        let mut decoder = crate::decoder::DecodeService::new(DeviceModel::X3, &env);
        handle(&mut app, Event::Tick, &mut storage);
        assert_eq!(app.current_activity(), "home");
        assert!(app.has_background_work(), "the library sweep is queued");

        handle(&mut app, Event::InactivityTimeout, &mut storage);
        assert!(
            !app.is_sleeping(),
            "automatic power-off must wait for decoding"
        );

        handle(
            &mut app,
            Event::PhysicalInput(InputEvent::LongPress(Button::Power)),
            &mut storage,
        );
        assert!(app.is_sleeping(), "long Power remains an explicit override");
        handle(
            &mut app,
            Event::PhysicalInput(InputEvent::Press(Button::Power)),
            &mut storage,
        );

        for _ in 0..32 {
            if !app.has_background_work() {
                break;
            }
            decode_slice(&mut app, &mut decoder, &mut storage, &mut pool);
        }
        assert!(
            !app.has_background_work(),
            "empty library sweep must finish"
        );
        handle(&mut app, Event::InactivityTimeout, &mut storage);
        assert!(app.is_sleeping(), "automatic power-off resumes once idle");
    }

    #[test]
    fn take_navigated_reports_route_changes_and_clears_on_read() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let mut app = app(&mut storage);

        // Boot completing replaces the root with home: a route change.
        handle(&mut app, Event::Tick, &mut storage);
        assert!(app.take_navigated(), "boot -> home is a navigation");
        assert!(!app.take_navigated(), "cleared on read");

        // Moving the home selection stays on the same screen.
        handle(
            &mut app,
            InputEvent::Press(Button::Down).into(),
            &mut storage,
        );
        assert!(
            !app.take_navigated(),
            "an in-screen cursor move is not a navigation"
        );

        // Entering the Library pushes an activity.
        handle(&mut app, InputEvent::Press(Button::Up).into(), &mut storage);
        handle(
            &mut app,
            InputEvent::Press(Button::Confirm).into(),
            &mut storage,
        );
        assert!(app.take_navigated(), "a push is a navigation");

        // Backing out pops.
        handle(
            &mut app,
            InputEvent::Press(Button::Back).into(),
            &mut storage,
        );
        assert!(app.take_navigated(), "a pop is a navigation");

        // Back at the root: popping nothing is a no-op, not a navigation.
        handle(
            &mut app,
            InputEvent::Press(Button::Back).into(),
            &mut storage,
        );
        assert!(!app.take_navigated(), "a root pop changes no route");
    }

    #[test]
    fn only_a_normal_pending_reader_open_defers_navigation_presentation() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let mut app = app(&mut storage);

        assert!(!app.defer_navigation_presentation());
        app.reader_open_pending = true;
        assert!(app.defer_navigation_presentation());

        app.benchmark_rotation_original = Some(Rotation::Portrait);
        assert!(!app.defer_navigation_presentation());

        app.benchmark_rotation_original = None;
        app.reader_open_pending = false;
        assert!(!app.defer_navigation_presentation());
    }

    #[test]
    fn normal_epub_open_queues_the_preparing_frame() {
        let mut memory = MemStorage::default();
        memory.seed("/book.epub", b"book");
        memory.seed(crate::state_paths::RECENT_PATH, b"/book.epub\n");
        let mut storage = crate::book::SyncEnv::new(memory);
        let mut app = app(&mut storage);

        handle(&mut app, Event::Tick, &mut storage); // Home.
        let _ = app.refresh.take(15);
        let _ = app.take_navigated();
        handle(
            &mut app,
            InputEvent::Press(Button::Down).into(),
            &mut storage,
        );
        let _ = app.refresh.take(15);
        handle(
            &mut app,
            InputEvent::Press(Button::Confirm).into(),
            &mut storage,
        );
        let _ = app.refresh.take(15);
        handle(
            &mut app,
            InputEvent::Press(Button::Confirm).into(),
            &mut storage,
        );

        assert_eq!(app.current_activity(), "reader");
        assert!(app.defer_navigation_presentation());
        assert_eq!(app.refresh.take(15), Some(RefreshMode::Fast));
        assert!(app
            .scene(Dimensions {
                width: 528,
                height: 792
            })
            .iter()
            .any(
                |element| matches!(element, Element::Text { text, .. } if text == "Preparing book")
            ));
    }

    #[test]
    fn direct_benchmark_does_not_change_user_settings() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        let mut settings = Settings::default();
        settings.font_size = crate::typography::ReadSize::Small;
        settings.image_tones = crate::settings::ImageTones::BwAll;
        settings.text_antialias = true;
        let mut app = App::new(
            Ctx {
                model: DeviceModel::X3,
                storage: &mut storage,
                pool: &mut pool,
                env: &env,
            },
            settings,
        );
        app.set_rotation(Rotation::LandscapeCw);
        let activity = app.current_activity();

        assert!(app.open_book_for_benchmark(
            "/missing.epub",
            Position {
                block: 42,
                within: 7,
            },
            true,
            &mut storage,
            &mut pool,
            &env,
        ));
        assert_eq!(
            app.benchmark_cache_ready(),
            None,
            "cache readiness is unknown until the decoder service opens the book"
        );
        assert!(!app.defer_navigation_presentation());
        assert_eq!(app.settings(), settings);
        assert_eq!(app.rotation, Rotation::Portrait);
        assert_eq!(app.refresh.take(15), Some(RefreshMode::Fast));
        app.close_benchmark();
        assert_eq!(app.settings(), settings);
        assert_eq!(app.rotation, Rotation::LandscapeCw);
        assert_eq!(app.current_activity(), activity);
        assert_eq!(app.refresh.take(15), Some(RefreshMode::Full));
        assert!(!app.settings_dirty);
    }

    #[test]
    fn warm_direct_benchmark_waits_for_the_decoder_handoff() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        let mut app = app(&mut storage);

        assert!(app.open_book_for_benchmark(
            "/missing.epub",
            Position::default(),
            false,
            &mut storage,
            &mut pool,
            &env,
        ));
        let DecodeCommand::Open { id, .. } = app.take_decode_command().expect("open command")
        else {
            panic!("reader did not queue open")
        };
        assert_eq!(app.refresh.take(15), None, "do not present Loading");
        assert!(app.take_navigated());

        app.handle_decode_event(
            DecodeEvent {
                update: crate::decoder::DecodeUpdate::OpenFailed {
                    id,
                    failure: crate::decoder::DecodeFailure::Storage,
                },
                busy: false,
                token: 1,
            },
            &mut storage,
        );

        assert!(app.take_navigated(), "the decoder handoff presents at once");
        assert_eq!(app.refresh.take(15), Some(RefreshMode::Fast));
    }

    #[test]
    fn failed_settings_write_retries_without_another_edit() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let mut app = app(&mut storage);
        app.settings.disable_cache = true;
        app.settings_dirty = true;
        storage.with_sync(|memory, _| {
            memory.fail_next_write = Some(StorageError::Io);
        });

        let pending = app.pending_settings().expect("pending settings");
        assert_eq!(pending.save_to(&mut storage), Err(StorageError::Io));
        assert_eq!(app.pending_settings(), Some(pending));

        pending.save_to(&mut storage).expect("retry");
        app.ack_settings_saved(pending);
        assert_eq!(app.pending_settings(), None);
    }

    #[test]
    fn failed_back_exit_retries_without_another_page_turn() {
        let mut memory = MemStorage::default();
        memory.seed("/book.txt", b"one page");
        let mut storage = crate::book::SyncEnv::new(memory);
        let mut app = app(&mut storage);
        handle(&mut app, Event::Tick, &mut storage);

        let mut pool = crate::book::InflatePool::new();
        let settings = app.settings();
        let reader = ReaderActivity::open(
            1,
            String::from("/book.txt"),
            app.model,
            &settings,
            None,
            &mut storage,
        );
        assert!(app
            .overlay
            .push(ActivityState::Reader(alloc::boxed::Box::new(reader)))
            .is_ok());
        storage.with_sync(|memory, _| {
            memory.fail_next_write = Some(StorageError::Io);
        });

        handle(
            &mut app,
            InputEvent::Press(Button::Back).into(),
            &mut storage,
        );

        assert_eq!(app.current_activity(), "home", "Back still exits at once");
        assert!(app.closing_reader.is_some());
        assert!(
            !app.has_background_work(),
            "the failed write waits instead of spinning"
        );
        storage.with_sync(|memory, _| {
            assert!(!memory.files.contains_key(crate::state_paths::PROGRESS_PATH));
        });

        handle(&mut app, Event::Tick, &mut storage);
        assert!(app.has_background_work(), "the heartbeat rearms one retry");
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        assert_eq!(app.poll_machines(&mut cx), core::task::Poll::Ready(true));
        app.run_background(&mut storage, &mut pool);

        assert!(app.closing_reader.is_none());
        assert!(
            !app.has_background_work(),
            "success acknowledges the exit save"
        );
        assert_eq!(
            crate::progress::Progress::load(&mut storage)
                .expect("saved progress")
                .position_for("/book.txt"),
            Some(Position::default())
        );
    }

    #[test]
    fn closing_reader_queues_cancel_without_a_ui_finalizer() {
        let body = "<p>one two three four five six seven eight nine ten</p>".repeat(1_000);
        let epub = crate::book::build_test_epub(&[("chapter", &body)]);
        let mut memory = MemStorage::default();
        memory.seed("/closing.epub", &epub);
        let mut storage = crate::book::SyncEnv::new(memory);
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        let mut app = app(&mut storage);

        assert!(app.open_book_for_benchmark(
            "/closing.epub",
            Position::default(),
            true,
            &mut storage,
            &mut pool,
            &env,
        ));
        assert_eq!(
            app.reader_open_identity(),
            Some((
                "/closing.epub",
                Position::default(),
                crate::book::TargetMode::FastFragment,
            ))
        );
        let opened = app.take_decode_command().expect("open command");
        app.close_benchmark();
        let cancelled = app.take_decode_command().expect("cancel command");
        let DecodeCommand::Open { id: opened_id, .. } = opened else {
            panic!("reader did not queue open")
        };
        assert!(matches!(
            cancelled,
            DecodeCommand::Cancel { id } if id == opened_id
        ));
        assert!(app.closing_reader.is_none());
        assert!(app.reader_cleanup_pending());
        app.handle_decode_event(
            DecodeEvent {
                update: crate::decoder::DecodeUpdate::Cancelled {
                    id: opened_id,
                    map: false,
                },
                busy: false,
                token: 1,
            },
            &mut storage,
        );
        assert!(!app.reader_cleanup_pending());
        assert!(app.open_book_for_benchmark(
            "/closing.epub",
            Position::default(),
            true,
            &mut storage,
            &mut pool,
            &env,
        ));
    }

    #[test]
    fn an_older_completion_cannot_idle_a_newer_queued_command() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let mut app = app(&mut storage);
        app.queue_decode(DecodeCommand::Cancel { id: 1 });
        let _sent = app.take_decode_command().expect("first command sent");
        app.queue_decode(DecodeCommand::Prioritize {
            path: String::from("/next.epub"),
        });

        app.handle_decode_event(
            DecodeEvent {
                update: crate::decoder::DecodeUpdate::Cancelled { id: 1, map: false },
                busy: false,
                token: 1,
            },
            &mut storage,
        );
        assert!(
            app.has_background_work(),
            "queued priority keeps worker live"
        );

        let _sent = app.take_decode_command().expect("newer command sent");
        app.handle_decode_event(
            DecodeEvent {
                update: crate::decoder::DecodeUpdate::Maintenance,
                busy: false,
                token: 2,
            },
            &mut storage,
        );
        assert!(
            !app.has_background_work(),
            "newer acknowledgement idles worker"
        );
    }

    #[test]
    fn failed_rtc_write_stays_pending_and_latest_request_wins() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let mut app = app(&mut storage);
        let older = Clock::new(9, 15).expect("clock");
        let newer = Clock::new(9, 16).expect("clock");

        app.clock_write_pending = Some(older);
        assert_eq!(app.pending_clock_write(), Some(older));
        // A failed shell attempt sends no acknowledgement, so peeking for the
        // next retry returns the same intent.
        assert_eq!(app.pending_clock_write(), Some(older));

        app.clock_write_pending = Some(newer);
        app.ack_clock_write(older);
        assert_eq!(
            app.pending_clock_write(),
            Some(newer),
            "an older completion cannot clear the newer write"
        );
        app.ack_clock_write(newer);
        assert_eq!(app.pending_clock_write(), None);
    }

    #[test]
    fn grayscale_present_has_one_legal_hardware_order_and_rebases_the_base() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let mut app = gray_app(&mut storage);
        let mut fb = FrameBuffer::new(DeviceModel::X3.geometry(), Rotation::Portrait);
        let mut panel = RecordingPanel::new(None);

        assert_eq!(
            ready(app.render_if_needed(&mut fb, &mut panel, &mut storage)),
            Ok(Some(RefreshMode::Full))
        );
        assert_eq!(
            panel.ops,
            [
                PanelOp::Base,
                PanelOp::Lsb,
                PanelOp::Msb,
                PanelOp::Refresh,
                PanelOp::Rebase,
            ]
        );
        assert_eq!(
            panel.base_fingerprint, panel.rebase_fingerprint,
            "the final RAM rebase must reproduce the exact BW base"
        );
    }

    #[test]
    fn deferred_frame_finishes_before_the_next_panel_operation() {
        let geometry = DeviceModel::X3.geometry();
        let bits = std::vec![0; geometry.frame_bytes()];
        let frame = PackedFrame::new(&bits, geometry).expect("packed frame");
        let mut panel = RecordingPanel::new(None);

        ready(panel.trigger_frame(frame, RefreshMode::Fast)).expect("trigger");
        ready(panel.push_frame(frame, RefreshMode::Half)).expect("drained push");

        assert_eq!(panel.ops, [PanelOp::Base, PanelOp::Finish, PanelOp::Base]);
    }

    #[test]
    fn finish_frame_is_idempotent() {
        let geometry = DeviceModel::X3.geometry();
        let bits = std::vec![0; geometry.frame_bytes()];
        let frame = PackedFrame::new(&bits, geometry).expect("packed frame");
        let mut panel = RecordingPanel::new(None);

        ready(panel.trigger_frame(frame, RefreshMode::Fast)).expect("trigger");
        ready(panel.finish_frame()).expect("first finish");
        ready(panel.finish_frame()).expect("idempotent finish");

        assert_eq!(panel.ops, [PanelOp::Base, PanelOp::Finish]);
    }

    #[test]
    fn a_failure_at_any_grayscale_hardware_phase_never_commits() {
        const PREVIOUS_FRAME: ReaderPageState = ReaderPageState {
            restored: true,
            text_present: true,
            images: 2,
            missing_images: 0,
        };
        let expected = [
            PanelOp::Base,
            PanelOp::Lsb,
            PanelOp::Msb,
            PanelOp::Refresh,
            PanelOp::Rebase,
        ];

        for fail_at in 0..expected.len() {
            let mut storage = crate::book::SyncEnv::new(MemStorage::default());
            let mut app = gray_app(&mut storage);
            app.presented_reader_page = Some(PREVIOUS_FRAME);
            let mut fb = FrameBuffer::new(DeviceModel::X3.geometry(), Rotation::Portrait);
            let mut panel = RecordingPanel::new(Some(fail_at));

            assert_eq!(
                ready(app.render_if_needed(&mut fb, &mut panel, &mut storage)),
                Err(PanelError),
                "failure {fail_at} must propagate"
            );
            assert_eq!(panel.ops, expected[..=fail_at]);
            assert_eq!(
                app.presented_reader_page,
                Some(PREVIOUS_FRAME),
                "failure {fail_at} committed pending presentation state"
            );
            assert!(
                app.needs_render(),
                "failure {fail_at} must requeue the uncommitted frame"
            );
        }
    }

    #[test]
    fn decode_advances_only_inside_the_panel_busy_boundary() {
        let body = "<p>one two three four five six seven eight nine ten</p>".repeat(1_000);
        let epub = crate::book::build_test_epub(&[("chapter", &body)]);
        let mut memory = MemStorage::default();
        memory.seed("/busy.epub", &epub);
        let mut storage = crate::book::SyncEnv::new(memory);
        let env = storage.clone();
        let mut pool = crate::book::InflatePool::new();
        let mut app = app(&mut storage);
        let mut decoder = crate::decoder::DecodeService::new(DeviceModel::X3, &env);
        assert!(app.open_book_for_benchmark(
            "/busy.epub",
            Position::default(),
            true,
            &mut storage,
            &mut pool,
            &env,
        ));
        assert!(app.has_background_work());

        let app = Mutex::new(app);
        let mut fb = FrameBuffer::new(DeviceModel::X3.geometry(), Rotation::Portrait);
        let job = {
            let mut app = app.lock().expect("app lock");
            app.prepare_present(&mut fb, &mut storage)
                .expect("prepared frame")
        };
        let PreparedPresent::Bw(job) = job else {
            panic!("the X3 decode banner is BW");
        };
        let order = Rc::new(RefCell::new(std::vec::Vec::new()));
        let mut panel = RecordingPanel::at_boundary(order.clone());
        let mut overlap = || {
            assert_eq!(
                *order.borrow(),
                [BoundaryOp::Transport, BoundaryOp::Busy],
                "overlap ran outside the panel BUSY boundary"
            );
            order.borrow_mut().push(BoundaryOp::Overlap);
            let before = {
                let app = app.try_lock().expect("panel future must not own App");
                app.background_progress_token()
            };
            let after = {
                for _ in 0..128 {
                    {
                        let mut app = app.try_lock().expect("decoder command handoff is short");
                        while let Some(command) = app.take_decode_command() {
                            decoder.command(command);
                        }
                    }
                    let mut decode_cx = TaskContext::from_waker(Waker::noop());
                    if decoder.poll(&mut decode_cx).is_ready() {
                        decoder.run(&mut storage, &mut pool);
                        if let Some(event) = decoder.take_event() {
                            app.try_lock()
                                .expect("decoder result handoff is short")
                                .handle_decode_event(event, &mut storage);
                        }
                    }
                    let token = app
                        .try_lock()
                        .expect("decoder never owns App")
                        .background_progress_token();
                    if token != before {
                        break;
                    }
                }
                app.try_lock()
                    .expect("decoder never owns App")
                    .background_progress_token()
            };
            assert_ne!(after, before, "decode machine made no progress during BUSY");
        };
        let mut push = std::boxed::Box::pin(job.push_overlapping(&fb, &mut panel, &mut overlap));
        let mut panel_cx = TaskContext::from_waker(Waker::noop());
        assert!(matches!(push.as_mut().poll(&mut panel_cx), Poll::Pending));
        assert_eq!(
            *order.borrow(),
            [BoundaryOp::Transport, BoundaryOp::Busy, BoundaryOp::Overlap],
            "post-BUSY transport started before the panel wait completed"
        );

        let commit = match push.as_mut().poll(&mut panel_cx) {
            Poll::Ready(Ok(commit)) => commit,
            Poll::Ready(Err(error)) => panic!("panel error: {error:?}"),
            Poll::Pending => panic!("panel stayed busy after its one pending poll"),
        };
        drop(push);
        assert_eq!(
            *order.borrow(),
            [
                BoundaryOp::Transport,
                BoundaryOp::Busy,
                BoundaryOp::Overlap,
                BoundaryOp::PostTransport
            ],
            "panel transport did not resume after overlap completed"
        );
        assert_eq!(
            app.lock().expect("app lock").commit_present(commit),
            RefreshMode::Fast
        );
    }
}
