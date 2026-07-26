//! Grayscale test card: four labelled tone bands (white → light gray → dark
//! gray → black), the classic panel test pattern. This is the built-in
//! consumer of the 4-level grayscale pipeline — reachable from the serial
//! debug channel (`gray`) and the emulator API, it drives the exact
//! base-frame → nudge-planes → gray-refresh → rebase sequence any future gray
//! content (images, AA text) will use, so waveform and revert behaviour can
//! be verified on glass and asserted in emulator tests.

use alloc::borrow::Cow;
use alloc::vec;

use ferris_hal::{Button, InputEvent};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::render::{Ink, RenderCtx};
use crate::typography::{Align, Font};
use crate::ui::widgets;

/// Height of each tone band, in logical pixels — tall enough that a gray
/// level is judged over an area, not a sliver.
const BAND_HEIGHT: u32 = 90;

#[derive(Default)]
pub struct GrayCardActivity;

impl Activity for GrayCardActivity {
    fn name(&self) -> &'static str {
        "graycard"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Action(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, _ctx: RenderCtx) -> Widget<'_> {
        // Each band is a Stack: the tone rule behind, the label on top in a
        // contrasting ink (so the label itself proves knockout works over a
        // flagged gray region, not just over plain paper).
        let band = |tone: Ink, label: &'static str, label_ink: Ink| Widget::Stack {
            height: BAND_HEIGHT,
            children: vec![
                Widget::Band { color: tone },
                widgets::colored(Cow::Borrowed(label), Font::Body, Align::Center, label_ink),
            ],
        };
        widgets::centered_screen(
            8,
            vec![
                widgets::text(Cow::Borrowed("Grayscale"), Font::Title, Align::Center),
                Widget::Spacer { height: 12 },
                band(Ink::White, "white", Ink::Black),
                band(Ink::LightGray, "light gray", Ink::Black),
                band(Ink::DarkGray, "dark gray", Ink::White),
                band(Ink::Black, "black", Ink::White),
            ],
        )
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: None,
            left: None,
            right: None,
        }
    }
}
