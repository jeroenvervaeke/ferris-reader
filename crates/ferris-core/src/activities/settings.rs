//! Settings screen: the closed list of user-configurable options.
//!
//! CrossPoint-style compact list: one line per setting, name left, current
//! value right, thin rounded highlight on the selected row. Up/Down (and
//! Left/Right) move the selection; Confirm acts on the row — opening the
//! remap wizard for "Front buttons", cycling the value in place for plain
//! enums. Values never change from mere navigation, which is what made the
//! first design remap buttons by accident.

use core::fmt::Write;

use alloc::borrow::Cow;
use alloc::vec::Vec;

use ferris_hal::{Button, InputEvent};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::settings::{cycle, RefreshFrequency, Settings};
use crate::ui::{widgets, METRICS};

/// The rows of the settings list: a closed set, like the home menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    FrontButtons,
    RefreshFrequency,
    DisableCache,
}

impl Item {
    const ALL: [Item; 3] = [
        Item::FrontButtons,
        Item::RefreshFrequency,
        Item::DisableCache,
    ];

    fn label(self) -> &'static str {
        match self {
            Item::FrontButtons => "Front buttons",
            Item::RefreshFrequency => "Full refresh",
            Item::DisableCache => "Disable cache",
        }
    }
}

/// Short per-role labels for the front-button summary value.
fn role_short(role: Button) -> &'static str {
    match role {
        Button::Back => "Back",
        Button::Confirm => "OK",
        Button::Left => "<",
        Button::Right => ">",
        Button::Up | Button::Down | Button::Power => "?",
    }
}

/// Holds its own copy of the settings while open (the app's copy is updated
/// on every `UpdateSettings`, so the two never actually diverge — the copy
/// just keeps `render` a pure function of activity state). Returning from
/// the wizard re-syncs the copy through `on_settings_changed`.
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

    /// Called by the app when a child activity (the wizard) committed new
    /// settings, so the summary row shows them when this screen repaints.
    pub fn on_settings_changed(&mut self, settings: Settings) {
        self.settings = settings;
    }

    fn value_text(&self, item: Item) -> heapless::String<24> {
        let mut value = heapless::String::new();
        match item {
            Item::FrontButtons => {
                // The physical row read left to right.
                for (i, role) in self.settings.front_buttons.roles().iter().enumerate() {
                    if i > 0 {
                        let _ = value.push(' ');
                    }
                    let _ = value.push_str(role_short(*role));
                }
            }
            Item::RefreshFrequency => {
                let _ = write!(value, "{}", self.settings.refresh_frequency.label());
            }
            Item::DisableCache => {
                let _ = value.push_str(if self.settings.disable_cache {
                    "On"
                } else {
                    "Off"
                });
            }
        }
        value
    }

    fn select(&mut self, item: Item) -> Outcome {
        self.selected = item;
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Confirm on the selected row.
    fn activate(&mut self) -> Outcome {
        match self.selected {
            Item::FrontButtons => Outcome::Push(ActivityKind::ButtonRemap),
            Item::RefreshFrequency => {
                self.settings.refresh_frequency = cycle(
                    &RefreshFrequency::ALL,
                    self.settings.refresh_frequency,
                    true,
                );
                Outcome::UpdateSettings(self.settings)
            }
            Item::DisableCache => {
                self.settings.disable_cache = !self.settings.disable_cache;
                Outcome::UpdateSettings(self.settings)
            }
        }
    }
}

impl Activity for SettingsActivity {
    fn name(&self) -> &'static str {
        "settings"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => {
                self.select(cycle(&Item::ALL, self.selected, true))
            }
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => {
                self.select(cycle(&Item::ALL, self.selected, false))
            }
            Event::Input(InputEvent::Press(Button::Confirm)) => self.activate(),
            Event::Input(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
        let rows: Vec<Widget<'_>> = Item::ALL
            .iter()
            .map(|item| {
                widgets::list_row(
                    Cow::Borrowed(item.label()),
                    &self.value_text(*item),
                    *item == self.selected,
                    content_w,
                )
            })
            .collect();
        widgets::screen("Settings", rows)
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: Some(match self.selected {
                Item::FrontButtons => "Remap",
                Item::RefreshFrequency => "Change",
                Item::DisableCache => "Toggle",
            }),
            left: Some("Up"),
            right: Some("Down"),
        }
    }
}
