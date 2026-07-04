//! ESP32-C3 firmware for ferris-reader, targeting the Xteink X3.
//!
//! This is the Embassy side of the architecture: it owns time, tasks, and
//! real peripherals, and drives the exact same `ferris_core::App` the
//! emulator exercises in UI-flow tests.
//!
//! Hardware wired up: USB-Serial-JTAG logging + panic backtraces, the X3
//! I2C peripheral probe (fuel gauge / RTC / IMU) and battery readout, the
//! UC8253 e-ink driver (ported from the freeink-sdk production driver), and
//! the ADC-ladder button input task. IMU tilt input and grayscale are the
//! next phases.

#![no_std]
#![no_main]

extern crate alloc;

mod hw;
mod input;
mod luts;
mod panel;
mod probe;

use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use esp_hal::analog::adc::{Adc, AdcConfig, Attenuation};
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

/// Input events flow from the input/tick tasks into the app loop through here.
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

    // The framebuffer (52,272B on X3) plus activity allocations live here.
    esp_alloc::heap_allocator!(size: 128 * 1024);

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

    // ---- Buttons: ADC ladder + power GPIO --------------------------------
    // freeink-sdk InputManager: ladder on GPIO1/GPIO2 @11dB, power on GPIO3
    // active-low with pullup.
    let mut adc_config = AdcConfig::new();
    let group1 = adc_config.enable_pin(peripherals.GPIO1, Attenuation::_11dB);
    let group2 = adc_config.enable_pin(peripherals.GPIO2, Attenuation::_11dB);
    let adc = Adc::new(peripherals.ADC1, adc_config);
    let power_btn = Input::new(
        peripherals.GPIO3,
        InputConfig::default().with_pull(Pull::Up),
    );
    let ladder = input::LadderPins {
        adc,
        group1,
        group2,
        power: power_btn,
    };
    spawner.spawn(input::input_task(ladder, &EVENTS).expect("input task pool"));

    // ---- E-ink: UC8253 over SPI ------------------------------------------
    // Pins from the shared Xteink pin map (HalGPIO.h / BoardConfig.h);
    // 16MHz is the UC8253 driver default (Uc8253X3Driver::spiHz).
    let spi_config = esp_hal::spi::master::Config::default()
        .with_frequency(Rate::from_mhz(16))
        .with_mode(Mode::_0);
    let spi = Spi::new(peripherals.SPI2, spi_config)
        .expect("spi config")
        .with_sck(peripherals.GPIO8)
        .with_mosi(peripherals.GPIO10)
        .with_miso(peripherals.GPIO7);
    let cs = Output::new(peripherals.GPIO21, Level::High, OutputConfig::default());
    let dc = Output::new(peripherals.GPIO4, Level::High, OutputConfig::default());
    let rst = Output::new(peripherals.GPIO5, Level::High, OutputConfig::default());
    // X3TwoPhase busy handling reads the pin raw: no pull (EpdBus::begin).
    let busy = Input::new(
        peripherals.GPIO6,
        InputConfig::default().with_pull(Pull::None),
    );

    let mut panel = panel::Uc8253X3Panel::new(spi, cs, dc, rst, busy);
    panel.begin().await;

    spawner.spawn(boot_ticker().expect("boot ticker task pool"));

    // ---- Application ------------------------------------------------------
    // Hardcoded X3, matching the probe above (this build targets the X3).
    let ctx = Ctx {
        model: DeviceModel::X3,
        caps: DeviceCapabilities {
            imu: true,
            fuel_gauge: true,
            rtc: true,
        },
    };

    let mut app = App::new(ctx);
    let mut fb = FrameBuffer::new(DeviceModel::X3.geometry(), Rotation::Portrait);
    println!("[BOOT] entering app loop");

    // The async flavour of ferris_core::runner::run_app: same structure, but
    // presenting awaits the panel so the input task keeps polling during
    // multi-second e-ink refreshes.
    if let Some(mode) = app.render_pending(&mut fb) {
        panel.display(fb.packed(), mode, false).await;
    }
    loop {
        let event = EVENTS.receive().await;
        app.handle_event(event);
        if let Some(mode) = app.render_pending(&mut fb) {
            println!("[APP] {} -> {:?} refresh", app.current_activity(), mode);
            panel.display(fb.packed(), mode, false).await;
        }
    }
}
