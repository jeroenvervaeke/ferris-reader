//! ESP32-C3 firmware shell for ferris-reader, targeting the Xteink X3.
//!
//! This is the Embassy side of the architecture: it owns time, tasks, and
//! real peripherals, and drives the exact same `ferris_core::App` the
//! emulator exercises in UI-flow tests.
//!
//! Working on real hardware today: serial logging over USB-Serial-JTAG,
//! panic backtraces, the X3 I2C bus with the peripheral fingerprint probe
//! (fuel gauge / RTC / IMU) and battery readout, and the e-ink SPI bus with
//! reset/BUSY observation. Pending the freeink-sdk sources: the panel
//! controller init sequence and the button pin map (see panel.rs and the
//! input TODO below).

#![no_std]
#![no_main]

extern crate alloc;

mod hw;
mod panel;
mod probe;

use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::i2c::master::I2c;
use esp_hal::spi::master::Spi;
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_println::println;
use ferris_core::activity::{Ctx, Event};
use ferris_core::runner::EventChannel;
use ferris_core::{App, FrameBuffer, Rotation};
use ferris_hal::{DeviceCapabilities, DeviceModel};

// Pull in the panic handler (prints a backtrace over the same serial).
use esp_backtrace as _;

/// Input events flow from ISR/driver tasks into the app loop through here.
static EVENTS: EventChannel = EventChannel::new();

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

    println!(
        "\n[BOOT] {} v{} on Xteink X3 (target build)",
        ferris_core::FIRMWARE_NAME,
        ferris_core::FIRMWARE_VERSION
    );

    // ---- X3 I2C bus: fingerprint probe + battery ------------------------
    // Pins and probe semantics from crosspoint-reader lib/hal/HalGPIO.h/.cpp.
    let i2c_config =
        esp_hal::i2c::master::Config::default().with_frequency(Rate::from_khz(hw::X3_I2C_FREQ_KHZ));
    let mut i2c = I2c::new(peripherals.I2C0, i2c_config)
        .expect("i2c config")
        .with_sda(peripherals.GPIO20)
        .with_scl(peripherals.GPIO0);

    // Two probe passes, like the C++ fingerprint (defends against a flaky
    // first transaction on a just-powered bus).
    let pass1 = probe::run_probe_pass(&mut i2c);
    Timer::after(Duration::from_millis(2)).await;
    let pass2 = probe::run_probe_pass(&mut i2c);
    println!(
        "[HW] X3 probe: pass1={}(bq={} rtc={} imu={}) pass2={}(bq={} rtc={} imu={})",
        pass1.score(),
        pass1.bq27220,
        pass1.ds3231,
        pass1.qmi8658,
        pass2.score(),
        pass2.bq27220,
        pass2.ds3231,
        pass2.qmi8658
    );
    if pass1.score() < 2 || pass2.score() < 2 {
        println!("[HW] WARNING: probe does not look like an X3 (build is hardcoded for X3)");
    }
    match probe::read_battery(&mut i2c) {
        Some(bat) => println!(
            "[BAT] BQ27220: {}% {}mV {}mA",
            bat.soc_percent, bat.voltage_mv, bat.current_ma
        ),
        None => println!("[BAT] BQ27220 read failed"),
    }

    // ---- E-ink SPI bus ---------------------------------------------------
    // Pins from crosspoint-reader lib/hal/HalGPIO.h (EPD_*). 4MHz is a
    // conservative placeholder until the SDK's clock choice is confirmed.
    let spi_config = esp_hal::spi::master::Config::default()
        .with_frequency(Rate::from_mhz(4))
        .with_mode(Mode::_0);
    let spi = Spi::new(peripherals.SPI2, spi_config)
        .expect("spi config")
        .with_sck(peripherals.GPIO8)
        .with_mosi(peripherals.GPIO10)
        .with_miso(peripherals.GPIO7);
    let cs = Output::new(peripherals.GPIO21, Level::High, OutputConfig::default());
    let dc = Output::new(peripherals.GPIO4, Level::Low, OutputConfig::default());
    let rst = Output::new(peripherals.GPIO5, Level::High, OutputConfig::default());
    let busy = Input::new(
        peripherals.GPIO6,
        InputConfig::default().with_pull(Pull::None),
    );

    let mut panel = panel::X3Panel::new(spi, cs, dc, rst, busy);
    panel.hardware_reset().await;

    // ---- Input -----------------------------------------------------------
    // TODO(freeink-sdk): button pin map lives in InputManager; port it as a
    // debounced polling task that feeds EVENTS. Until then only the boot
    // tick drives the UI.
    spawner.spawn(boot_ticker().expect("boot ticker task pool"));

    // ---- Application -----------------------------------------------------
    // Hardcoded X3, matching the probe above (this build targets the X3).
    let ctx = Ctx {
        model: DeviceModel::X3,
        caps: DeviceCapabilities {
            imu: true,
            fuel_gauge: true,
            rtc: true,
        },
    };

    let app = App::new(ctx);
    let mut fb = FrameBuffer::new(Rotation::Portrait);
    println!("[BOOT] entering app loop");

    ferris_core::runner::run_app(app, &EVENTS, &mut fb, &mut panel).await
}
