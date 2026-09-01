//! Xteink X3/X4 emulator.
//!
//! Runs the real `ferris-core` application against emulated peripherals:
//! an [`EmulatedPanel`] that records every frame and refresh, and a device
//! profile that models what actually differs between the X3 and the X4.
//!
//! Two modes:
//! - **Headless** ([`Emulator`]): synchronous, deterministic; drives `App`
//!   directly for UI-flow tests. No window, no clock, no flakiness. Presents
//!   after every event; wrap it in [`PacedEmulator`] to present on the
//!   firmware's debounced cadence with virtual time instead.
//! - **Interactive** (`ferris-emulator` binary): serves the screen and
//!   buttons to a browser so a human can click through the UI.

mod env;
mod paced;
mod panel;
mod profile;
mod snapshot;
mod storage;

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use ferris_core::activity::{Ctx, Event};
use ferris_core::decoder::DecodeService;
use ferris_core::render::{Dimensions, Element};
use ferris_core::{App, FrameBuffer, ReaderPageState, Rotation, Settings};
use ferris_hal::{
    BatteryReading, Button, Clock, EinkPanel, InputEvent, PanelSlot, RefreshMode, Storage,
};

pub use env::HostEnv;
pub use paced::PacedEmulator;
pub use panel::{EmulatedPanel, GrayOverlay, RecordedFrame, SleepingEmulatedPanel};
pub use profile::{DeviceProfile, RefreshTimings};
pub use storage::{
    CountingStorage, DirStorage, LatencyModel, MemoryStorage, StorageMetrics, StorageProbe,
};

/// Errors the emulator can report.
#[derive(Debug, PartialEq, Eq)]
pub enum EmulatorError {
    /// The device profile has no RTC (X4) so a clock reading cannot exist.
    NoRtc,
}

impl fmt::Display for EmulatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmulatorError::NoRtc => {
                write!(f, "device profile has no RTC; clock input impossible")
            }
        }
    }
}

impl std::error::Error for EmulatorError {}

/// The screen as the reader sees it: logical (rotation-applied) grayscale
/// pixels, 0 = black ink, 255 = white paper, row-major.
pub struct GrayFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// The 8-bit value of a light-gray pixel in a composed [`GrayFrame`].
pub const LIGHT_GRAY: u8 = 170;
/// The 8-bit value of a dark-gray pixel in a composed [`GrayFrame`].
pub const DARK_GRAY: u8 = 85;

impl GrayFrame {
    /// Extract the logical (rotation-applied) screen from a framebuffer:
    /// 0 = black ink, 255 = white paper, row-major. The one place framebuffer
    /// pixels become a gray frame, shared by the emulator and the serial debug
    /// CLI so a captured device frame matches an emulated one.
    #[must_use]
    pub fn from_framebuffer(fb: &FrameBuffer) -> Self {
        let (width, height) = fb.size();
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                pixels.push(if fb.pixel(x, y) { 0u8 } else { 255u8 });
            }
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    /// Encode as an 8-bit grayscale PNG (shared by snapshots and the web
    /// front-end).
    #[must_use]
    pub fn to_png(&self) -> Vec<u8> {
        snapshot::encode_png(self)
    }

    /// Write the frame as a PNG to `path`, creating parent directories. The one
    /// screenshot path shared by snapshot files, the web front-end, and the
    /// serial debug CLI, so every captured frame renders identically.
    pub fn save_png(&self, path: &Path) -> std::io::Result<()> {
        snapshot::write_png(self, path)
    }
}

/// Resolve a future that must not actually await (the emulated panel).
/// Polling once with a no-op waker keeps the harness synchronous and
/// deterministic — no executor, no time.
fn expect_ready<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    match fut.as_mut().poll(&mut Context::from_waker(waker)) {
        Poll::Ready(value) => value,
        Poll::Pending => unreachable!("EmulatedPanel::push_frame never awaits"),
    }
}

