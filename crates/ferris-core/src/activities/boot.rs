//! Boot splash. Shown while the shell initializes storage etc.; advances to
//! Home on the first tick (the shell decides how long that takes).

use alloc::borrow::Cow;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::DeviceModel;

use crate::activity::{Activity, ActivityKind, Ctx, Event, Outcome};
use crate::render::{Align, Cmd, Font};
use crate::{FIRMWARE_NAME, FIRMWARE_VERSION};

#[derive(Default)]
pub struct BootActivity;

impl Activity for BootActivity {
    fn name(&self) -> &'static str {
        "boot"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            // First tick or any key skips straight to Home.
            Event::Tick | Event::Input(_) => Outcome::Replace(ActivityKind::Home),
        }
    }

    fn scene(&self, model: DeviceModel, size: (u32, u32)) -> Vec<Cmd<'_>> {
        let (w, h) = size;
        let center_x = (w / 2) as i32;
        alloc::vec![
            Cmd::Clear,
            Cmd::Text {
                text: Cow::Borrowed(FIRMWARE_NAME),
                font: Font::Title,
                align: Align::Center,
                x: center_x,
                y: (h / 2) as i32 - 20,
                color: BinaryColor::On,
            },
            Cmd::Text {
                text: Cow::Owned(alloc::format!("v{FIRMWARE_VERSION}")),
                font: Font::Body,
                align: Align::Center,
                x: center_x,
                y: (h / 2) as i32 + 24,
                color: BinaryColor::On,
            },
            Cmd::Text {
                text: Cow::Borrowed(model.name()),
                font: Font::Small,
                align: Align::Center,
                x: center_x,
                y: h as i32 - 30,
                color: BinaryColor::On,
            },
        ]
    }
}
