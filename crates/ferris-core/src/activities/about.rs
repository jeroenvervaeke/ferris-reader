//! About screen: firmware and device facts. Doubles as the proof that
//! device-specific capabilities flow through to the UI (and are testable in
//! the emulator).

use alloc::borrow::Cow;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{Button, DeviceModel, InputEvent};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::render::{Align, Cmd, Font};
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

    fn scene(&self, model: DeviceModel, size: (u32, u32)) -> Vec<Cmd<'_>> {
        let (w, _) = size;
        let center_x = (w / 2) as i32;
        let caps = model.caps();

        let centered = |text, y| Cmd::Text {
            text,
            font: Font::Body,
            align: Align::Center,
            x: center_x,
            y,
            color: BinaryColor::On,
        };

        let mut cmds = alloc::vec![
            Cmd::Clear,
            Cmd::Text {
                text: Cow::Borrowed("About"),
                font: Font::Title,
                align: Align::Center,
                x: center_x,
                y: 50,
                color: BinaryColor::On,
            },
            centered(
                Cow::Owned(alloc::format!("{FIRMWARE_NAME} v{FIRMWARE_VERSION}")),
                130
            ),
            centered(Cow::Borrowed(model.name()), 170),
        ];

        let features = [
            ("IMU (tilt page turn)", caps.imu),
            ("BQ27220 fuel gauge", caps.fuel_gauge),
            ("External RTC", caps.rtc),
        ];
        for (i, (label, present)) in features.iter().enumerate() {
            let yes_no = if *present { "yes" } else { "no" };
            cmds.push(centered(
                Cow::Owned(alloc::format!("{label}: {yes_no}")),
                240 + i as i32 * 40,
            ));
        }
        cmds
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