/// Deterministic harness around the real application core.
pub struct Emulator {
    profile: DeviceProfile,
    app: App,
    decoder: DecodeService,
    fb: FrameBuffer,
    /// Awake or asleep panel — the shared [`PanelSlot`] typestate parking the
    /// firmware loop also uses, so tests exercise the exact wiring the device
    /// runs (a frame push on a sleeping panel is unrepresentable here too).
    /// `None` only transiently inside [`Self::sync_panel`] (the consuming
    /// transition needs ownership), never observable elsewhere.
    panel: Option<PanelSlot<EmulatedPanel>>,
    env: HostEnv,
    /// True once the user has set the clock in Settings. The interactive
    /// front-end's host-time thread stops pushing readings after this, so a
    /// manually-set time sticks (there is no writable chip to persist it to,
    /// unlike the firmware DS3231).
    clock_overridden: bool,
}

impl Emulator {
    pub fn new(profile: DeviceProfile) -> Self {
        Self::with_storage(profile, Box::new(MemoryStorage::new()))
    }

    /// Boot against a specific storage medium — what the firmware shell
    /// does with the SD card. Settings load from it here (corrupt or
    /// absent → defaults) and every change an activity commits is
    /// persisted back to it.
    pub fn with_storage(profile: DeviceProfile, storage: Box<dyn Storage + Send>) -> Self {
        // Boot allocates like the firmware boot does — pools and buffers are
        // carved while the (possibly arena-limited) heap is whole (#53). The
        // scope is a no-op unless a memory test armed a device arena; see
        // `ferris-devheap`.
        let _dev = ferris_devheap::device_scope();
        let env = HostEnv::new(storage);
        let factory = env.clone();
        let settings = env.with_sync(|s, _| Settings::load_from(s).unwrap_or_default());
        let panel = EmulatedPanel::new(profile);
        let app = env.with_sync(|s, pool| {
            App::new(
                Ctx {
                    model: profile.model,
                    storage: s,
                    pool,
                    env: &factory,
                },
                settings,
            )
        });
        let decoder = DecodeService::new(profile.model, &factory);
        let mut emu = Self {
            profile,
            app,
            decoder,
            // The buffer takes its geometry from the panel, so the pair
            // cannot disagree about dimensions.
            fb: FrameBuffer::new(panel.geometry(), Rotation::Portrait),
            panel: Some(PanelSlot::Awake(panel)),
            env,
            clock_overridden: false,
        };
        // Paint the boot splash, like the shell does on power-on.
        emu.present();
        emu
    }

    /// The storage medium, for seeding and asserting file state in tests.
    pub fn storage(&mut self) -> &mut dyn Storage {
        &mut self.env
    }

    /// The app's live settings — for asserting persistence and remap state.
    pub fn settings(&self) -> Settings {
        self.app.settings()
    }

    pub fn profile(&self) -> &DeviceProfile {
        &self.profile
    }

    /// Let boot complete (the shell's splash timeout, collapsed to zero time).
    pub fn finish_boot(&mut self) {
        self.dispatch(Event::Tick);
    }

    /// One shell heartbeat ([`Event::Tick`]) — the dwell signal the firmware's
    /// periodic ticker sends (the reader's autosave listens for it). Tests
    /// call it directly, so time stays deterministic.
    pub fn tick(&mut self) {
        self.dispatch(Event::Tick);
    }

    /// Enter the normal sleep state because the shell's inactivity deadline
    /// elapsed. Timekeeping stays outside the deterministic app core.
    pub fn sleep_for_inactivity(&mut self) {
        self.dispatch(Event::InactivityTimeout);
    }

    /// Press and release a button.
    pub fn press(&mut self, button: Button) {
        self.dispatch(InputEvent::Press(button).into());
    }

    /// Dispatch an already-logical action, matching firmware benchmark
    /// choreography. Unlike [`Self::press`], user button mappings do not apply.
    pub fn action(&mut self, button: Button) {
        self.dispatch(Event::Action(InputEvent::Press(button)));
    }

