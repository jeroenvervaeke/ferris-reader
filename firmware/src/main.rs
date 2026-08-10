//! ESP32-C3 firmware for ferris-reader, targeting the Xteink X3/X4.
//!
//! This is the Embassy side of the architecture: it owns time, tasks, and
//! real peripherals, and drives the exact same `ferris_core::App` the
//! emulator exercises in UI-flow tests.
//!
//! Hardware wired up: USB-Serial-JTAG logging + panic backtraces, the X3
//! I2C peripheral probe (fuel gauge / RTC / IMU), the BQ27220 battery and
//! DS3231 RTC readouts (polled together by the sensor task into the battery
//! and clock indicators) and a one-shot QMI8658 accelerometer read (no
//! runtime consumer yet — reserved for a future orientation feature), the
//! X3 UC8253 and X4 SSD1677 e-ink drivers (ported from freeink-sdk), the
//! SD card on the shared SPI bus (see `board.rs`), and the ADC-ladder button
//! input task, and 4-level grayscale.

#![no_std]
#![recursion_limit = "256"]
#![no_main]

extern crate alloc;

// The ESP-IDF app descriptor the 2nd-stage bootloader and espflash expect
// right after the image header (esp-hal 1.x does not emit it itself).
esp_bootloader_esp_idf::esp_app_desc!();

mod board;
mod debug_wire;
mod hw;
mod imu;
mod input;
mod luts;
mod panel;
mod power;
mod probe;
mod profile;
mod runner;
mod sdcard;
mod sdfs;
mod sdstats;

use embassy_executor::Spawner;
use embassy_time::{Duration, Ticker, Timer};
use esp_hal::analog::adc::{Adc, AdcCalBasic, AdcCalCurve, AdcConfig, Attenuation};
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::i2c::master::I2c;
use esp_hal::spi::master::Spi;
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_hal::timer::systimer::SystemTimer;
use esp_println::println;
use ferris_core::activity::{ActivityKind, Ctx, Event};
use ferris_core::recents::RecentBooks;
use ferris_core::{App, FrameBuffer, Rotation, Settings};
use ferris_hal::{DeviceModel, EinkPanel, Orientation};

use crate::runner::{ClockSetSignal, EventChannel};

// Pull in the panic handler (prints a backtrace over the same serial).
use esp_backtrace as _;

/// The global allocator: `esp_alloc::HEAP` behind a tracing shim. When the
/// trace toggle is on ([`serial debug channel`], `trace on`), a *failed*
/// allocation of [`OOM_TRACE_MIN`] bytes or more prints its size and the
/// return addresses found in a fresh window of the live stack **before** the
/// infallible caller panics — the panic-time stackdump is polluted by the
/// panic machinery's own frames and by stale stack bytes, which made the #53
/// residual site unattributable from two full captures.
///
/// **Off by default**: the stack walk is thousands of reads, and at a cold
/// decode's trough the fallible paths refuse allocations by the thousand
/// (all handled gracefully) — tracing them would slow the decode and flood
/// serial. Turn it on to diagnose a fresh freeze; otherwise every allocation
/// pays a single relaxed load + null-check.
///
/// [`serial debug channel`]: crate::runner
#[global_allocator]
static ALLOCATOR: OomTraceAlloc = OomTraceAlloc;

/// Gates [`OomTraceAlloc::report`]. Flipped by the `trace on|off` serial
/// command (alongside the render trace) — see [`runner`](crate::runner).
pub static OOM_TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Failures smaller than this are not worth the serial noise: every recorded
/// device death was a ≥896-byte request (see ferris-core's trough model).
const OOM_TRACE_MIN: usize = 512;

struct OomTraceAlloc;

impl OomTraceAlloc {
    fn report(size: usize) {
        let sp: usize;
        // SAFETY: reading the stack pointer register has no side effects.
        unsafe { core::arch::asm!("mv {}, sp", out(reg) sp) };
        println!("[OOMTRACE] failed allocation size={size}");
        // Walk a window of the live stack above this frame and print every
        // word that looks like a code address: the allocating call chain,
        // uncluttered by panic frames (we run *before* the panic).
        for i in 0..256usize {
            let addr = sp + i * 4;
            // SAFETY: the stack extends well past a 1 KB window above sp.
            let word = unsafe { core::ptr::read_volatile(addr as *const u32) };
            if (0x4200_0000..0x4280_0000).contains(&word) {
                println!("[OOMTRACE] ra {word:#010x}");
            }
        }
    }

