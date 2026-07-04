//! About screen: firmware and device facts. Doubles as the proof that
//! device-specific capabilities flow through to the UI (and are testable in
//! the emulator).

use embedded_graphics::mono_font::ascii::{FONT_10X20, FONT_6X10};
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::text::{Alignment, Text};
use ferris_hal::{Button, InputEvent};

use crate::activity::{Activity, Ctx, Event, RenderRequest, Transition};
use crate::framebuffer::FrameBuffer;
use crate::{FIRMWARE_NAME, FIRMWARE_VERSION};

pub struct AboutActivity;

impl AboutActivity {
    pub fn new() -> Self {
        Self
    }
}

impl Default for AboutActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity for AboutActivity {
    fn name(&self) -> &'static str {
        "about"
    }

    fn on_event(&mut self, _ctx: &Ctx, event: Event) -> (Transition, RenderRequest) {
        match event {
            Event::Input(InputEvent::Press(Button::Back)) => (Transition::Pop, RenderRequest::Full),
            _ => (Transition::None, RenderRequest::None),
        }
    }

    fn render(&self, ctx: &Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, _h) = fb.size();
        let title = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
        let small = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);
        let center_x = (w / 2) as i32;

        let _ = Text::with_alignment("About", Point::new(center_x, 40), title, Alignment::Center)
            .draw(fb);

        let mut line = heapless::String::<64>::new();
        let _ = core::fmt::write(
            &mut line,
            format_args!("{FIRMWARE_NAME} v{FIRMWARE_VERSION}"),
        );
        let _ = Text::with_alignment(&line, Point::new(center_x, 90), small, Alignment::Center)
            .draw(fb);

        let _ = Text::with_alignment(
            ctx.model.name(),
            Point::new(center_x, 110),
            small,
            Alignment::Center,
        )
        .draw(fb);

        let caps = [
            ("IMU (tilt page turn)", ctx.caps.imu),
            ("BQ27220 fuel gauge", ctx.caps.fuel_gauge),
            ("External RTC", ctx.caps.rtc),
        ];
        for (i, (label, present)) in caps.iter().enumerate() {
            let mut row = heapless::String::<64>::new();
            let _ = core::fmt::write(
                &mut row,
                format_args!("{label}: {}", if *present { "yes" } else { "no" }),
            );
            let _ = Text::with_alignment(
                &row,
                Point::new(center_x, 150 + i as i32 * 18),
                small,
                Alignment::Center,
            )
            .draw(fb);
        }

        let _ = Text::with_alignment(
            "[Back] to return",
            Point::new(center_x, 240),
            small,
            Alignment::Center,
        )
        .draw(fb);
    }
}
