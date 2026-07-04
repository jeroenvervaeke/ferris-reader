//! Boot splash. Shown while the shell initializes storage etc.; advances to
//! Home on the first tick (the shell decides how long that takes).

use embedded_graphics::mono_font::ascii::{FONT_10X20, FONT_6X10};
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::text::{Alignment, Text};

use crate::activity::{Activity, ActivityKind, Ctx, Event, RenderRequest, Transition};
use crate::framebuffer::FrameBuffer;
use crate::{FIRMWARE_NAME, FIRMWARE_VERSION};

pub struct BootActivity;

impl BootActivity {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BootActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity for BootActivity {
    fn name(&self) -> &'static str {
        "boot"
    }

    fn on_event(&mut self, _ctx: &Ctx, event: Event) -> (Transition, RenderRequest) {
        match event {
            // First tick or any key skips straight to Home.
            Event::Tick | Event::Input(_) => {
                (Transition::Replace(ActivityKind::Home), RenderRequest::Full)
            }
        }
    }

    fn render(&self, ctx: &Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, h) = fb.size();
        let center_x = (w / 2) as i32;
        let title = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
        let small = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);

        let _ = Text::with_alignment(
            FIRMWARE_NAME,
            Point::new(center_x, (h / 2) as i32 - 10),
            title,
            Alignment::Center,
        )
        .draw(fb);

        let mut version = heapless::String::<32>::new();
        let _ = core::fmt::write(&mut version, format_args!("v{FIRMWARE_VERSION}"));
        let _ = Text::with_alignment(
            &version,
            Point::new(center_x, (h / 2) as i32 + 12),
            small,
            Alignment::Center,
        )
        .draw(fb);

        let _ = Text::with_alignment(
            ctx.model.name(),
            Point::new(center_x, h as i32 - 24),
            small,
            Alignment::Center,
        )
        .draw(fb);
    }
}
