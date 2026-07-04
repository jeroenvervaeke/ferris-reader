//! Home menu: entry point after boot. Mirrors the role of the C++
//! `HomeActivity`; menu entries beyond About are placeholders until their
//! activities are ported.

use embedded_graphics::mono_font::ascii::{FONT_10X20, FONT_6X10};
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{PrimitiveStyle, Rectangle};
use embedded_graphics::text::{Alignment, Text};
use ferris_hal::{Button, InputEvent, TiltDirection};

use crate::activity::{Activity, ActivityKind, Ctx, Event, RenderRequest, Transition};
use crate::framebuffer::FrameBuffer;

const ITEMS: &[&str] = &["Library", "Recent Books", "Settings", "About"];
const ABOUT_INDEX: usize = 3;

pub struct HomeActivity {
    selected: usize,
}

impl HomeActivity {
    pub fn new() -> Self {
        Self { selected: 0 }
    }

    fn move_selection(&mut self, delta: isize) -> (Transition, RenderRequest) {
        let len = ITEMS.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(len)) as usize;
        (Transition::None, RenderRequest::Partial)
    }
}

impl Default for HomeActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity for HomeActivity {
    fn name(&self) -> &'static str {
        "home"
    }

    fn on_event(&mut self, ctx: &Ctx, event: Event) -> (Transition, RenderRequest) {
        match event {
            Event::Input(InputEvent::Press(Button::Down))
            | Event::Input(InputEvent::Press(Button::Right)) => self.move_selection(1),
            Event::Input(InputEvent::Press(Button::Up))
            | Event::Input(InputEvent::Press(Button::Left)) => self.move_selection(-1),
            // Tilt only exists on IMU-equipped devices (X3); the guard is
            // defense in depth — the shell never delivers Tilt otherwise.
            Event::Input(InputEvent::Tilt(dir)) if ctx.caps.imu => match dir {
                TiltDirection::Forward => self.move_selection(1),
                TiltDirection::Backward => self.move_selection(-1),
            },
            Event::Input(InputEvent::Press(Button::Confirm)) => {
                if self.selected == ABOUT_INDEX {
                    (Transition::Push(ActivityKind::About), RenderRequest::Full)
                } else {
                    // Not yet ported — stay put.
                    (Transition::None, RenderRequest::None)
                }
            }
            _ => (Transition::None, RenderRequest::None),
        }
    }

    fn render(&self, ctx: &Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, h) = fb.size();
        let title = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
        let small = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);
        let inverted = MonoTextStyle::new(&FONT_10X20, BinaryColor::Off);

        let _ = Text::with_alignment(
            "ferris-reader",
            Point::new((w / 2) as i32, 40),
            title,
            Alignment::Center,
        )
        .draw(fb);

        let row_height: i32 = 48;
        let top: i32 = 90;
        for (i, label) in ITEMS.iter().enumerate() {
            let y = top + i as i32 * row_height;
            if i == self.selected {
                let _ = Rectangle::new(
                    Point::new(20, y - 30),
                    Size::new(w - 40, row_height as u32 - 6),
                )
                .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
                .draw(fb);
                let _ = Text::with_alignment(
                    label,
                    Point::new((w / 2) as i32, y),
                    inverted,
                    Alignment::Center,
                )
                .draw(fb);
            } else {
                let _ = Text::with_alignment(
                    label,
                    Point::new((w / 2) as i32, y),
                    title,
                    Alignment::Center,
                )
                .draw(fb);
            }
        }

        let _ = Text::with_alignment(
            ctx.model.name(),
            Point::new((w / 2) as i32, h as i32 - 16),
            small,
            Alignment::Center,
        )
        .draw(fb);
    }
}
