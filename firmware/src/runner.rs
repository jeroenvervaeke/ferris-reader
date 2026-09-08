//! The async shell around [`App`]: event channel + main loop + serial debug.
//!
//! This lives in the firmware crate (not ferris-core) on purpose: the queue
//! depth, mutex flavor, and loop policy are firmware wiring decisions, and
//! keeping them here keeps ferris-core to its charter — no executors, no
//! channels, no time. Producer tasks (input, tickers) feed the channel via
//! `try_send`; [`run_app`] consumes it.
//!
//! The loop also serves a **serial debug channel** over the same
//! USB-Serial-JTAG the logs go out on, so an agent or developer can drive the
//! device without touching the buttons: inject presses, dump the current scene
//! as structured data, dump the pre-layout widget tree, capture the framebuffer,
//! and toggle a per-render trace.
//! The command grammar and the scene/framebuffer serializers are the pure,
//! host-tested `ferris_core::debug` half; [`crate::debug_wire`] owns the wire
//! I/O while this module owns app actions and presentation.

use alloc::boxed::Box;
use core::fmt::Write;

use embassy_futures::select::{select, select6, Either, Either6};
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::{Channel, TrySendError};
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::i2c::master::I2c;
use esp_hal::usb_serial_jtag::{UsbSerialJtagRx, UsbSerialJtagTx};
use esp_hal::Blocking;
use esp_println::println;
use ferris_core::activity::Event;
use ferris_core::app::PreparedPresent;
use ferris_core::debug::{self, DebugCommand};
use ferris_core::decoder::{DecodeCommand, DecodeEvent, DecodeService};
use ferris_core::present::{Decision, Observed, Presenter, Wake, RENDER_DEBOUNCE_MS};
use ferris_core::render::Dimensions;
use ferris_core::{App, FrameBuffer, ReaderContentsState};
use ferris_hal::{
    mcu_light_sleep_allowed, Button, Clock, DeviceModel, EinkPanel, InputEvent, PanelSlot,
    RefreshMode, Storage,
};

use crate::debug_wire::{self, CommandLine, DebugTx, Upload};
use crate::sdfs::{EnvMutex, FwEnv};

/// Depth of the input event queue. Button events are tiny; 16 is generous
/// for a human mashing buttons while a refresh is in flight.
pub const EVENT_QUEUE_DEPTH: usize = 16;

/// How often the sensor task samples the I2C peripherals (BQ27220 fuel gauge +
/// DS3231 RTC). Sub-minute so the clock indicator's minute is never more than
/// this stale (the core only repaints on a minute rollover); the battery's
/// state of charge drifts far slower than this but re-reading it is nearly free.
/// ponytail: a fixed 20s poll can lag the true minute boundary by up to 20s;
/// align to the boundary (sleep `60 - seconds`) if that ever matters.
const SENSOR_POLL: Duration = Duration::from_secs(20);
const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");
const GIT_COMMIT: &str = env!("FERRIS_GIT_COMMIT");
const GIT_DIRTY: &str = env!("FERRIS_GIT_DIRTY");
const TREE_FINGERPRINT: &str = env!("FERRIS_TREE_FINGERPRINT");
const WEB_FLASH_HEALTH: u32 = 0x4652_4f4b;
const WEB_FLASH_HEALTH_ADDR: *mut u32 = 0x5000_1ff4 as *mut u32;

fn mark_web_flash_healthy() {
    // SAFETY: the reviewed bootloader reserves this custom RTC word outside
    // its CRC and clears it immediately before every verified app launch. The
    // fence publishes the RTC store before the following USB acknowledgement.
    unsafe {
        WEB_FLASH_HEALTH_ADDR.write_volatile(WEB_FLASH_HEALTH);
        core::arch::asm!("fence iorw, iorw", options(nostack));
    }
}

fn write_firmware_identity(tx: &mut DebugTx<'_>) -> core::fmt::Result {
    write!(
        tx,
        "[DBG] status firmware_version={FIRMWARE_VERSION} commit={GIT_COMMIT} image_id="
    )?;
    let image_id = crate::ESP_APP_DESC.app_elf_sha256().as_ptr();
    for offset in 0..32 {
        // SAFETY: `image_id` points to the static descriptor's 32-byte array,
        // and this loop stays in bounds. Volatile reads are required because
        // the image tool patches the post-link bytes; ordinary loads could be
        // folded from the Rust initializer, which is intentionally all zero.
        let byte = unsafe { core::ptr::read_volatile(image_id.add(offset)) };
        write!(tx, "{byte:02x}")?;
    }
    write!(tx, " ")
}

#[derive(Clone, Copy, Default)]
struct TtfrSd {
    read_us: u64,
    read_bytes: u64,
    write_us: u64,
    write_bytes: u64,
    metadata_us: u64,
}

