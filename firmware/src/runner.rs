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
//! host-tested `ferris_core::debug` half; this module only owns the wire I/O.

use core::fmt::{self, Write};

use embassy_futures::select::{select, select4, Either, Either4};
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::i2c::master::I2c;
use esp_hal::usb_serial_jtag::{UsbSerialJtagRx, UsbSerialJtagTx};
use esp_hal::Blocking;
use esp_println::println;
use ferris_core::activity::Event;
use ferris_core::debug::{self, DebugCommand};
use ferris_core::render::Dimensions;
use ferris_core::{App, FrameBuffer};
use ferris_hal::{Clock, EinkPanel, SleepingPanel, Storage};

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

/// The input event channel type shared between the input driver (producer)
/// and [`run_app`] (consumer).
pub type EventChannel = Channel<CriticalSectionRawMutex, Event, EVENT_QUEUE_DEPTH>;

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
                println!("[RTC] DS3231: {:02}:{:02}", clock.hour(), clock.minute());
                events.send(Event::Clock(clock)).await;
            }
            None => println!("[RTC] DS3231 read failed"),
        }
        // Wait out the poll interval, but wake early to service a set request
        // (the user set the clock in Settings). After writing, the loop falls
        // through and re-reads, so the indicator picks up the new time at once.
        match select(Timer::after(SENSOR_POLL), clock_set.wait()).await {
            Either::First(()) => {}
            Either::Second(clock) => {
                if crate::probe::write_clock(&mut i2c, clock) {
                    println!("[RTC] set to {:02}:{:02}", clock.hour(), clock.minute());
                } else {
                    println!("[RTC] set failed");
                }
            }
        }
    }
}

/// How often the loop drains the serial RX FIFO while waiting. Debug commands
/// are typed by a human or a script, never latency-critical, so a lazy poll
/// keeps the loop mostly parked on the input channel.
const SERIAL_POLL: Duration = Duration::from_millis(20);

/// Longest command line accepted. No command comes close; a longer line is
/// truncated and simply fails to parse.
const CMD_MAX: usize = 64;

/// How long input must go quiet before the loop presents the coalesced frame.
/// A reset-on-each-change debounce: every state change re-arms the deadline to
/// `now + RENDER_DEBOUNCE`, so a run of rapid presses repaints *once*, only
/// after the last one settles — no intermediate frames mid-scroll. A lone press
/// waits just this long before its flash; a continuous mash shows nothing until
/// it pauses (that is the point — the panel isn't wasted redrawing states you
/// scroll straight past). Kept short so a deliberate single tap still feels
/// prompt against the panel's own multi-second refresh. Only *physical* input
/// is debounced: sleep/wake and scripted serial commands present immediately
/// (see the loop).
const RENDER_DEBOUNCE: Duration = Duration::from_millis(300);