    /// Press-and-release a run of buttons delivered as ONE buffered burst — the
    /// presses arrive while the panel is mid-repaint, so the firmware drains
    /// them all from the input channel and handles them before a single render
    /// (see `run_app`'s `LoopAction::Event` drain loop). It coalesces to one
    /// presented frame, landing on the same state as the same presses one at a
    /// time. Use to test buffered-burst behaviour deterministically without
    /// time; [`PacedEmulator`] models the debounce side of a burst (presses
    /// spread over virtual milliseconds coalescing at the deadline).
    pub fn press_burst(&mut self, buttons: &[Button]) {
        self.dispatch_burst(buttons.iter().map(|&b| InputEvent::Press(b).into()));
    }

    /// Long-press a button.
    pub fn long_press(&mut self, button: Button) {
        self.dispatch(InputEvent::LongPress(button).into());
    }

    /// Open the grayscale test card — the emulator twin of the serial `gray`
    /// debug command (see [`ferris_core::App::open_gray_card`]). Presents the
    /// full gray sequence at once; `press(Button::Back)` leaves the card.
    pub fn open_gray_card(&mut self) {
        let _dev = ferris_devheap::device_scope();
        let factory = self.env.clone();
        let env = self.env.clone();
        env.with_sync(|s, pool| self.app.open_gray_card(s, pool, &factory));
        self.settle();
    }

