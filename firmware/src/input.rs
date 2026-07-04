//! Xteink button input: ADC resistor ladder + power GPIO.
//!
//! Ported from freeink-sdk `libs/hardware/InputManager` (XteinkAdcLadder
//! style, shared by X3 and X4):
//! - GPIO1 (ADC1_CH1): Back / Confirm / Left / Right resistor dividers
//! - GPIO2 (ADC1_CH2): Up / Down
//! - GPIO3: power button, INPUT_PULLUP, pressed = LOW (BoardConfig.h
//!   XTEINK_X3 input.power = 3, powerActiveHigh = false)
//! - 11dB ADC attenuation, band classification `ranges[i+1] < v <= ranges[i]`
//! - 5ms debounce, ~15ms poll cadence (InputManager DEBOUNCE_DELAY /
//!   beginAsync pollMs)
//!
//! Press edges are pushed into the core's event channel. Long-press
//! semantics land later with the settings/sleep work.

use embassy_time::{Duration, Instant, Timer};
use esp_hal::analog::adc::{Adc, AdcPin};
use esp_hal::gpio::Input;
use esp_hal::peripherals::{ADC1, GPIO1, GPIO2};
use esp_hal::Blocking;
use ferris_core::activity::Event;
use ferris_core::runner::EventChannel;
use ferris_hal::{Button, InputEvent};

/// Band tables from InputManager.cpp (`ADC_RANGES_1/2`); a reading v matches
/// band i when ranges[i+1] < v <= ranges[i]. Idle (pulled high) reads above
/// 3900 and matches nothing.
const RANGES_1: [i32; 5] = [3900, 3100, 2090, 750, i32::MIN];
const RANGES_2: [i32; 3] = [3900, 1120, i32::MIN];

const DEBOUNCE: Duration = Duration::from_millis(5);
const POLL: Duration = Duration::from_millis(15);

/// Button bit positions, matching InputManager BTN_* indices.
const BUTTONS: [Button; 7] = [
    Button::Back,
    Button::Confirm,
    Button::Left,
    Button::Right,
    Button::Up,
    Button::Down,
    Button::Power,
];

fn classify(value: i32, ranges: &[i32]) -> Option<usize> {
    (0..ranges.len() - 1).find(|&i| ranges[i + 1] < value && value <= ranges[i])
}

pub struct LadderPins {
    pub adc: Adc<'static, ADC1<'static>, Blocking>,
    pub group1: AdcPin<GPIO1<'static>, ADC1<'static>>,
    pub group2: AdcPin<GPIO2<'static>, ADC1<'static>>,
    pub power: Input<'static>,
}

impl LadderPins {
    fn read_adc(&mut self, group: u8) -> i32 {
        // read_oneshot is nb-based; the conversion is microseconds, so
        // spinning here is fine at a 15ms poll cadence.
        loop {
            let r = match group {
                1 => self.adc.read_oneshot(&mut self.group1),
                _ => self.adc.read_oneshot(&mut self.group2),
            };
            match r {
                Ok(v) => return v as i32,
                Err(nb::Error::WouldBlock) => continue,
                Err(_) => return i32::MAX, // classifies as no button
            }
        }
    }

    /// InputManager::getState for the ADC ladder: a bitmask of BTN_* levels.
    fn state(&mut self) -> u8 {
        let mut state = 0u8;
        if let Some(b) = classify(self.read_adc(1), &RANGES_1) {
            state |= 1 << b;
        }
        if let Some(b) = classify(self.read_adc(2), &RANGES_2) {
            state |= 1 << (b + 4);
        }
        if self.power.is_low() {
            state |= 1 << 6;
        }
        state
    }
}

#[embassy_executor::task]
pub async fn input_task(mut pins: LadderPins, events: &'static EventChannel) -> ! {
    let mut last_state = 0u8;
    let mut current_state = 0u8;
    let mut last_change = Instant::now();

    loop {
        let state = pins.state();

        // InputManager::update() debounce: the raw state must hold for
        // DEBOUNCE before edges are applied.
        if state != last_state {
            last_change = Instant::now();
            last_state = state;
        } else if state != current_state && last_change.elapsed() >= DEBOUNCE {
            let pressed_edges = state & !current_state;
            for (i, button) in BUTTONS.iter().enumerate() {
                if pressed_edges & (1 << i) != 0 {
                    // try_send: if the app is mid-refresh and the queue is
                    // full, dropping is better than blocking the poller.
                    let _ = events.try_send(Event::Input(InputEvent::Press(*button)));
                }
            }
            current_state = state;
        }

        Timer::after(POLL).await;
    }
}
