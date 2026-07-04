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
use esp_hal::analog::adc::{Adc, AdcChannel, AdcPin};
use esp_hal::gpio::Input;
use esp_hal::peripherals::{ADC1, GPIO1, GPIO2};
use esp_hal::Blocking;
use ferris_core::runner::EventChannel;
use ferris_hal::{Button, InputEvent};

/// Band tables from InputManager.cpp (`ADC_RANGES_1/2`), paired with the
/// buttons they decode to — one source of truth per group, so a band index
/// can never silently map to the wrong button. A reading v matches band i
/// when `ranges[i+1] < v <= ranges[i]`; idle (pulled high) reads above 3900
/// and matches nothing.
const GROUP1_RANGES: [i32; 5] = [3900, 3100, 2090, 750, i32::MIN];
const GROUP1_BUTTONS: [Button; 4] = [Button::Back, Button::Confirm, Button::Left, Button::Right];
const GROUP2_RANGES: [i32; 3] = [3900, 1120, i32::MIN];
const GROUP2_BUTTONS: [Button; 2] = [Button::Up, Button::Down];

const DEBOUNCE: Duration = Duration::from_millis(5);
const POLL: Duration = Duration::from_millis(15);

fn classify(value: i32, ranges: &[i32], buttons: &[Button]) -> Option<Button> {
    debug_assert_eq!(ranges.len(), buttons.len() + 1);
    (0..buttons.len())
        .find(|&i| ranges[i + 1] < value && value <= ranges[i])
        .map(|i| buttons[i])
}

/// A set of currently-held buttons. Bit positions come from the `Button`
/// discriminants (`ferris-hal`), never from local index math.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ButtonSet(u8);

impl ButtonSet {
    fn insert(&mut self, button: Button) {
        self.0 |= 1 << button as u8;
    }

    /// Buttons held in `self` that were not held in `previous`.
    fn newly_pressed(self, previous: ButtonSet) -> impl Iterator<Item = Button> {
        let edges = self.0 & !previous.0;
        Button::ALL
            .into_iter()
            .filter(move |&b| edges & (1 << b as u8) != 0)
    }
}

pub struct LadderPins {
    pub adc: Adc<'static, ADC1<'static>, Blocking>,
    pub group1: AdcPin<GPIO1<'static>, ADC1<'static>>,
    pub group2: AdcPin<GPIO2<'static>, ADC1<'static>>,
    pub power: Input<'static>,
}

impl LadderPins {
    /// InputManager::getState for the ADC ladder: the set of held buttons.
    fn state(&mut self) -> ButtonSet {
        let mut state = ButtonSet::default();
        if let Some(b) = classify(
            read_adc(&mut self.adc, &mut self.group1),
            &GROUP1_RANGES,
            &GROUP1_BUTTONS,
        ) {
            state.insert(b);
        }
        if let Some(b) = classify(
            read_adc(&mut self.adc, &mut self.group2),
            &GROUP2_RANGES,
            &GROUP2_BUTTONS,
        ) {
            state.insert(b);
        }
        if self.power.is_low() {
            state.insert(Button::Power);
        }
        state
    }
}

/// One blocking oneshot read. The conversion is microseconds, so spinning on
/// `WouldBlock` is fine at a 15ms poll cadence. A hard ADC error reads as
/// "no button" (i32::MAX matches no band) — deliberately indistinguishable
/// from idle rather than a crash in the input path.
fn read_adc<P: AdcChannel>(
    adc: &mut Adc<'static, ADC1<'static>, Blocking>,
    pin: &mut AdcPin<P, ADC1<'static>>,
) -> i32 {
    loop {
        match adc.read_oneshot(pin) {
            Ok(v) => return i32::from(v),
            Err(nb::Error::WouldBlock) => continue,
            Err(_) => return i32::MAX,
        }
    }
}

#[embassy_executor::task]
pub async fn input_task(mut pins: LadderPins, events: &'static EventChannel) -> ! {
    let mut last_state = ButtonSet::default();
    let mut current_state = ButtonSet::default();
    let mut last_change = Instant::now();

    loop {
        let state = pins.state();

        // InputManager::update() debounce: the raw state must hold for
        // DEBOUNCE before edges are applied.
        if state != last_state {
            last_change = Instant::now();
            last_state = state;
        } else if state != current_state && last_change.elapsed() >= DEBOUNCE {
            for button in state.newly_pressed(current_state) {
                // try_send: if the app is mid-refresh and the queue is
                // full, dropping is better than blocking the poller.
                let _ = events.try_send(InputEvent::Press(button).into());
            }
            current_state = state;
        }

        Timer::after(POLL).await;
    }
}