impl TtfrSd {
    fn add(&mut self, stats: (u32, u32, u32, u32, u32)) {
        self.read_us = self.read_us.saturating_add(u64::from(stats.0));
        self.read_bytes = self.read_bytes.saturating_add(u64::from(stats.1));
        self.write_us = self.write_us.saturating_add(u64::from(stats.2));
        self.write_bytes = self.write_bytes.saturating_add(u64::from(stats.3));
        self.metadata_us = self.metadata_us.saturating_add(u64::from(stats.4));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TocBenchPhase {
    Page,
    Menu,
    Contents,
    WarmSetup,
    WarmMenu,
    WarmContents,
    Resume,
}

#[derive(Clone, Copy)]
struct TocBenchMetric {
    elapsed_ms: u64,
    present_ms: u64,
    refresh_fast: u32,
    refresh_half: u32,
    refresh_full: u32,
    sd: TtfrSd,
}

struct TocBenchResult {
    load_ms: u64,
    open: TocBenchMetric,
    warm_load_us: u64,
    warm: TocBenchMetric,
    resume: TocBenchMetric,
    decoding_at_open: bool,
    decode_resumed: bool,
}

impl TocBenchResult {
    fn write(&self, tx: &mut DebugTx<'_>) {
        let _ = writeln!(
            tx,
            "[TOCBENCH] result load_ms={} open_ms={} warm_load_us={} warm_open_ms={} resume_ms={} present_ms={} warm_present_ms={} refresh_fast={} refresh_half={} refresh_full={} warm_refresh_fast={} warm_refresh_half={} warm_refresh_full={} decoding_at_open={} decode_resumed={} open_sd_r_ms={} open_sd_r_bytes={} open_sd_w_ms={} open_sd_w_bytes={} open_sd_m_ms={} warm_sd_r_ms={} warm_sd_r_bytes={} warm_sd_w_ms={} warm_sd_w_bytes={} warm_sd_m_ms={} resume_sd_r_ms={} resume_sd_r_bytes={} resume_sd_w_ms={} resume_sd_w_bytes={} resume_sd_m_ms={}",
            self.load_ms,
            self.open.elapsed_ms,
            self.warm_load_us,
            self.warm.elapsed_ms,
            self.resume.elapsed_ms,
            self.open.present_ms,
            self.warm.present_ms,
            self.open.refresh_fast,
            self.open.refresh_half,
            self.open.refresh_full,
            self.warm.refresh_fast,
            self.warm.refresh_half,
            self.warm.refresh_full,
            self.decoding_at_open,
            self.decode_resumed,
            self.open.sd.read_us / 1_000,
            self.open.sd.read_bytes,
            self.open.sd.write_us / 1_000,
            self.open.sd.write_bytes,
            self.open.sd.metadata_us / 1_000,
            self.warm.sd.read_us / 1_000,
            self.warm.sd.read_bytes,
            self.warm.sd.write_us / 1_000,
            self.warm.sd.write_bytes,
            self.warm.sd.metadata_us / 1_000,
            self.resume.sd.read_us / 1_000,
            self.resume.sd.read_bytes,
            self.resume.sd.write_us / 1_000,
            self.resume.sd.write_bytes,
            self.resume.sd.metadata_us / 1_000,
        );
    }
}

/// One forced-cold Contents run. Setup is deliberately unmeasured: timing
/// starts only after the target page and its Menu are already on glass.
struct TocBenchRun {
    phase: TocBenchPhase,
    started: Option<Instant>,
    present_us: u64,
    refresh_fast: u32,
    refresh_half: u32,
    refresh_full: u32,
    sd: TtfrSd,
    load_ms: Option<u64>,
    open: Option<TocBenchMetric>,
    warm_load_us: Option<u64>,
    warm: Option<TocBenchMetric>,
    decoding_at_open: bool,
}

impl TocBenchRun {
    fn new() -> Self {
        Self {
            phase: TocBenchPhase::Page,
            started: None,
            present_us: 0,
            refresh_fast: 0,
            refresh_half: 0,
            refresh_full: 0,
            sd: TtfrSd::default(),
            load_ms: None,
            open: None,
            warm_load_us: None,
            warm: None,
            decoding_at_open: false,
        }
    }

    fn begin_interval(&mut self) {
        self.started = Some(Instant::now());
        self.present_us = 0;
        self.refresh_fast = 0;
        self.refresh_half = 0;
        self.refresh_full = 0;
        self.sd = TtfrSd::default();
    }

    fn add_sd(&mut self, stats: (u32, u32, u32, u32, u32)) {
        if self.started.is_some() {
            self.sd.add(stats);
        }
    }

    fn add_present(&mut self, elapsed: Duration) {
        if self.started.is_some() {
            self.present_us = self.present_us.saturating_add(elapsed.as_micros());
        }
    }

    fn add_refresh(&mut self, mode: RefreshMode) {
        if self.started.is_none() {
            return;
        }
        match mode {
            RefreshMode::Fast => self.refresh_fast = self.refresh_fast.saturating_add(1),
            RefreshMode::Half => self.refresh_half = self.refresh_half.saturating_add(1),
            RefreshMode::Full => self.refresh_full = self.refresh_full.saturating_add(1),
        }
    }

    fn finish_interval(&self) -> Option<TocBenchMetric> {
        Some(TocBenchMetric {
            elapsed_ms: self.started?.elapsed().as_millis(),
            present_ms: self.present_us / 1_000,
            refresh_fast: self.refresh_fast,
            refresh_half: self.refresh_half,
            refresh_full: self.refresh_full,
            sd: self.sd,
        })
    }

    fn needs_step(&self) -> bool {
        matches!(
            self.phase,
            TocBenchPhase::WarmSetup | TocBenchPhase::WarmContents
        )
    }
}

/// One debug TTFR run. The timer begins immediately before Confirm enters the
/// app and is sampled only after the panel present future returns.
struct TtfrRun {
    started: Instant,
    first_present_ms: Option<u64>,
    readable_ms: Option<u64>,
    present_us: u64,
    refresh_fast: u32,
    refresh_half: u32,
    refresh_full: u32,
    cache_ready_at_start: Option<bool>,
    direct: bool,
    sd: TtfrSd,
}

impl TtfrRun {
    fn new(direct: bool) -> Self {
        crate::profile::start();
        Self {
            started: Instant::now(),
            first_present_ms: None,
            readable_ms: None,
            present_us: 0,
            refresh_fast: 0,
            refresh_half: 0,
            refresh_full: 0,
            cache_ready_at_start: None,
            direct,
            sd: TtfrSd::default(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis()
    }

    fn add_sd(&mut self, stats: (u32, u32, u32, u32, u32)) {
        self.sd.add(stats);
    }

    fn add_present(&mut self, elapsed: Duration) {
        self.present_us = self.present_us.saturating_add(elapsed.as_micros());
    }

    fn add_refresh(&mut self, mode: RefreshMode) {
        match mode {
            RefreshMode::Fast => self.refresh_fast = self.refresh_fast.saturating_add(1),
            RefreshMode::Half => self.refresh_half = self.refresh_half.saturating_add(1),
            RefreshMode::Full => self.refresh_full = self.refresh_full.saturating_add(1),
        }
    }

    /// Report newly crossed milestones. Returns true after TTFR-complete.
    fn sample(&mut self, app: &App, elapsed_ms: u64, tx: &mut DebugTx<'_>) -> bool {
        if self.cache_ready_at_start.is_none() {
            self.cache_ready_at_start = app.benchmark_cache_ready();
        }
        let Some(page) = app.reader_page_state() else {
            return false;
        };
        self.first_present_ms.get_or_insert(elapsed_ms);
        if self.readable_ms.is_none() && page.readable() {
            self.readable_ms = Some(elapsed_ms);
            self.write_metric(tx, "readable", elapsed_ms, page.images, page.missing_images);
        }
        if page.complete() {
            crate::profile::stop();
            let first = self.first_present_ms.unwrap_or(elapsed_ms);
            let readable = self.readable_ms.unwrap_or(elapsed_ms);
            // The aggregate profile is framed before `complete`, because the
            // host returns as soon as it sees that final TTFR metric.
            crate::profile::write_report(tx);
            let _ = writeln!(
                tx,
                "[TTFR] phases open={}ms target={}ms images={}ms present={}ms refresh_fast={} refresh_half={} refresh_full={} cache_ready={}",
                first,
                readable.saturating_sub(first),
                elapsed_ms.saturating_sub(readable),
                self.present_us / 1_000,
                self.refresh_fast,
                self.refresh_half,
                self.refresh_full,
                self.cache_ready_at_start.unwrap_or(false),
            );
            if !self.direct {
                if let Some((path, position, target_mode)) = app.reader_open_identity() {
                    let target_mode = match target_mode {
                        ferris_core::book::TargetMode::Canonical => "canonical",
                        ferris_core::book::TargetMode::FastFragment => "fast-fragment",
                    };
                    let _ = writeln!(
                        tx,
                        "[TTFR] fixture position={}.{} target={} book={}",
                        position.block, position.within, target_mode, path,
                    );
                }
            }
            // Complete is the final framed record; the host may return as soon
            // as it sees this line, so every auxiliary phase record precedes it.
            self.write_metric(tx, "complete", elapsed_ms, page.images, page.missing_images);
            return true;
        }
        false
    }

    fn write_metric(
        &self,
        tx: &mut DebugTx<'_>,
        milestone: &str,
        elapsed_ms: u64,
        images: u16,
        missing_images: u16,
    ) {
        let _ = writeln!(
            tx,
            "[TTFR] {milestone} ms={elapsed_ms} images={images} missing={missing_images} sd_r={}ms/{}B sd_w={}ms/{}B sd_m={}ms",
            self.sd.read_us / 1_000,
            self.sd.read_bytes,
            self.sd.write_us / 1_000,
            self.sd.write_bytes,
            self.sd.metadata_us / 1_000,
        );
    }
}

/// The input event channel type shared between the input driver (producer)
/// and [`run_app`] (consumer).
pub type EventChannel = Channel<CriticalSectionRawMutex, Event, EVENT_QUEUE_DEPTH>;

/// The application state, owned by the UI loop except for short presentation
/// commits. The decoder task communicates only through the channels below.
pub type AppMutex = embassy_sync::mutex::Mutex<NoopRawMutex, App>;

pub type DecodeCommandChannel = Channel<CriticalSectionRawMutex, DecodeCommand, 1>;
pub type DecodeEventChannel = Channel<CriticalSectionRawMutex, DecodeEvent, 1>;

/// Wakes the decode task when new background work may exist (a book opened,
/// an event handled). Coalescing — only "look again" matters.
pub type DecodeKick = Signal<CriticalSectionRawMutex, u32>;

/// Completion side of [`DecodeKick`]. Request IDs make a panel BUSY window
/// wait for its own decode slice rather than accepting a stale completion.
pub type DecodeDone = Signal<CriticalSectionRawMutex, u32>;

/// The sole owner of EPUB builders, page-map builders, and predecode policy.
/// One kick advances one bounded slice; commands and value-only results cross
/// channels, so the task never locks or borrows [`App`].
#[embassy_executor::task]
pub async fn decode_task(
    model: DeviceModel,
    env: &'static EnvMutex,
    commands: &'static DecodeCommandChannel,
    events: &'static DecodeEventChannel,
    kick: &'static DecodeKick,
    done: &'static DecodeDone,
) {
    let factory = FwEnv(env);
    // Embassy stores task locals in static RAM, which comes directly out of
    // the main stack reservation. Keep the stateful service on the heap.
    let mut decoder = Box::new(DecodeService::new(model, &factory));
    loop {
        let request = kick.wait().await;
        while let Ok(command) = commands.try_receive() {
            decoder.command(command);
        }
        if decoder.has_work() {
            core::future::poll_fn(|cx| decoder.poll(cx)).await;
            let mut env = env.lock().await;
            let (storage, pool) = &mut *env;
            decoder.run(storage, pool);
            drop(env);
            if let Some(event) = decoder.take_event() {
                if events.try_send(event).is_err() {
                    panic!("decoder event left undrained");
                }
            }
        }
        done.signal(request);
    }
}

/// Carries a user-set time from [`run_app`] to [`sensor_task`], which owns the
/// I2C bus and so is the only task that can write the RTC. A `Signal` (not a
/// channel) is right: only the latest set matters, and setting the clock is
/// rare, so a coalescing one-slot signal never backs up.
pub type ClockSetSignal = Signal<CriticalSectionRawMutex, Clock>;

/// Poll the X3's I2C peripherals and feed the app ambient device state on the
/// shared channel — a producer task like the input driver, so `run_app` stays
/// untouched. Each pass reads the BQ27220 fuel gauge (`Event::Battery`) and the
/// DS3231 RTC (`Event::Clock`); the first pass is immediate (both indicators
/// populate near boot), then one every [`SENSOR_POLL`]. Owns the I2C bus: it is
/// the only runtime I2C user (the IMU is read once at boot for future
/// orientation features; there is no runtime accelerometer consumer yet). The
/// reads are blocking but tiny (a few registers each), negligible against the
/// multi-second panel refreshes the executor juggles. A per-chip read failure
/// just logs and leaves that indicator on its last value.
#[embassy_executor::task]
pub async fn sensor_task(
    mut i2c: I2c<'static, Blocking>,
    events: &'static EventChannel,
    clock_set: &'static ClockSetSignal,
) {
    let mut pending_clock = None;
    loop {
        match crate::probe::read_battery(&mut i2c) {
            Some(reading) => {
                println!(
                    "[BAT] BQ27220: {}% {}mV {}mA",
                    reading.percent, reading.millivolts, reading.milliamps
                );
                events.send(Event::Battery(reading)).await;
            }
            None => println!("[BAT] BQ27220 read failed"),
        }
        match crate::probe::read_clock(&mut i2c) {
            Some(clock) => {
                println!("[RTC] DS3231: {clock}");
                events.send(Event::Clock(clock)).await;
            }
            None => println!("[RTC] DS3231 read failed"),
        }
        // Wait out the poll interval, but wake early to service a set request
        // (the user set the clock in Settings). After writing, the loop falls
        // through and re-reads, so the indicator picks up the new time at once.
        match select(Timer::after(SENSOR_POLL), clock_set.wait()).await {
            Either::First(()) => {}
            Either::Second(clock) => pending_clock = Some(clock),
        }
        if let Some(clock) = pending_clock {
            if crate::probe::write_clock(&mut i2c, clock) {
                println!("[RTC] set to {clock}");
                pending_clock = None;
                events.send(Event::ClockWritten(clock)).await;
            } else {
                println!("[RTC] set failed; retrying after the next poll");
            }
        }
    }
}

/// How long input must go quiet before the loop presents the coalesced frame
/// — the [`Presenter`]'s debounce interval, in embassy time. The reset-on-
/// each-press semantics, and why bursts coalesce, are documented on
/// [`ferris_core::present`]; the length is shared with the emulator's
/// virtual-time mode so both pace identically.
const RENDER_DEBOUNCE: Duration = Duration::from_millis(RENDER_DEBOUNCE_MS);

/// What one iteration of the main loop resolved to: input, a serial command,
/// background decode, or one of the shell's deadlines.
#[allow(clippy::large_enum_variant)] // one bounded command; boxing would add hot-path heap use
enum LoopAction {
    Event(Event),
    Command(Result<DebugCommand, &'static str>),
    Decoder,
    Background,
    Benchmark,
    Render,
    InactivityTimeout,
    LightSleepReady,
}

#[derive(Clone, Copy)]
struct PresentResult {
    mode: RefreshMode,
    decode_progressed: bool,
}

#[derive(Clone, Copy)]
struct DecodeWindow {
    kick: &'static DecodeKick,
    done: &'static DecodeDone,
    request: Option<u32>,
}

impl DecodeWindow {
    fn has_request(self) -> bool {
        self.request.is_some()
    }

    /// Start exactly one requested decode slice inside a panel driver's
    /// declared BUSY window.
    fn start(self) {
        if let Some(request) = self.request {
            self.kick.signal(request);
        }
    }

    /// Wait for that exact slice after post-refresh panel RAM sync, before App
    /// state is inspected or committed.
    async fn finish(self) {
        if let Some(request) = self.request {
            wait_for_decode(self.done, request).await;
        }
    }
}

async fn wait_for_decode(done: &'static DecodeDone, request: u32) {
    loop {
        if done.wait().await == request {
            return;
        }
    }
}

fn flush_decode_commands(app: &mut App, commands: &'static DecodeCommandChannel) {
    while let Some(command) = app.take_decode_command() {
        if let Err(TrySendError::Full(command)) = commands.try_send(command) {
            app.return_decode_command(command);
            break;
        }
    }
}

fn apply_decode_events(
    app: &mut App,
    storage: &mut dyn Storage,
    events: &'static DecodeEventChannel,
) -> bool {
    let mut applied = false;
    while let Ok(event) = events.try_receive() {
        applied = true;
        app.handle_decode_event(event, storage);
    }
    applied
}

async fn synchronize_decoder(
    app_mutex: &'static AppMutex,
    env_mutex: &'static EnvMutex,
    commands: &'static DecodeCommandChannel,
    events: &'static DecodeEventChannel,
) -> bool {
    let first = events.try_receive().ok();
    let applied = first.is_some();
    let mut app = app_mutex.lock().await;
    if let Some(event) = first {
        let mut env = env_mutex.lock().await;
        let (storage, _pool) = &mut *env;
        app.handle_decode_event(event, storage);
        apply_decode_events(&mut app, storage, events);
    }
    flush_decode_commands(&mut app, commands);
    applied
}

/// Main application loop: receive events (buttons *or* serial commands),
/// update state, repaint, persist.
///
/// Input and repaint are decoupled: every event updates `App` state at once,
/// but the *repaint* is debounced ([`RENDER_DEBOUNCE`]) so a burst of physical
/// presses coalesces into a single panel flash on the final state instead of
/// walking the multi-second e-ink refresh through every intermediate frame.
/// Standby/power transitions, light-sleep resume presses, and scripted serial
/// commands bypass the debounce and present immediately (a wake must feel
/// responsive; tooling expects a `shot` right after a `press` to capture the
/// new frame).
///
/// Runs until the panel reports a transport error — the shell decides what
/// recovery means (currently: log + panic with backtrace during bring-up).
/// The panel's busy waits are awaited here, so producer tasks keep running
/// during refreshes.
///
/// Settings persistence happens here because it is shell wiring: the core
/// flags a change (`pending_settings`), the shell owns the storage.
/// Saved after the repaint so the screen responds before the ~ms-scale SD
/// write; writes only happen on an actual value change, and a failed save
/// (no card) is logged — the in-memory settings keep working.
///
/// Owns the panel (by value, not `&mut`): sleep/wake is a consuming
/// typestate, so the loop parks whichever type it holds in a [`PanelSlot`]
/// and mirrors [`App::is_sleeping`] onto it before the MCU enters deep sleep.
#[allow(clippy::too_many_arguments)]
pub async fn run_app<'d, P: EinkPanel>(
    app_mutex: &'static AppMutex,
    env_mutex: &'static EnvMutex,
    decode_commands: &'static DecodeCommandChannel,
    decode_events: &'static DecodeEventChannel,
    kick: &'static DecodeKick,
    done: &'static DecodeDone,
    events: &'static EventChannel,
    clock_set: &'static ClockSetSignal,
    fb: &mut FrameBuffer,
    mut panel: P,
    mut rx: UsbSerialJtagRx<'d, Blocking>,
    tx: UsbSerialJtagTx<'d, Blocking>,
) -> Result<core::convert::Infallible, P::Error> {
    let mut tx = DebugTx::new(tx);
    let mut line = CommandLine::new();
    let mut trace = false;
    let mut upload: Option<Upload> = None;
    let mut ttfr: Option<TtfrRun> = None;
    let mut tocbench: Option<TocBenchRun> = None;
    let mut clock_sent = None;
    let mut decode_request = 0u32;
    let factory = FwEnv(env_mutex);

    // Initial boot splash paint.
    let initial = {
        let mut app = app_mutex.lock().await;
        let mut env = env_mutex.lock().await;
        let (storage, _pool) = &mut *env;
        let progress = app.background_progress_token();
        app.prepare_present(fb, storage).map(|job| (job, progress))
    };
    if let Some((job, progress)) = initial {
        let _ = run_present_job(
            app_mutex,
            env_mutex,
            fb,
            &mut panel,
            job,
            progress,
            DecodeWindow {
                kick,
                done,
                request: None,
            },
            decode_events,
        )
        .await?;
    }
    tx.begin();
    let _ = writeln!(
        tx,
        "[DBG] serial debug ready: press|long <btn>, rotate <pose>, time HH:MM, gray, scene, tree, shot, trace on|off, ttfr, benchmark <cache> <position> <path>, tocbench <position> <path>, ls|get|rm|mkdir|stat <path>"
    );
    tx.flush();
    let mut slot = PanelSlot::Awake(panel);
    // The present-vs-debounce-vs-hold decisions are the pure, host-tested
    // [`Presenter`] (see `ferris_core::present` for the policy and its
    // regression tests); this loop only feeds it real instants and obeys.
    let mut presenter: Presenter<Instant> = Presenter::new();
    let mut last_input = Instant::now();
    let mut inactivity_setting = app_mutex.lock().await.settings().inactivity_timeout;
    loop {
        let decoder_updated =
            synchronize_decoder(app_mutex, env_mutex, decode_commands, decode_events).await;
        // Snapshot the two state-dependent wake sources as plain `Copy` locals
        // so the select futures below borrow neither `app` nor `presenter`.
        let deadline = presenter
            .pending_since()
            .map(|since| since + RENDER_DEBOUNCE);
        let (has_background, sleeping, current_inactivity_setting, light_sleep_delay) = {
            let app = app_mutex.lock().await;
            let settings = app.settings();
            (
                app.has_background_work(),
                app.is_sleeping(),
                settings.inactivity_timeout,
                settings.light_sleep_delay,
            )
        };
        if current_inactivity_setting != inactivity_setting {
            inactivity_setting = current_inactivity_setting;
            last_input = Instant::now();
        }
        let inactivity_deadline = if sleeping {
            None
        } else {
            inactivity_setting
                .milliseconds()
                .map(|ms| last_input + Duration::from_millis(ms))
        };
        let light_sleep_deadline =
            last_input + Duration::from_millis(light_sleep_delay.milliseconds());
        let light_sleep_ready = Instant::now() >= light_sleep_deadline;
        let background_request = if has_background {
            // Reserve a slice, but start it only if the background branch wins.
            // Starting here races panel transport when another branch wins.
            decode_request = decode_request.wrapping_add(1);
            Some(decode_request)
        } else {
            None
        };
        // Six racing wake sources, highest priority first:
        //  1. an input event (button or sensor sample) off the channel,
        //  2. a typed serial debug command,
        //  3. a decoder handoff or render deadline — present the new frame,
        //  4. the configured user-inactivity deadline,
        //  5. a bounded background decode slice, only while work is pending,
        //  6. the configured idle delay before light sleep is allowed.
        // Timed/conditional branches collapse to a never-ready future when
        // inactive, so the select simply ignores them. `yield_now` (not a ready
        // future) keeps decoding strictly below input: it only wins after the
        // producer tasks have had a turn, so decoding never starves input.
        // During a multi-second panel refresh below we are not in this select,
        // so events buffer in the channel and commands in the JTAG FIFO and are
        // drained next time around — fine at both cadences.
        let repaint_due = async {
            if decoder_updated {
                false
            } else {
                match deadline {
                    Some(at) => Timer::at(at).await,
                    None => core::future::pending::<()>().await,
                }
                true
            }
        };
        let background = async {
            if has_background {
                yield_now().await
            } else {
                core::future::pending::<()>().await
            }
        };
        let inactivity_due = async {
            match inactivity_deadline {
                Some(at) => Timer::at(at).await,
                None => core::future::pending::<()>().await,
            }
        };
        let light_sleep_due = async {
            if light_sleep_ready {
                core::future::pending::<()>().await
            } else {
                Timer::at(light_sleep_deadline).await
            }
        };
        let light_sleeps_before = crate::power::light_sleep_count();
        let action = if tocbench.as_ref().is_some_and(TocBenchRun::needs_step) {
            LoopAction::Benchmark
        } else {
            crate::power::set_light_sleep_allowed(mcu_light_sleep_allowed(
                light_sleep_ready,
                has_background,
                ttfr.is_some() || tocbench.is_some(),
            ));
            let selected = select6(
                events.receive(),
                debug_wire::next_command(&mut rx, &mut line),
                repaint_due,
                inactivity_due,
                background,
                light_sleep_due,
            )
            .await;
            crate::power::set_light_sleep_allowed(false);
            match selected {
                Either6::First(event) => LoopAction::Event(event),
                Either6::Second(command) => LoopAction::Command(command),
                Either6::Third(deadline) => {
                    if deadline {
                        LoopAction::Render
                    } else {
                        LoopAction::Decoder
                    }
                }
                Either6::Fourth(()) => LoopAction::InactivityTimeout,
                Either6::Fifth(()) => LoopAction::Background,
                Either6::Sixth(()) => LoopAction::LightSleepReady,
            }
        };
        let resumed_from_light_sleep = crate::power::light_sleep_count() != light_sleeps_before;
        if matches!(&action, LoopAction::Background) {
            let request = background_request.expect("background action has a decode request");
            kick.signal(request);
            wait_for_decode(done, request).await;
        }
        let mut app = app_mutex.lock().await;
        // Apply value-only decoder results while storage is available; the
        // decoder task never locks App.
        let mut env = env_mutex.lock().await;
        let (storage, pool) = &mut *env;
        apply_decode_events(&mut app, storage, decode_events);
        let was_device_mode = (app.is_standby(), app.is_sleeping());
        let wake = match &action {
            LoopAction::Event(Event::PhysicalInput(_)) if resumed_from_light_sleep => Wake::Resume,
            LoopAction::Event(_) => Wake::Event,
            LoopAction::Command(Ok(DebugCommand::Ttfr)) => Wake::Event,
            LoopAction::Command(_) => Wake::Command,
            LoopAction::Decoder => Wake::Background,
            LoopAction::Background => Wake::Background,
            LoopAction::Benchmark => Wake::Command,
            LoopAction::Render => Wake::Deadline,
            LoopAction::InactivityTimeout => Wake::Event,
            LoopAction::LightSleepReady => Wake::Event,
        };
        // A failed settings write stays pending. Retry on the coarse heartbeat
        // even when it produces no repaint; background decode slices must not
        // turn an unavailable card into a tight write/log loop.
        let retry_settings = matches!(&action, LoopAction::Event(Event::Tick));
        // A screen query (scene/tree/shot) answers *after* the pending frame
        // presents below, so what it reports is exactly what the glass shows —
        // not app state the debounce hasn't painted yet.
        let mut deferred_query: Option<DebugCommand> = None;
        let perf_label: &str = match &action {
            LoopAction::Event(_) => "event",
            LoopAction::Command(_) => "command",
            LoopAction::Decoder => "decoder",
            LoopAction::Background => "bg",
            LoopAction::Benchmark => "tocbench",
            LoopAction::Render => "render",
            LoopAction::InactivityTimeout => "inactivity",
            LoopAction::LightSleepReady => "light-sleep-ready",
        };
        let was_background = matches!(&action, LoopAction::Background);
        // Fold in work the decode task completed between main-loop actions
        // before resetting the per-action counters. In particular, SD work
        // continues while the panel BUSY future is awaited; discarding this
        // snapshot made TTFR's cumulative totals miss that I/O.
        let pending_sd = crate::sdstats::take_stats();
        if let Some(run) = &mut ttfr {
            run.add_sd(pending_sd);
        }
        if let Some(run) = &mut tocbench {
            run.add_sd(pending_sd);
        }
        let perf_t0 = Instant::now();
        let mut toc_setup_failed = false;
        match action {
            LoopAction::Event(event) => {
                if matches!(event, Event::PhysicalInput(_)) {
                    last_input = Instant::now();
                }
                app.handle_event(event, storage, pool, &factory);
                // Drain any presses that piled up in the channel while the last
                // repaint was in flight and fold them into this same debounce,
                // so the burst lands as one frame. State updates here
                // immediately; only the *repaint* waits for the deadline.
                // `try_receive` is non-blocking, so this stops the instant the
                // channel is empty.
                while let Ok(event) = events.try_receive() {
                    if matches!(event, Event::PhysicalInput(_)) {
                        last_input = Instant::now();
                    }
                    app.handle_event(event, storage, pool, &factory);
                }
            }
            LoopAction::Command(command) => match command {
                Ok(query @ (DebugCommand::Scene | DebugCommand::Tree | DebugCommand::Shot)) => {
                    deferred_query = Some(query);
                }
                Ok(DebugCommand::Benchmark {
                    disable_cache,
                    position,
                    path,
                }) => {
                    tx.begin();
                    if ttfr.is_some() || tocbench.is_some() {
                        let _ = writeln!(tx, "[TTFR] error: benchmark already running");
                    } else if app.reader_cleanup_pending() {
                        let _ = writeln!(tx, "[TTFR] error: reader cleanup pending");
                    } else {
                        // Keep the fields flat: retaining Position's nested
                        // formatter measurably regresses X3 TTFR.
                        let _ = writeln!(
                            tx,
                            "[TTFR] start cache={} measurement=direct refresh=fast-only font_size=2 image_tones=0 text_antialias=false rotation=Portrait book={} position={}.{} commit={} dirty={} fingerprint={}",
                            if disable_cache { "disabled" } else { "enabled" },
                            path.as_str(),
                            position.block,
                            position.within,
                            GIT_COMMIT,
                            GIT_DIRTY,
                            TREE_FINGERPRINT,
                        );
                        tx.flush();
                        ttfr = Some(TtfrRun::new(true));
                        if !app.open_book_for_benchmark(
                            path.as_str(),
                            position,
                            disable_cache,
                            storage,
                            pool,
                            &factory,
                        ) {
                            crate::profile::stop();
                            ttfr = None;
                            let _ = writeln!(tx, "[TTFR] error: benchmark open failed");
                        } else if let Some(run) = &mut ttfr {
                            run.cache_ready_at_start = app.benchmark_cache_ready();
                        }
                    }
                    tx.flush();
                }
                Ok(DebugCommand::TocBenchmark { position, path }) => {
                    tx.begin();
                    if ttfr.is_some() || tocbench.is_some() {
                        let _ = writeln!(tx, "[TOCBENCH] error: benchmark already running");
                    } else {
                        // See the TTFR log above: avoid retaining the nested
                        // Position formatter in firmware.
                        let _ = writeln!(
                            tx,
                            "[TOCBENCH] start cache=disabled book={} position={}.{} commit={} dirty={} fingerprint={}",
                            path.as_str(),
                            position.block,
                            position.within,
                            GIT_COMMIT,
                            GIT_DIRTY,
                            TREE_FINGERPRINT,
                        );
                        tx.flush();
                        tocbench = Some(TocBenchRun::new());
                        if !app.open_book_for_benchmark(
                            path.as_str(),
                            position,
                            true,
                            storage,
                            pool,
                            &factory,
                        ) {
                            tocbench = None;
                            let _ = writeln!(tx, "[TOCBENCH] error: benchmark open failed");
                        }
                    }
                    tx.flush();
                }
                Ok(DebugCommand::Ttfr) => {
                    tx.begin();
                    if tocbench.is_some() || ttfr.is_some() {
                        let _ = writeln!(tx, "[TTFR] error: benchmark already running");
                    } else if app.current_activity_tag()
                        != ferris_core::activity::ActivityTag::Library
                    {
                        let _ = writeln!(tx, "[TTFR] error: open the Library first");
                    } else if app.reader_cleanup_pending() {
                        // The host retries this outside the timed interval.
                        let _ = writeln!(tx, "[TTFR] error: reader cleanup pending");
                    } else {
                        // This command stands in for the user's Library
                        // Confirm, so it also restarts the inactivity window.
                        // Direct benchmarks remain diagnostic automation.
                        last_input = Instant::now();
                        let settings = app.settings();
                        // Ack before starting: a slow or absent host cannot add
                        // TX backpressure to the measured interval.
                        let _ = writeln!(
                            tx,
                            "[TTFR] start cache={} measurement=production refresh=normal-ui font_size={} image_tones={} text_antialias={} rotation={:?} commit={} dirty={} fingerprint={}",
                            if settings.disable_cache {
                                "disabled"
                            } else {
                                "enabled"
                            },
                            settings.font_size.index(),
                            settings.image_tones as u8,
                            settings.text_antialias,
                            app.rotation(),
                            GIT_COMMIT,
                            GIT_DIRTY,
                            TREE_FINGERPRINT,
                        );
                        tx.flush();
                        ttfr = Some(TtfrRun::new(false));
                        app.handle_event(
                            Event::Action(InputEvent::Press(Button::Confirm)),
                            storage,
                            pool,
                            &factory,
                        );
                        if let Some(run) = &mut ttfr {
                            run.cache_ready_at_start = app.benchmark_cache_ready();
                        }
                    }
                    tx.flush();
                }
                other => {
                    let status = matches!(&other, Ok(DebugCommand::Status));
                    tx.begin();
                    handle_command(
                        other,
                        &mut app,
                        fb,
                        &mut tx,
                        storage,
                        pool,
                        &factory,
                        &mut trace,
                        &mut upload,
                    );
                    let flushed = tx.flush();
                    if status && flushed && !tx.gave_up() {
                        mark_web_flash_healthy();
                        let _ = writeln!(tx, "[DBG] status complete");
                        tx.flush();
                    }
                }
            },
            LoopAction::Benchmark => {
                if tocbench
                    .as_ref()
                    .is_some_and(|run| run.phase == TocBenchPhase::WarmSetup)
                {
                    if app.park_contents_for_benchmark() {
                        if let Some(run) = &mut tocbench {
                            run.phase = TocBenchPhase::WarmMenu;
                        }
                        app.handle_event(
                            Event::Action(InputEvent::Press(Button::Confirm)),
                            storage,
                            pool,
                            &factory,
                        );
                    } else {
                        toc_setup_failed = true;
                    }
                }
            }
            LoopAction::Background => app.run_background(storage, pool),
            LoopAction::Decoder => {}
            LoopAction::Render => {}
            LoopAction::InactivityTimeout => {
                last_input = Instant::now();
                app.handle_event(Event::InactivityTimeout, storage, pool, &factory);
            }
            LoopAction::LightSleepReady => {}
        }
        let perf_ms = perf_t0.elapsed().as_millis();
        let action_sd = crate::sdstats::take_stats();
        if let Some(run) = &mut ttfr {
            run.add_sd(action_sd);
        }
        if let Some(run) = &mut tocbench {
            run.add_sd(action_sd);
            if was_background
                && run.phase == TocBenchPhase::Contents
                && run.load_ms.is_none()
                && app.reader_contents_state() == Some(ReaderContentsState::Open)
            {
                run.load_ms = Some(perf_ms);
            }
        }
        let toc_failed = toc_setup_failed
            || (tocbench.as_ref().is_some_and(|run| {
                matches!(
                    run.phase,
                    TocBenchPhase::Contents | TocBenchPhase::WarmContents
                )
            }) && matches!(
                app.reader_contents_state(),
                Some(ReaderContentsState::Closed | ReaderContentsState::Menu)
            ));
        if toc_failed {
            tocbench = None;
            app.close_benchmark_clean();
            tx.begin();
            let _ = writeln!(tx, "[TOCBENCH] error: contents unavailable");
            tx.flush();
        }
        let mut toc_result = None;
        if was_background
            && app.reader_contents_state() == Some(ReaderContentsState::Closed)
            && tocbench
                .as_ref()
                .is_some_and(|run| run.phase == TocBenchPhase::Resume)
        {
            if let Some(run) = &tocbench {
                if let (Some(load_ms), Some(open), Some(warm_load_us), Some(warm), Some(resume)) = (
                    run.load_ms,
                    run.open,
                    run.warm_load_us,
                    run.warm,
                    run.finish_interval(),
                ) {
                    toc_result = Some(TocBenchResult {
                        load_ms,
                        open,
                        warm_load_us,
                        warm,
                        resume,
                        decoding_at_open: run.decoding_at_open,
                        decode_resumed: app.benchmark_decode_active(),
                    });
                }
            }
            tocbench = None;
            app.close_benchmark_clean();
        }
        if let Some(result) = toc_result {
            tx.begin();
            result.write(&mut tx);
            tx.flush();
        }
        if perf_ms > 40 {
            // The SD split attributes the action's wall time to blocking I/O
            // vs CPU: `sd_r`/`sd_w` are data read/write time and volume,
            // `sd_m` is metadata (path walks, len, existence). What's left of
            // `perf_ms` is decode/layout CPU — the ceiling any I/O overlap
            // (#41) could recover.
            let (r_us, r_bytes, w_us, w_bytes, m_us) = action_sd;
            println!(
                "[DBG] perf {perf_label} {perf_ms}ms sd_r={}ms/{}B sd_w={}ms/{}B sd_m={}ms bg={} heap_free={}",
                r_us / 1000,
                r_bytes,
                w_us / 1000,
                w_bytes,
                m_us / 1000,
                app.has_background_work(),
                esp_alloc::HEAP.free()
            );
        }
        // A set-clock commit (from Settings) hands the time to the sensor task,
        // the only owner of the I2C bus, to write to the RTC. Handled every
        // iteration (not gated on presenting) so the write is prompt.
        match app.pending_clock_write() {
            Some(clock) if clock_sent != Some(clock) => {
                clock_set.signal(clock);
                clock_sent = Some(clock);
            }
            None => clock_sent = None,
            _ => {}
        }
        // Hand the policy what the app observed; it decides present vs hold
        // (route changes, standby/power transitions, and state-changing commands
        // bypass the debounce — see `ferris_core::present`).
        let observed = Observed {
            navigated: app.take_navigated(),
            defer_navigation_presentation: app.defer_navigation_presentation(),
            needs_render: app.needs_render(),
            device_mode_changed: (app.is_standby(), app.is_sleeping()) != was_device_mode,
        };
        let decision = presenter.decide(wake, observed, Instant::now());
        if decision == Decision::Dirty && trace {
            // The app has a new frame the glass does not show yet; a
            // `rendered` line follows when it presents. The gap between the two
            // is exactly the window where a state dump would disagree with the
            // screen.
            tx.begin();
            let _ = writeln!(tx, "[TRACE] dirty activity={}", app.current_activity());
            tx.flush();
        }
        let presented = decision == Decision::Present;
        let sleeping = app.is_sleeping();
        flush_decode_commands(&mut app, decode_commands);
        let progress_before = app.background_progress_token();
        let render_t0 = Instant::now();
        let prepared = if presented {
            app.prepare_present(fb, storage)
        } else {
            None
        };
        let render_elapsed = render_t0.elapsed();
        let present_decode_request = if prepared.is_some() && app.has_background_work() {
            // Reserve a fresh ID whose future is polled only at the panel
            // driver's bus-free BUSY boundary.
            decode_request = decode_request.wrapping_add(1);
            Some(decode_request)
        } else {
            None
        };

        // Panel typestate transitions and frame pushes must never retain either
        // shared guard. Gray render phases briefly reacquire App and ENV inside
        // `run_present_job`, then release both before their next panel await.
        drop(env);
        drop(app);

        // Mirror the app's sleep flag onto the panel typestate *around* the
        // render: wake before it (the queued Full flash lands on a woken panel),
        // deep-sleep after it (the power-off frame is on glass before the controller
        // sleeps — the e-ink then holds that frame at zero power). The [POWER]
        // lines go through DebugTx so they serialize with command responses.
        if presented && slot.is_asleep() && !sleeping {
            tx.begin();
            let _ = writeln!(tx, "[POWER] waking the panel");
            tx.flush();
            slot = slot.sync(false).await?;
        }

        let mut present_result = None;
        let mut present_elapsed = None;
        let mut render_sd = None;
        let mut elapsed_ms = None;
        if presented {
            if let (Some(panel), Some(job)) = (slot.awake_mut(), prepared) {
                let present_t0 = Instant::now();
                present_result = run_present_job(
                    app_mutex,
                    env_mutex,
                    fb,
                    panel,
                    job,
                    progress_before,
                    DecodeWindow {
                        kick,
                        done,
                        request: present_decode_request,
                    },
                    decode_events,
                )
                .await?;
                // Capture the metric boundary immediately after panel BUSY
                // completes, before serial output or scene inspection.
                present_elapsed = Some(render_elapsed + present_t0.elapsed());
                elapsed_ms = ttfr.as_ref().map(TtfrRun::elapsed_ms);
                // Rendering can stream banded image pixels from SD. Fold those
                // reads in at the same exact boundary as before this split.
                render_sd = Some(crate::sdstats::take_stats());
            }
        }

        if !slot.is_asleep() && sleeping {
            tx.begin();
            let _ = writeln!(tx, "[POWER] deep-sleeping the panel");
            tx.flush();
            slot = slot.sync(true).await?;
        }

        let mut app = app_mutex.lock().await;
        let mut env = env_mutex.lock().await;
        let (storage, pool) = &mut *env;
        let rendered = present_result.map(|result| result.mode);
        if trace {
            if let Some(result) = present_result {
                // `fb=` fingerprints the exact frame pushed to the glass
                // (compare with a `scene` dump's header to prove the dump
                // matches what is displayed).
                tx.begin();
                let _ = writeln!(
                    tx,
                    "[TRACE] rendered mode={:?} activity={} fb=0x{:08x}",
                    result.mode,
                    app.current_activity(),
                    fb.content_hash()
                );
                let _ = writeln!(
                    tx,
                    "[TRACE] panel-wait decode_progressed={}",
                    result.decode_progressed
                );
                tx.flush();
            }
        }
        if let (Some(present_elapsed), Some(render_sd)) = (present_elapsed, render_sd) {
            if let Some(run) = &mut ttfr {
                run.add_sd(render_sd);
                run.add_present(present_elapsed);
                if let Some(mode) = rendered {
                    run.add_refresh(mode);
                    tx.begin();
                    let complete = run.sample(
                        &app,
                        elapsed_ms.unwrap_or_else(|| run.elapsed_ms()),
                        &mut tx,
                    );
                    let direct = run.direct;
                    if complete {
                        ttfr = None;
                        if direct {
                            app.close_benchmark();
                        }
                    }
                    tx.flush();
                }
            }
            let mut toc_input = None;
            if let Some(run) = &mut tocbench {
                run.add_sd(render_sd);
                run.add_present(present_elapsed);
                if let Some(mode) = rendered {
                    run.add_refresh(mode);
                    match run.phase {
                        TocBenchPhase::Page
                            if app.reader_page_state().is_some_and(|page| page.restored) =>
                        {
                            run.decoding_at_open = app.benchmark_decode_active();
                            run.phase = TocBenchPhase::Menu;
                            toc_input = Some(Button::Confirm);
                        }
                        TocBenchPhase::Menu
                            if app.reader_contents_state() == Some(ReaderContentsState::Menu) =>
                        {
                            run.begin_interval();
                            run.phase = TocBenchPhase::Contents;
                            toc_input = Some(Button::Confirm);
                        }
                        TocBenchPhase::Contents
                            if app.reader_contents_state() == Some(ReaderContentsState::Open) =>
                        {
                            run.load_ms.get_or_insert(0);
                            run.open = run.finish_interval();
                            run.phase = TocBenchPhase::WarmSetup;
                        }
                        TocBenchPhase::WarmMenu
                            if app.reader_contents_state() == Some(ReaderContentsState::Menu) =>
                        {
                            run.begin_interval();
                            run.phase = TocBenchPhase::WarmContents;
                            toc_input = Some(Button::Confirm);
                        }
                        TocBenchPhase::WarmContents
                            if app.reader_contents_state() == Some(ReaderContentsState::Open) =>
                        {
                            run.warm = run.finish_interval();
                            run.begin_interval();
                            run.phase = TocBenchPhase::Resume;
                            toc_input = Some(Button::Back);
                        }
                        _ => {}
                    }
                }
            }
            if let Some(button) = toc_input {
                let measure_warm = tocbench
                    .as_ref()
                    .is_some_and(|run| run.phase == TocBenchPhase::WarmContents);
                let input_t0 = Instant::now();
                app.handle_event(
                    Event::Action(InputEvent::Press(button)),
                    storage,
                    pool,
                    &factory,
                );
                if measure_warm {
                    if let Some(run) = &mut tocbench {
                        run.warm_load_us = Some(input_t0.elapsed().as_micros());
                    }
                }
            }
        }
        // A decoder result can land during panel BUSY, after the presenter
        // consumed the frame that was current at the start. Arm its follow-up
        // repaint now; without a separate background job there may be no other
        // wake before the light-sleep timer.
        if rendered.is_some() && app.needs_render() && presenter.pending_since().is_none() {
            let decision = presenter.decide(
                Wake::Background,
                Observed {
                    needs_render: true,
                    ..Observed::default()
                },
                Instant::now(),
            );
            debug_assert_eq!(decision, Decision::Dirty);
        }
        // First attempt after the repaint; if it fails, the next dwell tick
        // retries without requiring another edit or repaint.
        if presented || retry_settings {
            if let Some(settings) = app.pending_settings() {
                match settings.save_to(storage) {
                    Ok(()) => {
                        app.ack_settings_saved(settings);
                        println!("[SETTINGS] saved");
                    }
                    Err(e) => println!("[SETTINGS] save failed: {e:?}"),
                }
            }
        }
        // Answer a deferred screen query now that the frame above is on glass.
        if let Some(query) = deferred_query {
            tx.begin();
            handle_command(
                Ok(query),
                &mut app,
                fb,
                &mut tx,
                storage,
                pool,
                &factory,
                &mut trace,
                &mut upload,
            );
            tx.flush();
        }
        if sleeping {
            let resume =
                crate::power::ResumeState::capture(app.current_activity_tag(), app.rotation());
            drop(env);
            drop(app);
            tx.begin();
            let _ = writeln!(tx, "[POWER] MCU deep sleep resume={resume:?}");
            tx.flush();
            crate::power::enter_deep_sleep(resume);
        }
    }
}

/// Drive one prepared single-buffer presentation without holding App or ENV
/// across a panel future. Short render phases reacquire APP then ENV; typed
/// gray jobs expose only the next legal base/LSB/MSB/refresh/rebase step.
#[allow(clippy::too_many_arguments)]
async fn run_present_job<P: EinkPanel>(
    app_mutex: &'static AppMutex,
    env_mutex: &'static EnvMutex,
    fb: &mut FrameBuffer,
    panel: &mut P,
    job: PreparedPresent,
    progress_before: u64,
    decode: DecodeWindow,
    decode_events: &'static DecodeEventChannel,
) -> Result<Option<PresentResult>, P::Error> {
    let mode = job.mode();
    match job {
        PreparedPresent::Bw(job) => {
            let commit = if decode.has_request() {
                let mut overlap = move || decode.start();
                job.push_overlapping(fb, panel, &mut overlap).await
            } else {
                job.push(fb, panel).await
            };
            decode.finish().await;
            let commit = commit?;
            let mut app = app_mutex.lock().await;
            let mut env = env_mutex.lock().await;
            let (storage, _pool) = &mut *env;
            apply_decode_events(&mut app, storage, decode_events);
            let decode_progressed = app.background_progress_token() != progress_before;
            let mode = app.commit_present(commit);
            Ok(Some(PresentResult {
                mode,
                decode_progressed,
            }))
        }
        PreparedPresent::Gray(job) => {
            let job = if decode.has_request() {
                let mut overlap = move || decode.start();
                job.push_base_overlapping(fb, panel, &mut overlap).await
            } else {
                job.push_base(fb, panel).await
            };
            decode.finish().await;
            let job = job?;
            let (job, decode_progressed) = {
                let mut app = app_mutex.lock().await;
                let mut env = env_mutex.lock().await;
                let (storage, _pool) = &mut *env;
                apply_decode_events(&mut app, storage, decode_events);
                let decode_progressed = app.background_progress_token() != progress_before;
                let Ok(job) = app.render_gray_lsb(job, fb, storage) else {
                    app.cancel_present(mode);
                    return Ok(None);
                };
                (job, decode_progressed)
            };
            let job = job.push_lsb(fb, panel).await?;
            let job = {
                let mut app = app_mutex.lock().await;
                let mut env = env_mutex.lock().await;
                let (storage, _pool) = &mut *env;
                let Ok(job) = app.render_gray_msb(job, fb, storage) else {
                    app.cancel_present(mode);
                    return Ok(None);
                };
                job
            };
            let job = job.push_msb(fb, panel).await?;
            let job = job.refresh(panel).await?;
            let job = {
                let mut app = app_mutex.lock().await;
                let mut env = env_mutex.lock().await;
                let (storage, _pool) = &mut *env;
                let Ok(job) = app.render_gray_rebase(job, fb, storage) else {
                    app.cancel_present(mode);
                    return Ok(None);
                };
                job
            };
            let commit = job.rebase(fb, panel).await?;
            let mut app = app_mutex.lock().await;
            let mode = app.commit_present(commit);
            Ok(Some(PresentResult {
                mode,
                decode_progressed,
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_command(
    command: Result<DebugCommand, &'static str>,
    app: &mut App,
    fb: &FrameBuffer,
    tx: &mut DebugTx<'_>,
    storage: &mut dyn Storage,
    pool: &mut ferris_core::book::InflatePool,
    factory: &dyn ferris_core::book::EnvFactory,
    trace: &mut bool,
    upload: &mut Option<Upload>,
) {
    let command = match command {
        Ok(command) => command,
        Err(reason) => {
            let _ = writeln!(tx, "[DBG] error: {reason}");
            return;
        }
    };
    match command {
        // Injected as a physical press, so the app's front-button remap runs
        // exactly as it would for the real ADC-ladder input.
        DebugCommand::Inject(input) => {
            app.handle_event(Event::PhysicalInput(input), storage, pool, factory);
            let _ = writeln!(tx, "[DBG] injected {input:?}");
        }
        DebugCommand::Back => {
            app.handle_event(
                Event::Action(InputEvent::Press(Button::Back)),
                storage,
                pool,
                factory,
            );
            let _ = writeln!(tx, "[DBG] logical back");
        }
        DebugCommand::Scene => {
            let (width, height) = fb.size();
            let elements = app.scene(Dimensions { width, height });
            let _ = debug::write_scene(tx, &elements, fb.content_hash());
        }
        DebugCommand::Tree => {
            let (width, height) = fb.size();
            let tree = app.widget_tree(Dimensions { width, height });
            let _ = debug::write_tree(tx, &tree, width);
        }
        DebugCommand::Shot => debug_wire::write_shot(tx, fb),
        DebugCommand::Trace(on) => {
            *trace = on;
            // The allocator's OOM tracer rides the same toggle: on to diagnose
            // a freeze, off by default so the trough's graceful refusals don't
            // flood serial or slow the decode with per-failure stack walks.
            crate::OOM_TRACE.store(on, core::sync::atomic::Ordering::Relaxed);
            let _ = writeln!(tx, "[DBG] trace {}", if on { "on" } else { "off" });
        }
        // Queues a Full flash; the render after this command repaints the
        // screen in the new rotation (the loop renders every iteration).
        DebugCommand::Rotate(rotation) => {
            app.set_rotation(rotation);
            let _ = writeln!(tx, "[DBG] rotate {rotation:?}");
        }
        // Delivered exactly like a DS3231 poll would, so the clock indicator and
        // its minute-rollover repaint are testable without the real chip.
        DebugCommand::Clock(clock) => {
            app.handle_event(Event::Clock(clock), storage, pool, factory);
            let _ = writeln!(tx, "[DBG] time {clock}");
        }
        // Pushes the grayscale test card; `press back` leaves it. The present
        // that follows runs the full base → planes → gray-refresh → rebase
        // sequence on the panel.
        DebugCommand::Gray => {
            app.open_gray_card(storage, pool, factory);
            let _ = writeln!(tx, "[DBG] gray card opened");
        }
        DebugCommand::Status => {
            let _ = write_firmware_identity(tx);
            let _ = writeln!(
                tx,
                "{} heap_free={} light_sleeps={}",
                app.debug_status(),
                esp_alloc::HEAP.free(),
                crate::power::light_sleep_count()
            );
        }
        DebugCommand::Ttfr | DebugCommand::Benchmark { .. } | DebugCommand::TocBenchmark { .. } => {
            // Intercepted in `run_app`, where the timer and cross-iteration SD
            // totals live. Keeping the arm here makes the exhaustive match
            // robust if a future caller bypasses that dispatch.
            let _ = writeln!(tx, "[TTFR] error: measurement unavailable");
        }
        command @ (DebugCommand::PutBegin { .. }
        | DebugCommand::PutChunk(_)
        | DebugCommand::PutEnd
        | DebugCommand::Ls(_)
        | DebugCommand::Get(_)
        | DebugCommand::Rm(_)
        | DebugCommand::Mkdir(_)
        | DebugCommand::Stat(_)) => {
            debug_wire::handle_transfer(command, tx, storage, upload);
        }
    }
}
