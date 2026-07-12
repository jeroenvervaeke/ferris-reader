//! About screen: firmware and device facts. Doubles as the proof that
//! device-specific capabilities flow through to the UI (and are testable in
//! the emulator).

use alloc::borrow::Cow;
use alloc::vec;

use ferris_hal::{Button, InputEvent};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::typography::{Align, Font};
use crate::ui::widgets;
use crate::{FIRMWARE_NAME, FIRMWARE_VERSION};

#[derive(Default)]
pub struct AboutActivity;

impl Activity for AboutActivity {
    fn name(&self) -> &'static str {
        "about"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Input(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let caps = ctx.model.caps();
        let line = |text| widgets::text(text, Font::Body, Align::Center);

        let mut children = vec![
            widgets::text(Cow::Borrowed("About"), Font::Title, Align::Center),
            Widget::Spacer { height: 24 },
            line(Cow::Owned(alloc::format!(
                "{FIRMWARE_NAME} v{FIRMWARE_VERSION}"
            ))),
            line(Cow::Borrowed(ctx.model.name())),
            Widget::Spacer { height: 24 },
        ];

        let features = [
            ("IMU (tilt page turn)", caps.imu),
            ("BQ27220 fuel gauge", caps.fuel_gauge),
            ("External RTC", caps.rtc),
        ];
        for (label, present) in features {
            let yes_no = if present { "yes" } else { "no" };
            children.push(line(Cow::Owned(alloc::format!("{label}: {yes_no}"))));
        }
        widgets::centered_screen(8, children)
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