    /// Rotate the logical screen — the emulator's stand-in for physically
    /// turning the device (a future firmware would drive this from the IMU).
    /// A change repaints in the new orientation, so the served preview and
    /// its aspect ratio follow.
    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.app.set_rotation(rotation);
        self.present();
    }

    /// The current logical screen rotation.
    pub fn rotation(&self) -> Rotation {
        self.app.rotation()
    }

    /// Feed a battery reading, mirroring how the firmware's X3 gauge or X4 ADC
    /// task pushes `Event::Battery`. Stores the reading without repainting (the
    /// indicator refreshes on the next real screen update), so it does not push
    /// a frame.
    pub fn set_battery(&mut self, reading: BatteryReading) -> Result<(), EmulatorError> {
        self.dispatch(Event::Battery(reading));
        Ok(())
    }

    /// Feed a wall-clock reading — only valid on models with an RTC (X3),
    /// mirroring how the firmware DS3231 task pushes `Event::Clock`. Unlike a
    /// battery reading, a minute rollover repaints the clock indicator (a
    /// quiet Fast that does not flash the whole panel), so a same-minute
    /// reading stores silently while a new minute presents a frame.
    pub fn set_clock(&mut self, clock: Clock) -> Result<(), EmulatorError> {
        if !self.profile.model.caps().rtc {
            return Err(EmulatorError::NoRtc);
        }
        self.dispatch(Event::Clock(clock));
        Ok(())
    }

    /// The app's current wall-clock reading (what the indicator shows), if any.
    pub fn clock(&self) -> Option<Clock> {
        self.app.clock()
    }

    /// Whether the user has set the clock in Settings this session — the
    /// front-end uses it to stop overwriting a manually-set time with host time.
    pub fn clock_overridden(&self) -> bool {
        self.clock_overridden
    }

    /// Whether the current screen has resumable background work pending (an EPUB
    /// still decoding in the background).
    pub fn has_background_work(&self) -> bool {
        self.app.has_background_work()
    }

    /// Run one bounded slice of background work (e.g. decoding the next chunk of
    /// an EPUB while the reader is open), presenting if it asked for a repaint.
    /// Returns whether more background work remains. Deterministic — no clock —
    /// so a test can pump decoding exactly, simulating a user reading while the
    /// book streams in.
    pub fn step_background(&mut self) -> bool {
        if !self.app.has_background_work() {
            return false;
        }
        self.background_slice();
        self.present();
        self.app.has_background_work()
    }

    /// Drive background work to completion — the "sit idle until the whole book
    /// has decoded" path.
    pub fn run_background_to_idle(&mut self) {
        while self.step_background() {}
    }

    fn dispatch(&mut self, event: Event) {
        self.feed(event);
        self.settle();
    }

    /// Feed one event into the app *without* presenting — [`PacedEmulator`]
    /// separates the two so the shared presentation policy decides when the
    /// frame lands, exactly like the firmware loop.
    pub(crate) fn feed(&mut self, event: Event) {
        let _dev = ferris_devheap::device_scope();
        let factory = self.env.clone();
        let env = self.env.clone();
        env.with_sync(|s, pool| self.app.handle_event(event, s, pool, &factory));
    }

    /// One bounded background slice without presenting — the paced
    /// counterpart of [`Self::step_background`].
    pub(crate) fn background_slice(&mut self) {
        let _dev = ferris_devheap::device_scope();
        self.decode_slice();
        let env = self.env.clone();
        env.with_sync(|s, pool| self.app.run_background(s, pool));
    }

    fn decode_slice(&mut self) {
        let _dev = ferris_devheap::device_scope();
        while let Some(command) = self.app.take_decode_command() {
            self.decoder.command(command);
        }
        if self.decoder.has_work() {
            let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
            if self.decoder.poll(&mut cx).is_ready() {
                let env = self.env.clone();
                env.with_sync(|s, pool| self.decoder.run(s, pool));
                if let Some(event) = self.decoder.take_event() {
                    let env = self.env.clone();
                    env.with_sync(|s, _| self.app.handle_decode_event(event, s));
                }
            }
        }
    }

    /// [`App::take_navigated`], for the paced harness's observations.
    pub(crate) fn take_navigated(&mut self) -> bool {
        self.app.take_navigated()
    }

    /// [`App::defer_navigation_presentation`], for paced observations.
    pub(crate) fn defer_navigation_presentation(&self) -> bool {
        self.app.defer_navigation_presentation()
    }

    /// [`App::needs_render`], for the paced harness's observations.
    pub(crate) fn needs_render(&self) -> bool {
        self.app.needs_render()
    }

    /// Handle a run of events as ONE buffered burst, then present once — the
    /// firmware `run_app` behaviour when presses pile in the input channel
    /// during a repaint and it drains them all before a single render. The
    /// settle tail (persist / clock-write / sleep mirror) runs once for the
    /// whole batch, exactly as the loop runs it once per iteration, and both
    /// side channels coalesce (dirty-settings and clock-write are last-write-
    /// wins), so the batch persists the same final state a single render would.
    fn dispatch_burst(&mut self, events: impl IntoIterator<Item = Event>) {
        for event in events {
            self.feed(event);
        }
        self.settle();
    }

    /// The once-per-iteration tail the firmware loop runs after handling input
    /// (after draining the burst): persist any committed settings, record a
    /// set-clock write, and mirror the sleep flag onto the panel typestate
    /// around a single present. `pub(crate)` so [`PacedEmulator`] runs the
    /// same tail when its presenter decides to present.
    pub(crate) fn settle(&mut self) {
        let _dev = ferris_devheap::device_scope();
        // The real worker starts as soon as the UI publishes a command. Give
        // the deterministic shell that same command/result handoff before its
        // synchronous present; active builders still advance only through the
        // normal background pump.
        if self.app.has_decode_commands() {
            self.decode_slice();
        }
        // Persist committed settings changes, exactly like the firmware shell
        // does at the end of a loop iteration.
        if let Some(settings) = self.app.pending_settings() {
            match settings.save_to(&mut self.env) {
                Ok(()) => self.app.ack_settings_saved(settings),
                Err(e) => eprintln!("settings save failed: {e:?}"),
            }
        }
        // A set-clock commit: the firmware writes it to the DS3231; the emulator
        // has no chip, so it just records the override (the app already updated
        // the indicator) to freeze the host-time thread on the set value.
        if let Some(clock) = self.app.pending_clock_write() {
            self.clock_overridden = true;
            self.app.ack_clock_write(clock);
        }
        // Mirror the app's sleep flag onto the panel typestate around the
        // present — the firmware loop's order: wake *before* presenting (the
        // queued Full flash lands on a woken panel), deep-sleep *after* (the
        // power-off frame is on glass before the controller sleeps).
        if !self.app.is_sleeping() {
            self.sync_panel();
        }
        self.present();
        if self.app.is_sleeping() {
            self.sync_panel();
        }
    }

    /// Drive the panel typestate to match [`App::is_sleeping`]. Both
    /// transitions are infallible and immediately ready on the emulated panel.
    fn sync_panel(&mut self) {
        // take/put: the consuming transition needs ownership. Infallible —
        // the slot is only ever None inside this method.
        let slot = self.panel.take().expect("panel slot occupied");
        self.panel =
            Some(expect_ready(slot.sync(self.app.is_sleeping())).unwrap_or_else(|e| match e {}));
    }

    /// The frame recorder, whichever sleep state the panel is in. Infallible —
    /// see [`Self::sync_panel`] for the only transient None.
    fn recorder(&self) -> &EmulatedPanel {
        match self.panel.as_ref().expect("panel slot occupied") {
            PanelSlot::Awake(panel) => panel,
            PanelSlot::Asleep(panel) => panel.recorder(),
        }
    }

    fn present(&mut self) {
        let _dev = ferris_devheap::device_scope();
        let Some(PanelSlot::Awake(panel)) = self.panel.as_mut() else {
            // Deep asleep (steady state — entry paints before the slot
            // sleeps, wake transitions before this runs): swallowed events
            // request nothing, so there must be nothing to present.
            debug_assert!(
                !self.app.needs_render(),
                "core requested a render while the panel sleeps"
            );
            return;
        };
        let result = expect_ready(
            self.app
                .render_if_needed(&mut self.fb, panel, &mut self.env),
        );
        let _infallible: Option<RefreshMode> = result.unwrap_or_else(|e| match e {});
    }

    /// True while the emulated device is powered off (Power long-press or the
    /// configured inactivity timeout enters it).
    pub fn is_sleeping(&self) -> bool {
        self.app.is_sleeping()
    }

    /// True while buttons are locked or the emulated device is powered off.
    pub fn is_standby(&self) -> bool {
        self.app.is_standby()
    }

    /// How many times the panel has been deep-slept — asserts the shell
    /// wiring, not just the app flag.
    pub fn panel_sleeps(&self) -> u32 {
        self.recorder().sleeps()
    }

    /// Name of the activity currently on screen.
    pub fn activity(&self) -> &'static str {
        self.app.current_activity()
    }

    /// Read a pixel of the *displayed* frame in logical (portrait)
    /// coordinates; true = black ink.
    pub fn pixel(&self, x: u32, y: u32) -> bool {
        self.fb.pixel(x, y)
    }

    /// Logical screen size (width, height).
    pub fn screen_size(&self) -> (u32, u32) {
        self.fb.size()
    }

    /// Fraction of black pixels on screen — a cheap "is something drawn"
    /// probe for tests. Rotation-invariant, so it counts over the packed
    /// buffer directly.
    pub fn ink_coverage(&self) -> f32 {
        let black: u32 = self
            .fb
            .packed()
            .map_or(0, |f| f.bits().iter().map(|b| b.count_ones()).sum());
        let (w, h) = self.fb.size();
        black as f32 / (w * h) as f32
    }

    /// All frames pushed to the panel so far, oldest first.
    pub fn frames(&self) -> &[RecordedFrame] {
        self.recorder().frames()
    }

    /// Refresh mode of the most recent panel update.
    pub fn last_refresh(&self) -> Option<RefreshMode> {
        self.recorder().frames().last().map(|f| f.mode)
    }

    /// Total emulated display-busy time in milliseconds, from the profile's
    /// per-mode refresh timings.
    pub fn display_busy_ms(&self) -> u32 {
        self.recorder().busy_ms()
    }

    /// Save the current screen as a PNG (logical orientation, 1x scale).
    pub fn save_png(&self, path: &Path) -> std::io::Result<()> {
        self.gray_frame().save_png(path)
    }

    /// The screen as the reader sees it — for encoders and pixel diffing.
    /// If a grayscale refresh is on glass, its nudged pixels compose over the
    /// BW base at their 4-level values ([`LIGHT_GRAY`] / [`DARK_GRAY`]), so a
    /// PNG of the emulated screen shows what the panel would.
    pub fn gray_frame(&self) -> GrayFrame {
        let mut frame = GrayFrame::from_framebuffer(&self.fb);
        let Some((lsb, msb)) = self.gray_overlay_buffers() else {
            return frame;
        };
        for y in 0..frame.height {
            for x in 0..frame.width {
                if msb.pixel(x, y) {
                    let value = if lsb.pixel(x, y) {
                        DARK_GRAY
                    } else {
                        LIGHT_GRAY
                    };
                    if let Some(pixel) = frame.pixels.get_mut((y * frame.width + x) as usize) {
                        *pixel = value;
                    }
                }
            }
        }
        frame
    }

    /// The displayed tone of a logical pixel: 0 black, [`DARK_GRAY`],
    /// [`LIGHT_GRAY`], or 255 white — [`Self::pixel`]'s 4-level sibling for
    /// grayscale assertions.
    pub fn gray_pixel(&self, x: u32, y: u32) -> u8 {
        if let Some((lsb, msb)) = self.gray_overlay_buffers() {
            if msb.pixel(x, y) {
                return if lsb.pixel(x, y) {
                    DARK_GRAY
                } else {
                    LIGHT_GRAY
                };
            }
        }
        if self.fb.pixel(x, y) {
            0
        } else {
            255
        }
    }

    /// How many grayscale refreshes the panel has fired.
    /// Stop accumulating presented-frame history (keep only the latest).
    /// For memory-measuring tests — the history is host-side observability
    /// with no device equivalent.
    pub fn retain_latest_frame_only(&mut self) {
        match self.panel.as_mut().expect("panel slot occupied") {
            PanelSlot::Awake(panel) => panel.retain_latest_frame_only(),
            PanelSlot::Asleep(panel) => panel.recorder_mut().retain_latest_frame_only(),
        }
    }

    pub fn gray_refreshes(&self) -> u32 {
        self.recorder().gray_refreshes()
    }

    /// How many BW pushes needed a scrub revert because the gray sequence
    /// skipped its rebase — an extra flash on hardware, so tests pin it at 0.
    pub fn gray_reverts(&self) -> u32 {
        self.recorder().gray_reverts()
    }

    /// The gray overlay planes as logical-readable framebuffers, if a gray
    /// refresh is on glass.
    fn gray_overlay_buffers(&self) -> Option<(FrameBuffer, FrameBuffer)> {
        let overlay = self.recorder().gray_overlay()?;
        let geometry = self.fb.geometry();
        let rotation = self.fb.rotation();
        let lsb = FrameBuffer::from_packed(geometry, rotation, overlay.lsb.clone())?;
        let msb = FrameBuffer::from_packed(geometry, rotation, overlay.msb.clone())?;
        Some((lsb, msb))
    }

    /// The current scene as structured elements (activity body + chrome) — lets
    /// tests assert on layout (e.g. the battery indicator) instead of scraping
    /// pixels. Same data the serial `scene` debug command dumps on device.
    pub fn scene(&self) -> Vec<Element<'_>> {
        let (width, height) = self.fb.size();
        self.app.scene(Dimensions { width, height })
    }

    /// TTFR readiness of the reader page currently recorded on the emulated
    /// panel. The deterministic harness presents synchronously, so this has
    /// the same after-panel-completion boundary as the firmware measurement.
    pub fn reader_page_state(&self) -> Option<ReaderPageState> {
        self.app.reader_page_state()
    }
}
