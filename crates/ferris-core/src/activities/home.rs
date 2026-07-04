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

use crate::activity::{Activity, ActivityKind, Ctx, Event, Outcome, RenderRequest};
use crate::framebuffer::FrameBuffer;

/// The home menu's entries: a closed set, so labels, navigation targets,
/// and ordering can never drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuItem {
    Library,
    RecentBooks,
    Settings,
    About,
}

impl MenuItem {
    const ALL: [MenuItem; 4] = [
        MenuItem::Library,
        MenuItem::RecentBooks,
        MenuItem::Settings,
        MenuItem::About,
    ];

    fn label(self) -> &'static str {
        match self {
            MenuItem::Library => "Library",
            MenuItem::RecentBooks => "Recent Books",
            MenuItem::Settings => "Settings",
            MenuItem::About => "About",
        }
    }

    /// Where Confirm navigates; `None` while the target activity is
    /// not yet ported.
    fn target(self) -> Option<ActivityKind> {
        match self {
            MenuItem::About => Some(ActivityKind::About),
            MenuItem::Library | MenuItem::RecentBooks | MenuItem::Settings => None,
        }
    }
}

#[derive(Default)]
pub struct HomeActivity {
    selected: usize,
}

impl HomeActivity {
    fn move_selection(&mut self, delta: isize) -> Outcome {
        let len = MenuItem::ALL.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        Outcome::Stay(RenderRequest::Fast)
    }

    fn confirm(&self) -> Outcome {
        match MenuItem::ALL[self.selected].target() {
            Some(kind) => Outcome::Push(kind),
            None => Outcome::Stay(RenderRequest::None), // not yet ported
        }
    }
}

impl Activity for HomeActivity {
    fn name(&self) -> &'static str {
        "home"
    }

    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => self.move_selection(1),
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => self.move_selection(-1),
            // Tilt only exists on IMU-equipped devices (X3); the guard is
            // defense in depth — the shell never delivers Tilt otherwise.
            Event::Input(InputEvent::Tilt(dir)) if ctx.caps.imu => match dir {
                TiltDirection::Forward => self.move_selection(1),
                TiltDirection::Backward => self.move_selection(-1),
            },
            Event::Input(InputEvent::Press(Button::Confirm)) => self.confirm(),
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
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
        for (i, item) in MenuItem::ALL.iter().enumerate() {
            let y = top + i as i32 * row_height;
            let style = if i == self.selected {
                let _ = Rectangle::new(
                    Point::new(20, y - 30),
                    Size::new(w - 40, row_height as u32 - 6),
                )
                .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
                .draw(fb);
                inverted
            } else {
                title
            };
            let _ = Text::with_alignment(
                item.label(),
                Point::new((w / 2) as i32, y),
                style,
                Alignment::Center,
            )
            .draw(fb);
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
