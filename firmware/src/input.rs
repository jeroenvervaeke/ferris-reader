//! Xteink button input: ADC resistor ladder + power GPIO.
//!
//! Ported from freeink-sdk `libs/hardware/InputManager` (XteinkAdcLadder
//! style, shared by X3 and X4):
//! - GPIO1 (ADC1_CH1): Back / Confirm / Left / Right resistor dividers
//! - GPIO2 (ADC1_CH2): Up / Down
//! - GPIO0 (ADC1_CH0, X4 only): battery through the board's 2:1 divider
//! - GPIO3: power button, INPUT_PULLUP, pressed = LOW (BoardConfig.h
//!   XTEINK_X3 input.power = 3, powerActiveHigh = false)
//! - 11dB ADC attenuation, band classification `ranges[i+1] < v <= ranges[i]`
//! - 5ms debounce, ~15ms poll cadence (InputManager DEBOUNCE_DELAY /
//!   beginAsync pollMs)
//!
//! This module owns only the hardware sampling (ADC bands, power GPIO);
//! debounce and press/long-press discrimination live in
//! `ferris_input::InputTracker` so the gesture logic is host-tested. Emitted
//! events go into the core's event channel.

use crate::runner::EventChannel;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::analog::adc::{Adc, AdcCalBasic, AdcCalCurve, AdcCalScheme, AdcChannel, AdcPin};
use esp_hal::gpio::Input;
use esp_hal::peripherals::{ADC1, GPIO0, GPIO1, GPIO2};
use esp_hal::Blocking;
use esp_println::println;
use ferris_core::activity::Event;
use ferris_hal::{x4_battery_percent, BatteryReading, Button};
use ferris_input::{suppress_held_until_released, ButtonSet, InputTracker};

/// One resistor-divider band: readings in `(floor, upper]` decode to
/// `button`, where `floor` is the next band's `upper` (or `i32::MIN` for
/// the last band). Pairing threshold and button in one struct makes the
/// classic parallel-array off-by-one unrepresentable — there is no index
/// relationship left to get wrong.
struct Band {
    upper: i32,
    button: Button,
}

/// Band values from InputManager.cpp (`ADC_RANGES_1/2`). Idle (pulled
/// high) reads above the first band's upper bound and matches nothing.
const GROUP1_BANDS: [Band; 4] = [
    Band {
        upper: 3900,
        button: Button::Back,
    },
    Band {
        upper: 3100,
        button: Button::Confirm,
    },
    Band {
        upper: 2090,
        button: Button::Left,
    },
    Band {
        upper: 750,
        button: Button::Right,
    },
];
const GROUP2_BANDS: [Band; 2] = [
    Band {
        upper: 3900,
        button: Button::Up,
    },
    Band {
        upper: 1120,
        button: Button::Down,
    },
];

const POLL: Duration = Duration::from_millis(15);
const BATTERY_POLL: Duration = Duration::from_secs(20);
const BATTERY_SAMPLES: u32 = 8;

fn classify(value: i32, bands: &[Band]) -> Option<Button> {
    for (i, band) in bands.iter().enumerate() {
        let floor = bands.get(i + 1).map_or(i32::MIN, |next| next.upper);
        if floor < value && value <= band.upper {
            return Some(band.button);
        }
    }
    None
}

/// eFuse-offset calibration, required for readings to be comparable to the
/// InputManager band tables (see main.rs where the pins are enabled).
type Cal = AdcCalBasic<ADC1<'static>>;
type BatteryCal = AdcCalCurve<ADC1<'static>>;

pub struct LadderPins {
    pub adc: Adc<'static, ADC1<'static>, Blocking>,
    pub group1: AdcPin<GPIO1<'static>, ADC1<'static>, Cal>,
    pub group2: AdcPin<GPIO2<'static>, ADC1<'static>, Cal>,
    pub battery: Option<AdcPin<GPIO0<'static>, ADC1<'static>, BatteryCal>>,
    pub power: Input<'static>,
}

impl LadderPins {
    /// InputManager::getState for the ADC ladder: the set of held buttons.
    fn state(&mut self) -> ButtonSet {
        let mut state = ButtonSet::default();
        if let Some(b) = read_adc(&mut self.adc, &mut self.group1)
            .and_then(|value| classify(i32::from(value), &GROUP1_BANDS))
        {
            state.insert(b);
        }
        if let Some(b) = read_adc(&mut self.adc, &mut self.group2)
            .and_then(|value| classify(i32::from(value), &GROUP2_BANDS))
        {
            state.insert(b);
        }
        if self.power.is_low() {
            state.insert(Button::Power);
        }
        state
    }

    fn battery_millivolts(&mut self) -> Option<u16> {
        let battery = self.battery.as_mut()?;
        let mut total = 0u32;
        for _ in 0..BATTERY_SAMPLES {
            total += u32::from(read_adc(&mut self.adc, battery)?);
        }
        // GPIO0 sees half the pack voltage through the X4's 2:1 divider.
        Some(((total / BATTERY_SAMPLES) * 2).min(u32::from(u16::MAX)) as u16)
    }
}

/// One blocking oneshot read. The conversion is microseconds, so spinning on
/// `WouldBlock` is fine at a 15ms poll cadence. A hard ADC error reads as
/// "no button" (i32::MAX matches no band) — deliberately indistinguishable
/// from idle rather than a crash in the input path.
fn read_adc<P: AdcChannel, CS: AdcCalScheme<ADC1<'static>>>(
    adc: &mut Adc<'static, ADC1<'static>, Blocking>,
    pin: &mut AdcPin<P, ADC1<'static>, CS>,
) -> Option<u16> {
    loop {
        match adc.read_oneshot(pin) {
            Ok(v) => return Some(v),
            Err(nb::Error::WouldBlock) => continue,
            Err(_) => return None,
        }
    }
}

#[embassy_executor::task]
pub async fn input_task(
    mut pins: LadderPins,
    events: &'static EventChannel,
    mut suppress_power: bool,
) -> ! {
    // Debounce + press/long-press classification (host-tested in
    // ferris-hal); this loop just feeds it samples and real time.
    let mut tracker = InputTracker::new();
    let mut next_battery = Instant::now();
    let mut filtered_battery_mv = None;

    loop {
        let now = Instant::now();
        let raw = suppress_held_until_released(pins.state(), Button::Power, &mut suppress_power);
        tracker.update(raw, now.as_millis(), |event| {
            println!("[INPUT] {event:?}");
            // try_send: if the app is mid-refresh and the queue is
            // full, dropping is better than blocking the poller.
            let _ = events.try_send(event.into());
        });

        if now >= next_battery {
            next_battery = now + BATTERY_POLL;
            if let Some(sample_mv) = pins.battery_millivolts() {
                let millivolts = filtered_battery_mv.map_or(sample_mv, |previous: u16| {
                    ((u32::from(previous) * 3 + u32::from(sample_mv) + 2) / 4) as u16
                });
                filtered_battery_mv = Some(millivolts);
                let reading = BatteryReading {
                    percent: x4_battery_percent(millivolts),
                    millivolts,
                    milliamps: 0,
                };
                println!(
                    "[BAT] X4 ADC: {}% {}mV",
                    reading.percent, reading.millivolts
                );
                let _ = events.try_send(Event::Battery(reading));
            }
        }

        Timer::after(POLL).await;
    }
}