    /// Whether a refused allocation of `size` should be reported now.
    fn should_report(size: usize) -> bool {
        size >= OOM_TRACE_MIN && OOM_TRACE.load(core::sync::atomic::Ordering::Relaxed)
    }
}

// SAFETY: delegates entirely to `esp_alloc::HEAP` (the allocator this shim
// wraps); the shim itself performs no allocation on any path.
unsafe impl core::alloc::GlobalAlloc for OomTraceAlloc {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        let p = unsafe { esp_alloc::HEAP.alloc(layout) };
        if p.is_null() && Self::should_report(layout.size()) {
            Self::report(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        unsafe { esp_alloc::HEAP.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: core::alloc::Layout) -> *mut u8 {
        let p = unsafe { esp_alloc::HEAP.alloc_zeroed(layout) };
        if p.is_null() && Self::should_report(layout.size()) {
            Self::report(layout.size());
        }
        p
    }

    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: core::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        let p = unsafe { esp_alloc::HEAP.realloc(ptr, layout, new_size) };
        if p.is_null() && Self::should_report(new_size) {
            Self::report(new_size);
        }
        p
    }
}

/// Input events flow from the input/tick tasks into the app loop through here.
static EVENTS: EventChannel = EventChannel::new();

/// The input sampler's own executor (see the spawn site in [`main`] for why it
/// is not on the thread-mode executor). Static because `start` needs
/// `&'static mut self`.
static INPUT_EXECUTOR: static_cell::StaticCell<esp_rtos::embassy::InterruptExecutor<1>> =
    static_cell::StaticCell::new();

/// A time set in Settings flows from the app loop to the sensor task (which owns
/// the I2C bus) to be written to the RTC.
static CLOCK_SET: ClockSetSignal = ClockSetSignal::new();

#[embassy_executor::task]
async fn boot_ticker() {
    // The shell owns time: end the boot splash after 800ms, like the
    // emulator's interactive front-end does.
    Timer::after(Duration::from_millis(800)).await;
    EVENTS.send(Event::Tick).await;
}

/// The dwell heartbeat: a coarse periodic [`Event::Tick`] so the reader's
/// background autosave gets a time signal ("the user has settled on this
/// page") without the core owning a clock. Activities that don't care ignore
/// Tick, and the app swallows it while asleep.
#[embassy_executor::task]
async fn dwell_ticker() {
    let mut ticker = Ticker::every(Duration::from_secs(10));
    loop {
        ticker.next().await;
        EVENTS.send(Event::Tick).await;
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    let (resume, deep_wakeup) = power::init(peripherals.LPWR);

    // The framebuffer (52,272B on X3) plus activity allocations live here, and
    // — during an EPUB decode — the pooled ~44 KB inflate window, the pager's
    // preallocated page buffers, and the streaming decode buffers on top of
    // that. 256 KB proved marginal for a deep restore into an image-dense
    // section (every large transient allocation raced fragmentation; several
    // OOM deaths on device). Static data measures ~8 KB and the ESP32-C3 has
    // 256 KB is the *stable* ceiling, learned the hard way: 320 KB fails the
    // link, and both 296 KB and 272 KB link fine but wedge silently — 296 at
    // boot, 272 a minute into a decode — because the decode's deep call
    // stacks overrun the linker's stack reservation and quietly depend on
    // the SRAM above the heap as overflow room. Growing the heap eats that
    // invisible slack. The honest fix for more headroom is a larger declared
    // stack reservation (then the linker enforces reality), not a bigger
    // heap.
    esp_alloc::heap_allocator!(size: 256 * 1024);

    // esp-rtos needs a timer and the FROM_CPU0 software interrupt
    // (see esp-rtos crate docs); it also provides the embassy time driver.
    let systimer = SystemTimer::new(peripherals.SYSTIMER);
    let software_interrupt =
        esp_hal::interrupt::software::SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start_with_idle_hook(
        systimer.alarm0,
        software_interrupt.software_interrupt0,
        power::idle_hook,
    );
    profile::init();

    println!(
        "\n[BOOT] {} v{} on Xteink ESP32-C3",
        ferris_core::FIRMWARE_NAME,
        ferris_core::FIRMWARE_VERSION
    );
    if deep_wakeup {
        println!("[POWER] deep-sleep wake resume={resume:?}");
    }

    // ---- X3 I2C bus: fingerprint probe + battery ------------------------
    // GPIO20 SDA / GPIO0 SCL; probe semantics live in probe.rs.
    let i2c_config =
        esp_hal::i2c::master::Config::default().with_frequency(Rate::from_khz(hw::X3_I2C_FREQ_KHZ));
    // SAFETY: these temporary handles are used only by the boot probe and are
    // dropped before the original singleton handles are configured below.
    let probe_i2c = unsafe { peripherals.I2C0.clone_unchecked() };
    let probe_sda = unsafe { peripherals.GPIO20.clone_unchecked() };
    let probe_scl = unsafe { peripherals.GPIO0.clone_unchecked() };
    let mut i2c = I2c::new(probe_i2c, i2c_config)
        .expect("i2c config")
        .with_sda(probe_sda)
        .with_scl(probe_scl);

    // Two probe passes, like the C++ fingerprint (defends against a flaky
    // first transaction on a just-powered bus). The probe cross-checks the
    // hardcoded model below against measured reality: the single source of
    // capability truth is DeviceModel::caps(), and this warns if the board
    // disagrees with it.
    let pass1 = probe::run_probe_pass(&mut i2c);
    Timer::after(Duration::from_millis(2)).await;
    let pass2 = probe::run_probe_pass(&mut i2c);
    let model = DeviceModel::from_x3_probe_scores(pass1.score(), pass2.score());
    println!(
        "[HW] X3 probe: pass1={}(bq={} rtc={} imu={}) pass2={}(bq={} rtc={} imu={}); detected {}",
        pass1.score(),
        pass1.bq27220,
        pass1.ds3231,
        pass1.qmi8658,
        pass2.score(),
        pass2.bq27220,
        pass2.ds3231,
        pass2.qmi8658,
        model.name()
    );

    // One-shot IMU bring-up: init the QMI8658 and read the accelerometer once,
    // reporting the pose it decodes to. There is no runtime consumer yet — this
    // is the hardware half of a future orientation feature (e.g. auto-rotate);
    // it runs here, on the still-borrowed bus, before the battery task takes
    // ownership. The X3's QMI8658 axes are the canonical device frame (+X top,
    // +Y left, +Z out of screen — calibrated on hardware), so the raw sample
    // feeds `Orientation::from_gravity` directly. A missing IMU just logs.
    if model == DeviceModel::X3 {
        match imu::Qmi8658::init(&mut i2c) {
            Some(imu) => match imu.read(&mut i2c) {
                Some(a) => println!(
                    "[IMU] QMI8658 ready: accel x={} y={} z={} -> {:?}",
                    a.x,
                    a.y,
                    a.z,
                    Orientation::from_gravity(a.x, a.y, a.z)
                ),
                None => println!("[IMU] QMI8658 present but accel read failed"),
            },
            None => println!("[IMU] X3 accelerometer read failed"),
        }
    }
    drop(i2c);

    let x4_battery_pin = if model == DeviceModel::X3 {
        // Rebuild with owned peripherals so the X3 sensor task can keep its
        // existing I2C bus for the lifetime of the firmware.
        let i2c = I2c::new(peripherals.I2C0, i2c_config)
            .expect("i2c config")
            .with_sda(peripherals.GPIO20)
            .with_scl(peripherals.GPIO0);
        spawner.spawn(runner::sensor_task(i2c, &EVENTS, &CLOCK_SET).expect("sensor task pool"));
        None
    } else {
        // The X4 board profile routes its 2:1 battery divider to GPIO0. The
        // failed X3 probe releases that shared pin before ADC setup.
        Some(peripherals.GPIO0)
    };

    // ---- Buttons: ADC ladder + power GPIO --------------------------------
    // freeink-sdk InputManager: ladder on GPIO1/GPIO2 @11dB, power on GPIO3
    // active-low with pullup. AdcCalBasic is load-bearing: it programs the
    // eFuse offset init-code into the SAR before each conversion, exactly
    // like IDF's adc_oneshot (which Arduino's analogRead uses). Without it
    // the SAR runs with init-code 0 and every reading sits ~+1660 counts
    // high — the two highest ladder taps (Back/Confirm) then clip to 4095,
    // indistinguishable from idle. Values stay raw counts, so the
    // InputManager band tables apply unchanged.
    let mut adc_config = AdcConfig::new();
    let group1 =
        adc_config.enable_pin_with_cal::<_, AdcCalBasic<_>>(peripherals.GPIO1, Attenuation::_11dB);
    let group2 =
        adc_config.enable_pin_with_cal::<_, AdcCalBasic<_>>(peripherals.GPIO2, Attenuation::_11dB);
    let battery = x4_battery_pin
        .map(|pin| adc_config.enable_pin_with_cal::<_, AdcCalCurve<_>>(pin, Attenuation::_11dB));
    let adc = Adc::new(peripherals.ADC1, adc_config);
    let power_btn = Input::new(
        peripherals.GPIO3,
        InputConfig::default().with_pull(Pull::Up),
    );
    let ladder = input::LadderPins {
        adc,
        group1,
        group2,
        battery,
        power: power_btn,
    };
    // The sampler runs on its own *interrupt* executor, not the thread-mode
    // one: the ladder is poll-only (an ADC has no edge interrupts), presses
    // are classified press-on-release, and the app loop runs long synchronous
    // event turns (a cold book open is ~0.5 s of blocking SD + decode work).
    // On the shared thread executor those turns starved the 15 ms sampling
    // cadence, so a quick physical tap that went down *and* up inside one was
    // never observed at all — "press Back right after opening a book, nothing
    // happens". At Priority2 the sampler preempts the app loop (and esp-rtos's
    // own Priority1 tick/scheduler interrupts), so a press can queue on the
    // event channel no matter what the main loop is chewing on. The samples
    // are microseconds of ADC + GPIO reads every 15 ms — negligible jitter for
    // everything below.
    let input_executor = INPUT_EXECUTOR.init(esp_rtos::embassy::InterruptExecutor::new(
        software_interrupt.software_interrupt1,
    ));
    let input_spawner = input_executor.start(esp_hal::interrupt::Priority::Priority2);
    input_spawner.spawn(input::input_task(ladder, &EVENTS, deep_wakeup).expect("input task pool"));

    // ---- Shared SPI bus: e-ink display + SD card ----------------------------
    // GPIO8 SCLK / GPIO10 MOSI / GPIO7 MISO; display CS/DC/RST/BUSY are
    // GPIO21/4/5/6 and SD CS is GPIO12 (freeink-sdk BoardConfig.h).
    // The bus is async with DMA (#41): SD transfers are awaited by the
    // executor instead of stuffing the FIFO with the CPU, and the panel's
    // plane pushes ride the same DMA. Per-device rates are applied at use
    // (panel 16 MHz per burst, SD 25/40 MHz per transaction); the initial config
    // here is just a valid placeholder.
    let spi_config = esp_hal::spi::master::Config::default()
        .with_frequency(Rate::from_mhz(16))
        .with_mode(Mode::_0);
    let (rx_buffer, rx_descriptors, tx_buffer, tx_descriptors) = esp_hal::dma_buffers!(4096);
    let dma_rx = esp_hal::dma::DmaRxBuf::new(rx_descriptors, rx_buffer).expect("dma rx buf");
    let dma_tx = esp_hal::dma::DmaTxBuf::new(tx_descriptors, tx_buffer).expect("dma tx buf");
    let spi = Spi::new(peripherals.SPI2, spi_config)
        .expect("spi config")
        .with_sck(peripherals.GPIO8)
        .with_mosi(peripherals.GPIO10)
        .with_miso(peripherals.GPIO7)
        .with_dma(peripherals.DMA_CH0)
        .with_buffers(dma_rx, dma_tx)
        .into_async();
    // 'static home for the shared bus: the SD stack's sticky file handles
    // borrow the mounted filesystem, which borrows this mutex.
    static SPI_BUS: static_cell::StaticCell<crate::sdfs::SharedSpiBus> =
        static_cell::StaticCell::new();
    let spi_bus = SPI_BUS.init(embassy_sync::mutex::Mutex::new(spi));
    let display_cs = Output::new(peripherals.GPIO21, Level::High, OutputConfig::default());
    let dc = Output::new(peripherals.GPIO4, Level::High, OutputConfig::default());
    let rst = Output::new(peripherals.GPIO5, Level::High, OutputConfig::default());
    // Both controller BUSY modes read the pin raw; EpdBus applies the polarity.
    let busy = Input::new(
        peripherals.GPIO6,
        InputConfig::default().with_pull(Pull::None),
    );
    let sd_cs = Output::new(peripherals.GPIO12, Level::High, OutputConfig::default());

    let board = match board::init(model, spi_bus, display_cs, dc, rst, busy, sd_cs).await {
        Ok(board) => board,
        Err(e) => panic!("panel init failed: {e:?}"),
    };

    if resume.is_none() {
        spawner.spawn(boot_ticker().expect("boot ticker task pool"));
    }
    spawner.spawn(dwell_ticker().expect("dwell ticker task pool"));

    // ---- Decode environment (#41 phase 3) ---------------------------------
    // The SD stack and the session inflate pool live behind one mutex shared
    // by the decoder service and the UI's short storage operations. The pool's
    // session-lifetime
    // blocks are carved now, while the heap is whole (#53).
    let mut pool = ferris_core::book::InflatePool::new();
    ferris_core::book::warm_pool(&mut pool);
    static ENV: static_cell::StaticCell<sdfs::EnvMutex> = static_cell::StaticCell::new();
    let env_mutex: &'static sdfs::EnvMutex = ENV.init(embassy_sync::mutex::Mutex::new((
        sdfs::SyncSdFs(board.storage),
        pool,
    )));
    let factory = sdfs::FwEnv(env_mutex);

    // ---- Settings + application -------------------------------------------
    // Settings live on the SD card (absent/corrupt -> defaults). The buffer
    // takes its geometry from the selected panel.
    static APP: static_cell::StaticCell<runner::AppMutex> = static_cell::StaticCell::new();
    let app_mutex: &'static runner::AppMutex = {
        let mut env = env_mutex.lock().await;
        let (storage, pool) = &mut *env;
        let settings = Settings::load_from(storage).unwrap_or_default();
        println!("[SETTINGS] loaded: {settings:?}");
        // Construct in place: `App` is large enough that moving a temporary
        // through the main task frame can exhaust/corrupt the embedded stack.
        let app_mutex = APP.init_with(|| {
            embassy_sync::mutex::Mutex::new(App::new(
                Ctx {
                    model,
                    storage,
                    pool,
                    env: &factory,
                },
                settings,
            ))
        });
        if let Some(resume) = resume {
            let target = match resume.activity {
                power::ResumeActivity::Home => ActivityKind::Home,
                power::ResumeActivity::Library => ActivityKind::Library,
                power::ResumeActivity::RecentBooks => ActivityKind::RecentBooks,
                power::ResumeActivity::Settings => ActivityKind::Settings,
                power::ResumeActivity::DeveloperSettings => ActivityKind::DeveloperSettings,
                power::ResumeActivity::About => ActivityKind::About,
                power::ResumeActivity::Reader => RecentBooks::load(storage)
                    .ok()
                    .and_then(|recent| recent.paths().first().cloned())
                    .map_or(ActivityKind::Home, |path| ActivityKind::Reader { path }),
            };
            let mut app = app_mutex.lock().await;
            let restored =
                app.restore_after_deep_sleep(target, resume.rotation, storage, pool, &factory);
            println!(
                "[POWER] state restore {}",
                if restored { "ok" } else { "failed" }
            );
        }
        app_mutex
    };
    let decode_commands: &'static runner::DecodeCommandChannel =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(runner::DecodeCommandChannel::new()));
    let decode_events: &'static runner::DecodeEventChannel =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(runner::DecodeEventChannel::new()));
    static KICK: runner::DecodeKick = runner::DecodeKick::new();
    static DECODE_DONE: runner::DecodeDone = runner::DecodeDone::new();
    spawner.spawn(
        runner::decode_task(
            model,
            env_mutex,
            decode_commands,
            decode_events,
            &KICK,
            &DECODE_DONE,
        )
        .expect("decode task pool"),
    );
    let mut fb = FrameBuffer::new(board.panel.geometry(), Rotation::Portrait);

    // Serial debug channel: read commands from the same USB-Serial-JTAG the
    // logs go out on. esp-println keeps writing over the shared TX FIFO (it
    // pokes the registers directly, it does not own this handle), so owning the
    // driver here only claims the RX side and adds our own framed responses.
    let (debug_rx, debug_tx) =
        esp_hal::usb_serial_jtag::UsbSerialJtag::new(peripherals.USB_DEVICE).split();
    println!("[BOOT] entering app loop");

    // run_app awaits the panel's busy waits, so the input task keeps
    // polling during multi-second refreshes. It only returns on a panel
    // error (SPI fault or busy timeout). Bring-up policy: panic so
    // esp-backtrace prints where it died; a production build would reset
    // and re-init the panel instead.
    match runner::run_app(
        app_mutex,
        env_mutex,
        decode_commands,
        decode_events,
        &KICK,
        &DECODE_DONE,
        &EVENTS,
        &CLOCK_SET,
        &mut fb,
        // By value: the sleep/wake typestate consumes and re-creates the
        // panel, so the loop owns it (see `ferris_hal::PanelSlot`).
        board.panel,
        debug_rx,
        debug_tx,
    )
    .await
    {
        Ok(never) => match never {},
        Err(e) => panic!("panel error in app loop: {e:?}"),
    }
}
