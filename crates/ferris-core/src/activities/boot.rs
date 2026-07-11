//! Boot splash. Shown while the shell initializes storage etc.; advances to
//! Home on the first tick (the shell decides how long that takes).

use alloc::borrow::Cow;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;

use crate::activity::{Activity, ActivityKind, Ctx, Event, Outcome};
use crate::render::{Align, Element, Font, RenderCtx};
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

    fn scene(&self, ctx: RenderCtx) -> Vec<Element<'_>> {
        let w = ctx.dimensions.width;
        let h = ctx.dimensions.height;
        let center_x = (w / 2) as i32;
        alloc::vec![
            Element::Text {
                text: Cow::Borrowed(FIRMWARE_NAME),
                font: Font::Title,
                align: Align::Center,
                x: center_x,
                y: (h / 2) as i32 - 20,
                color: BinaryColor::On,
            },
            Element::Text {
                text: Cow::Owned(alloc::format!("v{FIRMWARE_VERSION}")),
                font: Font::Body,
                align: Align::Center,
                x: center_x,
                y: (h / 2) as i32 + 24,
                color: BinaryColor::On,
            },
            Element::Text {
                text: Cow::Borrowed(ctx.model.name()),
                font: Font::Small,
                align: Align::Center,
                x: center_x,
                y: h as i32 - 30,
                color: BinaryColor::On,
            },
        ]
    }
}