/// What one iteration of the main loop resolved to: an input event, a serial
/// command, an idle-time background decode slice, or the render-debounce
/// deadline firing (present the coalesced frame now).
enum LoopAction {
    Event(Event),
    Command(Result<DebugCommand, &'static str>),
    Background,
    Render,
}

/// The panel as the loop owns it: awake or deep asleep. The consuming
/// typestate (`deep_sleep(self)` / `wake(self)`) makes pushing a frame to a
/// slept controller unrepresentable; this enum is where the loop parks
/// whichever type it currently holds.
enum PanelSlot<P: EinkPanel> {
    Awake(P),
    Asleep(P::Sleeping),
}

/// Main application loop: receive events (buttons *or* serial commands),
/// update state, repaint, persist.
///
/// Input and repaint are decoupled: every event updates `App` state at once,
/// but the *repaint* is debounced ([`RENDER_DEBOUNCE`]) so a burst of physical
/// presses coalesces into a single panel flash on the final state instead of
/// walking the multi-second e-ink refresh through every intermediate frame.
/// Sleep/wake transitions and scripted serial commands bypass the debounce and
/// present immediately (a mode change must show at once; tooling expects a
/// `shot` right after a `press` to capture the new frame).
///
/// Runs until the panel reports a transport error — the shell decides what
/// recovery means (currently: log + panic with backtrace during bring-up).
/// The panel's busy waits are awaited here, so producer tasks keep running
/// during refreshes.
///
/// Settings persistence happens here because it is shell wiring: the core
/// flags a change (`take_dirty_settings`), the shell owns the storage.
/// Saved after the repaint so the screen responds before the ~ms-scale SD
/// write; writes only happen on an actual value change, and a failed save
/// (no card) is logged — the in-memory settings keep working.
///
/// Owns the panel (by value, not `&mut`): sleep/wake is a consuming
/// typestate, so the loop parks whichever type it holds in a [`PanelSlot`]
/// and mirrors [`App::is_sleeping`] onto it after every action. While
/// asleep the loop still serves the event channel and the serial debug
/// channel (the core swallows everything but the Power wake press, and
/// `has_background_work` is false, so the executor parks between events).
#[allow(clippy::too_many_arguments)]
pub async fn run_app<'d, P: EinkPanel, S: Storage>(
    mut app: App,
    events: &'static EventChannel,
    clock_set: &'static ClockSetSignal,
    fb: &mut FrameBuffer,
    mut panel: P,
    storage: &mut S,
    mut rx: UsbSerialJtagRx<'d, Blocking>,
    tx: UsbSerialJtagTx<'d, Blocking>,
) -> Result<core::convert::Infallible, P::Error> {
    let mut tx = DebugTx { tx, give_up: false };
    let mut line: heapless::Vec<u8, CMD_MAX> = heapless::Vec::new();
    let mut trace = false;

    // Initial boot splash paint.
    app.render_if_needed(fb, &mut panel).await?;
    tx.begin();
    let _ = writeln!(
        tx,
        "[DBG] serial debug ready: press|long <btn>, rotate <pose>, time HH:MM, scene, tree, shot, trace on|off"
    );
    tx.flush();
    let mut slot = PanelSlot::Awake(panel);
    // `Some(t)` means a repaint is owed [`RENDER_DEBOUNCE`] after instant `t`
    // (the *most recent* un-presented change); `None` means the screen is up to
    // date. Re-armed to `now` on every change, so the repaint fires only once
    // input has been quiet for the debounce interval — a burst coalesces into
    // one frame with no intermediate renders while it is still moving.
    let mut last_change: Option<Instant> = None;
    loop {
        // Snapshot the two state-dependent wake sources as plain `Copy` locals
        // so the select futures below borrow neither `app` nor `last_change`.
        let deadline = last_change.map(|since| since + RENDER_DEBOUNCE);
        let has_background = app.has_background_work();
        // Four racing wake sources, highest priority first:
        //  1. an input event (button or sensor sample) off the channel,
        //  2. a typed serial debug command,
        //  3. the render-debounce deadline — present the coalesced frame,
        //  4. a bounded background decode slice, only while work is pending.
        // Branches 3 and 4 collapse to a never-ready `pending()` future when
        // inactive, so the select simply ignores them. `yield_now` (not a ready
        // future) keeps decoding strictly below input: it only wins after the
        // producer tasks have had a turn, so decoding never starves input.
        // During a multi-second panel refresh below we are not in this select,
        // so events buffer in the channel and commands in the JTAG FIFO and are
        // drained next time around — fine at both cadences.
        let render_due = async {
            match deadline {
                Some(at) => Timer::at(at).await,
                None => core::future::pending::<()>().await,
            }
        };
        let background = async {
            if has_background {
                yield_now().await
            } else {
                core::future::pending::<()>().await
            }
        };
        let action = match select4(
            events.receive(),
            next_command(&mut rx, &mut line),
            render_due,
            background,
        )
        .await
        {
            Either4::First(event) => LoopAction::Event(event),
            Either4::Second(command) => LoopAction::Command(command),
            Either4::Third(()) => LoopAction::Render,
            Either4::Fourth(()) => LoopAction::Background,
        };

        let was_sleeping = app.is_sleeping();
        // The debounce deadline is the one wake source that presents on its own;
        // an input event only (re-)arms it. A serial command and a sleep/wake
        // transition force a present below.
        let is_command = matches!(action, LoopAction::Command(_));
        let is_event = matches!(action, LoopAction::Event(_));
        let mut present = matches!(action, LoopAction::Render);
        // A screen query (scene/tree/shot) answers *after* the pending frame
        // presents below, so what it reports is exactly what the glass shows —
        // not app state the debounce hasn't painted yet.
        let mut deferred_query: Option<DebugCommand> = None;
        let perf_label: &str = match &action {
            LoopAction::Event(_) => "event",
            LoopAction::Command(_) => "command",
            LoopAction::Background => "bg",
            LoopAction::Render => "render",
        };
        let perf_t0 = Instant::now();
        match action {
            LoopAction::Event(event) => {
                app.handle_event(event, storage);
                // Drain any presses that piled up in the channel while the last
                // repaint was in flight and fold them into this same debounce,
                // so the burst lands as one frame. State updates here
                // immediately; only the *repaint* waits for the deadline.
                // `try_receive` is non-blocking, so this stops the instant the
                // channel is empty.
                while let Ok(event) = events.try_receive() {
                    app.handle_event(event, storage);
                }
                // A route change (push/pop/replace — opening a book, entering a
                // folder, backing out) presents immediately: the debounce exists
                // to coalesce scroll bursts *within* a screen, and holding the
                // old screen for another 300ms after a navigation just reads as
                // the device hanging.
                if app.take_navigated() {
                    present = true;
                }
            }
            LoopAction::Command(command) => match command {
                Ok(query @ (DebugCommand::Scene | DebugCommand::Tree | DebugCommand::Shot)) => {
                    deferred_query = Some(query);
                }
                other => {
                    tx.begin();
                    handle_command(other, &mut app, fb, &mut tx, storage, &mut trace);
                    tx.flush();
                }
            },
            LoopAction::Background => app.run_background(storage),
            LoopAction::Render => {}
        }
        let perf_ms = perf_t0.elapsed().as_millis();
        if perf_ms > 40 {
            println!(
                "[DBG] perf {perf_label} {perf_ms}ms bg={}",
                app.has_background_work()
            );
        }
        // A set-clock commit (from Settings) hands the time to the sensor task,
        // the only owner of the I2C bus, to write to the RTC. Handled every
        // iteration (not gated on presenting) so the write is prompt.
        if let Some(clock) = app.take_clock_write() {
            clock_set.signal(clock);
        }
        // Scripted serial commands are deliberate, one-per-iteration injections
        // that tooling (and the AI serial driver) expects reflected at once — a
        // `shot` right after a `press` must capture the new frame — so a command
        // that changed state presents immediately rather than waiting out the
        // debounce (which exists to coalesce *physical* button bursts).
        if is_command && app.needs_render() {
            present = true;
        }
        // Sleep/wake is a mode change the user must see at once, so it bypasses
        // the debounce. Presenting in the same iteration also keeps a wake's
        // queued Full flash from being stranded on a still-asleep controller:
        // the wake below runs before the frame, the deep-sleep after it.
        if app.is_sleeping() != was_sleeping {
            present = true;
        }
        if present {
            // Mirror the app's sleep flag onto the panel typestate *around* the
            // render: wake before it (the queued Full flash lands on a woken
            // panel), deep-sleep after it (the sleep badge is on glass before
            // the controller sleeps — the e-ink then holds that frame at zero
            // power). The [POWER] lines go through DebugTx, not esp-println:
            // fired right after a command response, a raw esp-println here races
            // DebugTx on the shared TX FIFO and gets dropped (observed on
            // hardware) — the DebugTx sink serializes them.
            slot = match (slot, app.is_sleeping()) {
                (PanelSlot::Asleep(asleep), false) => {
                    tx.begin();
                    let _ = writeln!(tx, "[POWER] waking the panel");
                    tx.flush();
                    PanelSlot::Awake(asleep.wake().await?)
                }
                (slot, _) => slot,
            };
            if let PanelSlot::Awake(panel) = &mut slot {
                let rendered = app.render_if_needed(fb, panel).await?;
                if trace {
                    if let Some(mode) = rendered {
                        // `fb=` fingerprints the exact frame pushed to the
                        // glass (compare with a `scene` dump's header to prove
                        // the dump matches what is displayed).
                        tx.begin();
                        let _ = writeln!(
                            tx,
                            "[TRACE] rendered mode={mode:?} activity={} fb=0x{:08x}",
                            app.current_activity(),
                            fb.content_hash()
                        );
                        tx.flush();
                    }
                }
            }
            slot = match (slot, app.is_sleeping()) {
                (PanelSlot::Awake(awake), true) => {
                    tx.begin();
                    let _ = writeln!(tx, "[POWER] deep-sleeping the panel");
                    tx.flush();
                    PanelSlot::Asleep(awake.deep_sleep().await?)
                }
                (slot, _) => slot,
            };
            // Persist after the repaint so the screen responds before the
            // ~ms-scale SD write. Debouncing coalesces rapid edits, so the final
            // settings are saved once.
            if let Some(settings) = app.take_dirty_settings() {
                match settings.save_to(storage) {
                    Ok(()) => println!("[SETTINGS] saved"),
                    Err(e) => println!("[SETTINGS] save failed: {e:?}"),
                }
            }
            // Presented: the screen is current until the next change.
            last_change = None;
        } else if app.needs_render() {
            // An un-presented change: arm the debounce, and re-arm it on every
            // *input event* — that reset-on-each-press is what coalesces a
            // physical button burst into one frame. Anything else (a background
            // decode slice asking for a repaint) arms it once and leaves the
            // deadline alone: background slices run back-to-back, and re-arming
            // on every loop iteration pushed the deadline forever, starving
            // progress repaints until the whole decode finished.
            if is_event || last_change.is_none() {
                if trace && last_change.is_none() {
                    // The app has a new frame the glass does not show yet; a
                    // `rendered` line follows when it presents. The gap between
                    // the two is exactly the window where a state dump would
                    // disagree with the screen.
                    tx.begin();
                    let _ = writeln!(tx, "[TRACE] dirty activity={}", app.current_activity());
                    tx.flush();
                }
                last_change = Some(Instant::now());
            }
        }
        // Answer a deferred screen query now that the frame above is on glass.
        if let Some(query) = deferred_query {
            tx.begin();
            handle_command(Ok(query), &mut app, fb, &mut tx, storage, &mut trace);
            tx.flush();
        }
    }
}

