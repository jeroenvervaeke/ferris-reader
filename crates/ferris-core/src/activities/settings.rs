//! Settings screen: the closed list of user-configurable options.
//!
//! Mirrors the role of the C++ `SettingsActivity` at the current feature
//! surface: only settings something actually consumes are listed (front
//! button layout — the `MappedInputManager`-style remap — and the fast
//! refresh escalation frequency). Each change commits immediately through
//! [`Outcome::UpdateSettings`], so a remap takes effect on the very next
//! button press and a battery pull loses nothing.

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{PrimitiveStyle, Rectangle};
use ferris_hal::{Button, InputEvent};

use crate::activities::text;
use crate::activity::{Activity, Ctx, Event, Outcome, RenderRequest};
use crate::framebuffer::FrameBuffer;
use crate::settings::{cycle, FrontButtonLayout, RefreshFrequency, Settings};

/// The rows of the settings list: a closed set, like the home menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    FrontButtons,
    RefreshFrequency,
}

impl Item {
    const ALL: [Item; 2] = [Item::FrontButtons, Item::RefreshFrequency];

    fn label(self) -> &'static str {
        match self {
            Item::FrontButtons => "Front buttons",
            Item::RefreshFrequency => "Full refresh",
        }
    }

    /// Wrapping successor/predecessor via the shared cycle helper, so a new
    /// row only needs to be added to `ALL`.
    fn next(self) -> Self {
        cycle(&Self::ALL, self, true)
    }

    fn prev(self) -> Self {
        cycle(&Self::ALL, self, false)
    }
}

/// Holds its own copy of the settings while open (the app's copy is updated
/// on every `UpdateSettings`, so the two never actually diverge — the copy
/// just keeps `render` a pure function of activity state).
pub struct SettingsActivity {
    settings: Settings,
    selected: Item,
}

impl SettingsActivity {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            selected: Item::FrontButtons,
        }
    }

    fn value_label(&self, item: Item) -> &'static str {
        match item {
            Item::FrontButtons => self.settings.front_button_layout.label(),
            Item::RefreshFrequency => self.settings.refresh_frequency.label(),
        }
    }

    /// Cycle the selected row's value and commit.
    fn change(&mut self, forward: bool) -> Outcome {
        match self.selected {
            Item::FrontButtons => {
                self.settings.front_button_layout = cycle(
                    &FrontButtonLayout::ALL,
                    self.settings.front_button_layout,
                    forward,
                );
            }
            Item::RefreshFrequency => {
                self.settings.refresh_frequency = cycle(
                    &RefreshFrequency::ALL,
                    self.settings.refresh_frequency,
                    forward,
                );
            }
        }
        Outcome::UpdateSettings(self.settings)
    }
}

impl Activity for SettingsActivity {
    fn name(&self) -> &'static str {
        "settings"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Input(InputEvent::Press(Button::Down)) => {
                self.selected = self.selected.next();
                Outcome::Stay(RenderRequest::Fast)
            }
            Event::Input(InputEvent::Press(Button::Up)) => {
                self.selected = self.selected.prev();
                Outcome::Stay(RenderRequest::Fast)
            }
            // Confirm and Right cycle forward, Left backward — matching the
            // value-cycling convention of the C++ settings list.
            Event::Input(InputEvent::Press(Button::Confirm | Button::Right)) => self.change(true),
            Event::Input(InputEvent::Press(Button::Left)) => self.change(false),
            Event::Input(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn render(&self, _ctx: Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, h) = fb.size();
        let center_x = (w / 2) as i32;

        text::draw_centered(
            &text::title_font(),
            "Settings",
            center_x,
            50,
            BinaryColor::On,
            fb,
        );

        let body = text::body_font();
        let row_height: i32 = 96;
        let top: i32 = 150;
        let margin: i32 = 24;
        for (i, item) in Item::ALL.iter().enumerate() {
            let y = top + i as i32 * row_height;
            let selected = *item == self.selected;
            let ink = if selected {
                // Selected row: filled bar, inverted text (home-menu style).
                let _ = Rectangle::new(
                    Point::new(margin - 8, y - 26),
                    Size::new(w - 2 * (margin as u32 - 8), row_height as u32 - 16),
                )
                .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
                .draw(fb);
                BinaryColor::Off
            } else {
                BinaryColor::On
            };
            text::draw_left(&body, item.label(), margin, y, ink, fb);
            text::draw_left(
                &text::small_font(),
                self.value_label(*item),
                margin,
                y + 34,
                ink,
                fb,
            );
        }

        text::draw_centered(
            &text::small_font(),
            "[OK/>] change   [Back] return",
            center_x,
            h as i32 - 40,
            BinaryColor::On,
            fb,
        );
    }
}
