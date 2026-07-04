//! ESP32-C3 firmware shell for ferris-reader.
//!
//! This is the Embassy side of the architecture: it owns time, tasks, and
//! real peripherals, and drives the exact same `ferris_core::App` the
//! emulator exercises in UI-flow tests. Right now the panel and buttons are
//! stubs — the next steps are the SPI e-ink driver and GPIO input task (pin
//! map to be lifted from the freeink-sdk / CrossPoint C++ firmware).

#![no_std]
#![no_main]

extern crate alloc;

use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use ferris_core::activity::{Ctx, Event};
use ferris_core::runner::EventChannel;
use ferris_core::{App, FrameBuffer, Rotation};
use ferris_hal::{DeviceCapabilities, DeviceModel, EinkPanel, RefreshMode};

/// Input events flow from ISR/driver tasks into the app loop through here.
static EVENTS: EventChannel = EventChannel::new();

/// Placeholder panel until the SPI e-ink driver lands. Real driver goes in
/// `panel.rs` implementing `ferris_hal::EinkPanel` over esp-hal SPI + busy
/// GPIO, with the X3 panel-mode quirks from the C++ `HalDisplay`.
struct StubPanel;

impl EinkPanel for StubPanel {
    fn push_frame(&mut self, _frame: &[u8], _mode: RefreshMode) {
        // TODO: SPI transfer + refresh waveform selection.
    }
}

#[embassy_executor::task]
async fn boot_ticker() {
    // The shell owns time: end the boot splash after 800ms, like the
    // emulator's interactive front-end does.
    Timer::after(Duration::from_millis(800)).await;
    EVENTS.send(Event::Tick).await;
}

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    let peripherals = esp_hal::init(esp_hal::Config::default());

    // The framebuffer (48KB) plus activity allocations live on this heap.
    esp_alloc::heap_allocator!(size: 96 * 1024);

    // esp-rtos needs a timer and the FROM_CPU0 software interrupt
    // (see esp-rtos crate docs); it also provides the embassy time driver.
    let timg0 = esp_hal::timer::timg::TimerGroup::new(peripherals.TIMG0);
    let software_interrupt =
        esp_hal::interrupt::software::SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, software_interrupt.software_interrupt0);

    spawner.spawn(boot_ticker().expect("boot ticker task pool"));

    // TODO: device fingerprint probe (BQ27220/RTC/IMU over I2C) to detect
    // X3 vs X4 at runtime, as the C++ firmware does in HalGPIO.cpp.
    let ctx = Ctx {
        model: DeviceModel::X4,
        caps: DeviceCapabilities {
            imu: false,
            fuel_gauge: false,
            rtc: false,
        },
    };

    let app = App::new(ctx);
    let mut fb = FrameBuffer::new(Rotation::Portrait);
    let mut panel = StubPanel;

    ferris_core::runner::run_app(app, &EVENTS, &mut fb, &mut panel).await
}

// `-> !` from run_app never reaches here; the executor loop above is the
// program for the device's whole lifetime.

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    // TODO: replace with esp-backtrace once logging is wired up.
    loop {}
}