/// Longest we block on a full TX FIFO before concluding no host is draining it.
/// The FIFO auto-flushes every 64 bytes and a connected host clears it within
/// a USB frame (~1ms), so a present host never trips this; an absent one trips
/// it once and the rest of the response is dropped cheaply (see `give_up`).
const TX_STALL_LIMIT: Duration = Duration::from_millis(50);

/// A blocking `fmt::Write` sink over the USB-Serial-JTAG TX half, for the debug
/// channel's responses. Streaming (no buffering of the whole 52KB frame): each
/// byte waits for FIFO space, so a `shot` (~78KB) flows out over ~1s while a
/// host drains it. If the FIFO stalls past [`TX_STALL_LIMIT`] the host has gone
/// away mid-response, so `give_up` short-circuits the remaining writes instead
/// of freezing the app loop per byte. [`begin`](Self::begin) re-arms it before
/// each response. esp-println shares this TX FIFO (it pokes the registers
/// directly); the two interleave at line granularity and the `[...]` prefixes
/// let a host tool demux.
struct DebugTx<'d> {
    tx: UsbSerialJtagTx<'d, Blocking>,
    give_up: bool,
}

impl DebugTx<'_> {
    /// Re-arm before a response so a previous host-gone-away doesn't suppress
    /// this one.
    fn begin(&mut self) {
        self.give_up = false;
    }

    /// Push the FIFO's trailing partial packet (autoflush only fires at 64-byte
    /// boundaries); non-blocking, so a departed host can't wedge here either.
    fn flush(&mut self) {
        let _ = self.tx.flush_tx_nb();
    }
}

