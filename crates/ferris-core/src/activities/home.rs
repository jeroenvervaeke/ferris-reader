//! Home menu: entry point after boot. Mirrors the role of the C++
//! `HomeActivity`; menu entries beyond About are placeholders until their
//! activities are ported.

use embedded_graphics::mono_font::ascii::FONT_10X20;
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{PrimitiveStyle, Rectangle};
use embedded_graphics::text::{Alignment, Text};
use ferris_hal::{Button, InputEvent, TiltDirection};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::framebuffer::FrameBuffer;
use crate::ui::{text, METRICS};
use crate::FIRMWARE_NAME;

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
            MenuItem::Settings => Some(ActivityKind::Settings),
            MenuItem::About => Some(ActivityKind::About),
            MenuItem::Library | MenuItem::RecentBooks => None,
        }
    }

    /// Wrapping successor. Exhaustive on purpose: a new menu entry must be
    /// routed into the cycle explicitly or the build fails.
    fn next(self) -> Self {
        match self {
            MenuItem::Library => MenuItem::RecentBooks,
            MenuItem::RecentBooks => MenuItem::Settings,
            MenuItem::Settings => MenuItem::About,
            MenuItem::About => MenuItem::Library,
        }
    }

    /// Wrapping predecessor.
    fn prev(self) -> Self {
        match self {
            MenuItem::Library => MenuItem::About,
            MenuItem::RecentBooks => MenuItem::Library,
            MenuItem::Settings => MenuItem::RecentBooks,
            MenuItem::About => MenuItem::Settings,
        }
    }
}

/// The selection is a `MenuItem`, not an index — an out-of-range selection
/// is unrepresentable and there is no array indexing to defend.
pub struct HomeActivity {
    selected: MenuItem,
}

impl Default for HomeActivity {
    fn default() -> Self {
        Self {
            selected: MenuItem::Library,
        }
    }
}

impl HomeActivity {
    fn select(&mut self, item: MenuItem) -> Outcome {
        self.selected = item;
        Outcome::Stay(RenderRequest::Fast)
    }

    fn confirm(&self) -> Outcome {
        match self.selected.target() {
            Some(kind) => Outcome::Push(kind),
            None => Outcome::Stay(RenderRequest::None), // not yet ported
        }
    }
}

impl Activity for HomeActivity {
    fn name(&self) -> &'static str {
        "home"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => {
                self.select(self.selected.next())
            }
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => {
                self.select(self.selected.prev())
            }
            // Tilt is only producible on IMU-equipped devices: the emulator
            // rejects it on an X4 profile and the firmware only spawns an
            // IMU task when the model has one, so no per-event guard here.
            Event::Input(InputEvent::Tilt(TiltDirection::Forward)) => {
                self.select(self.selected.next())
            }
            Event::Input(InputEvent::Tilt(TiltDirection::Backward)) => {
                self.select(self.selected.prev())
            }
            Event::Input(InputEvent::Press(Button::Confirm)) => self.confirm(),
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    // Menu rows deliberately keep the compact 10x20 mono font (the larger
    // u8g2 sizes are for reading surfaces like About) — verified comfortable
    // on the device.
    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, h) = fb.size();
        let center_x = (w / 2) as i32;
        let item_style = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
        let inverted_style = MonoTextStyle::new(&FONT_10X20, BinaryColor::Off);

        text::draw_centered(
            &text::title_font(),
            FIRMWARE_NAME,
            center_x,
            50,
            BinaryColor::On,
            fb,
        );

        let row_height: i32 = 48;
        let top: i32 = 130;
        for (i, item) in MenuItem::ALL.iter().enumerate() {
            let y = top + i as i32 * row_height;
            let style = if *item == self.selected {
                let _ = Rectangle::new(
                    Point::new(20, y - 30),
                    Size::new(w - 40, row_height as u32 - 6),
                )
                .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
                .draw(fb);
                inverted_style
            } else {
                item_style
            };
            let _ = Text::with_alignment(
                item.label(),
                Point::new(center_x, y),
                style,
                Alignment::Center,
            )
            .draw(fb);
        }

        // Device line sits above the button-sheet strip.
        text::draw_centered(
            &text::small_font(),
            ctx.model.name(),
            center_x,
            h as i32 - METRICS.sheet_height as i32 - 16,
            BinaryColor::On,
            fb,
        );
    }

    fn button_labels(&self) -> ButtonLabels {
        // CrossPoint home: Back position stays a stub, the rest guide
        // navigation.
        ButtonLabels {
            back: None,
            confirm: Some("Select"),
            left: Some("Up"),
            right: Some("Down"),
        }
    }
}
