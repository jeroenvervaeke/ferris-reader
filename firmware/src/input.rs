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

use crate::runner::EventChannel;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::analog::adc::{Adc, AdcCalBasic, AdcCalScheme, AdcChannel, AdcPin};
use esp_hal::gpio::Input;
use esp_hal::peripherals::{ADC1, GPIO1, GPIO2};
use esp_hal::Blocking;
use esp_println::println;
use ferris_hal::{Button, InputEvent};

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

const DEBOUNCE: Duration = Duration::from_millis(5);
const POLL: Duration = Duration::from_millis(15);

fn classify(value: i32, bands: &[Band]) -> Option<Button> {
    for (i, band) in bands.iter().enumerate() {
        let floor = bands.get(i + 1).map_or(i32::MIN, |next| next.upper);
        if floor < value && value <= band.upper {
            return Some(band.button);
        }
    }
    None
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

/// eFuse-offset calibration, required for readings to be comparable to the
/// InputManager band tables (see main.rs where the pins are enabled).
type Cal = AdcCalBasic<ADC1<'static>>;

pub struct LadderPins {
    pub adc: Adc<'static, ADC1<'static>, Blocking>,
    pub group1: AdcPin<GPIO1<'static>, ADC1<'static>, Cal>,
    pub group2: AdcPin<GPIO2<'static>, ADC1<'static>, Cal>,
    pub power: Input<'static>,
}

impl LadderPins {
    /// InputManager::getState for the ADC ladder: the set of held buttons.
    fn state(&mut self) -> ButtonSet {
        let mut state = ButtonSet::default();
        if let Some(b) = classify(read_adc(&mut self.adc, &mut self.group1), &GROUP1_BANDS) {
            state.insert(b);
        }
        if let Some(b) = classify(read_adc(&mut self.adc, &mut self.group2), &GROUP2_BANDS) {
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
fn read_adc<P: AdcChannel, CS: AdcCalScheme<ADC1<'static>>>(
    adc: &mut Adc<'static, ADC1<'static>, Blocking>,
    pin: &mut AdcPin<P, ADC1<'static>, CS>,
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
    // Last raw (un-debounced) sample; changes reset the debounce clock.
    let mut last_raw = ButtonSet::default();
    // The debounced state edges are computed against.
    let mut debounced = ButtonSet::default();
    let mut last_change = Instant::now();

    loop {
        let raw = pins.state();

        // InputManager::update() debounce: the raw state must hold for
        // DEBOUNCE before edges are applied.
        if raw != last_raw {
            last_change = Instant::now();
            last_raw = raw;
        } else if raw != debounced && last_change.elapsed() >= DEBOUNCE {
            for button in raw.newly_pressed(debounced) {
                println!("[INPUT] press: {button:?}");
                // try_send: if the app is mid-refresh and the queue is
                // full, dropping is better than blocking the poller.
                let _ = events.try_send(InputEvent::Press(button).into());
            }
            debounced = raw;
        }

        Timer::after(POLL).await;
    }
}