impl fmt::Write for DebugTx<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.give_up {
            return Ok(());
        }
        for &byte in s.as_bytes() {
            let start = Instant::now();
            while self.tx.write_byte_nb(byte).is_err() {
                if start.elapsed() > TX_STALL_LIMIT {
                    self.give_up = true;
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Await the next complete command line from the serial RX. Drains whatever is
/// in the FIFO on each poll, appending to `line` until a newline completes it.
/// `line` is owned by the caller so a half-typed command survives this future
/// being dropped when an input event wins the [`select`].
async fn next_command(
    rx: &mut UsbSerialJtagRx<'_, Blocking>,
    line: &mut heapless::Vec<u8, CMD_MAX>,
) -> Result<DebugCommand, &'static str> {
    loop {
        loop {
            match rx.read_byte() {
                Ok(b'\n') => {
                    let result = core::str::from_utf8(&line[..])
                        .map_err(|_| "invalid utf-8")
                        .and_then(DebugCommand::parse);
                    line.clear();
                    return result;
                }
                Ok(b'\r') => {}
                // A byte past CMD_MAX is dropped; the over-long line then fails
                // to parse, which is the right answer for junk input.
                Ok(byte) => {
                    let _ = line.push(byte);
                }
                // Empty FIFO or a transport hiccup: stop draining and park.
                Err(_) => break,
            }
        }
        Timer::after(SERIAL_POLL).await;
    }
}

fn handle_command<S: Storage>(
    command: Result<DebugCommand, &'static str>,
    app: &mut App,
    fb: &FrameBuffer,
    tx: &mut DebugTx<'_>,
    storage: &mut S,
    trace: &mut bool,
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
            app.handle_event(Event::Input(input), storage);
            let _ = writeln!(tx, "[DBG] injected {input:?}");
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
        DebugCommand::Shot => {
            if let Some(frame) = fb.packed() {
                let geometry = frame.geometry();
                let _ = debug::write_shot(
                    tx,
                    frame.bits(),
                    geometry.width,
                    geometry.height,
                    geometry.stride(),
                );
            }
        }
        DebugCommand::Trace(on) => {
            *trace = on;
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
            app.handle_event(Event::Clock(clock), storage);
            let _ = writeln!(tx, "[DBG] time {:02}:{:02}", clock.hour(), clock.minute());
        }
    }
}
