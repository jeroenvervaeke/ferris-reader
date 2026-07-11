//! About screen: firmware and device facts. Doubles as the proof that
//! device-specific capabilities flow through to the UI (and are testable in
//! the emulator).

use core::fmt::Write;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{Button, InputEvent, Storage};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::framebuffer::FrameBuffer;
use crate::ui::text;
use crate::{FIRMWARE_NAME, FIRMWARE_VERSION};

#[derive(Default)]
pub struct AboutActivity;

impl Activity for AboutActivity {
    fn name(&self) -> &'static str {
        "about"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event, _storage: &mut dyn Storage) -> Outcome {
        match event {
            Event::Input(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, _) = fb.size();
        let center_x = (w / 2) as i32;
        let ink = BinaryColor::On;
        let body = text::body_font();

        text::draw_centered(&text::title_font(), "About", center_x, 50, ink, fb);

        let mut line = heapless::String::<64>::new();
        let _ = write!(line, "{FIRMWARE_NAME} v{FIRMWARE_VERSION}");
        text::draw_centered(&body, &line, center_x, 130, ink, fb);
        text::draw_centered(&body, ctx.model.name(), center_x, 170, ink, fb);

        let caps = [
            ("IMU (tilt page turn)", ctx.caps().imu),
            ("BQ27220 fuel gauge", ctx.caps().fuel_gauge),
            ("External RTC", ctx.caps().rtc),
        ];
        for (i, (label, present)) in caps.iter().enumerate() {
            let mut row = heapless::String::<64>::new();
            let _ = write!(row, "{label}: {}", if *present { "yes" } else { "no" });
            text::draw_centered(&body, &row, center_x, 240 + i as i32 * 40, ink, fb);
        }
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
