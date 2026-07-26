//! Settings screen: the closed list of user-configurable options.
//!
//! Compact list: one line per setting, name left, current
//! value right, thin rounded highlight on the selected row. Up/Down (and
//! Left/Right) move the selection; Confirm acts on the row — opening the
//! remap wizard for "Front buttons", cycling the value in place for plain
//! enums. Values never change from mere navigation, which is what made the
//! first design remap buttons by accident.

use core::fmt::Write;

use alloc::borrow::Cow;
use alloc::vec::Vec;

use ferris_hal::{Button, Clock, DeviceModel, InputEvent};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::settings::{cycle, ImageTones, RefreshFrequency, Settings};
use crate::typography::ReadSize;
use crate::ui::{widgets, METRICS};

/// The rows of the settings list. "Set clock" is present only on RTC-capable
/// models, so the applicable set is built per device (see
/// [`SettingsActivity::items`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    FrontButtons,
    FontSize,
    TextAntialias,
    ImageTones,
    RefreshFrequency,
    DisableCache,
    SetClock,
}

impl Item {
    fn label(self) -> &'static str {
        match self {
            Item::FrontButtons => "Front buttons",
            Item::FontSize => "Font size",
            Item::TextAntialias => "Text antialias",
            Item::ImageTones => "Image tones",
            Item::RefreshFrequency => "Full refresh",
            Item::DisableCache => "Disable cache",
            Item::SetClock => "Set clock",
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
    /// The device model — fixes which rows apply (the clock row needs an RTC).
    model: DeviceModel,
    /// The current time when this screen opened, shown on the "Set clock" row
    /// and used to seed the picker. A hint: stale by up to a minute is fine.
    clock: Option<Clock>,
    selected: Item,
    /// Row values, rebuilt only when settings or the clock changes. Keeping
    /// the inline strings behind one fallibly grown allocation avoids making
    /// every slot in the app's activity stack carry all six buffers.
    values: Vec<heapless::String<24>>,
}

impl SettingsActivity {
    pub fn new(settings: Settings, model: DeviceModel, clock: Option<Clock>) -> Self {
        let mut activity = Self {
            settings,
            model,
            clock,
            selected: Item::FrontButtons,
            values: Vec::new(),
        };
        activity.refresh_values();
        activity
    }

    /// The rows that apply to this device, in display order. "Set clock" is
    /// omitted on models without an RTC (the X4).
    fn items(&self) -> heapless::Vec<Item, 7> {
        let mut items = heapless::Vec::new();
        let _ = items.push(Item::FrontButtons);
        let _ = items.push(Item::FontSize);
        let _ = items.push(Item::TextAntialias);
        let _ = items.push(Item::ImageTones);
        let _ = items.push(Item::RefreshFrequency);
        let _ = items.push(Item::DisableCache);
        if self.model.caps().rtc {
            let _ = items.push(Item::SetClock);
        }
        items
    }

    /// Called by the app when a child activity (the wizard) committed new
    /// settings, so the summary row shows them when this screen repaints.
    pub fn on_settings_changed(&mut self, settings: Settings) {
        self.settings = settings;
        self.refresh_values();
    }

    /// Called by the app when the clock setter committed a new time, so the
    /// "Set clock" row shows it (not the stale snapshot from when this screen
    /// opened) once the setter pops back.
    pub fn on_clock_changed(&mut self, clock: Clock) {
        self.clock = Some(clock);
        self.refresh_values();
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
            Item::FontSize => {
                let _ = value.push_str(self.settings.font_size.label());
            }
            Item::TextAntialias => {
                let _ = value.push_str(if self.settings.text_antialias {
                    "On"
                } else {
                    "Off"
                });
            }
            Item::ImageTones => {
                let _ = value.push_str(self.settings.image_tones.label());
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
            Item::SetClock => match self.clock {
                Some(clock) => {
                    let _ = write!(value, "{:02}:{:02}", clock.hour(), clock.minute());
                }
                None => {
                    let _ = value.push_str("--:--");
                }
            },
        }
        value
    }

    fn refresh_values(&mut self) {
        self.values.clear();
        let items = self.items();
        if self.values.try_reserve_exact(items.len()).is_err() {
            return;
        }
        for item in items {
            let value = self.value_text(item);
            self.values.push(value);
        }
    }

    fn select(&mut self, item: Item) -> Outcome {
        self.selected = item;
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Confirm on the selected row.
    fn activate(&mut self) -> Outcome {
        match self.selected {
            Item::FrontButtons => Outcome::Push(ActivityKind::ButtonRemap),
            Item::FontSize => {
                self.settings.font_size = cycle(&ReadSize::ALL, self.settings.font_size, true);
                Outcome::UpdateSettings(self.settings)
            }
            Item::TextAntialias => {
                self.settings.text_antialias = !self.settings.text_antialias;
                Outcome::UpdateSettings(self.settings)
            }
            Item::ImageTones => {
                self.settings.image_tones =
                    cycle(&ImageTones::ALL, self.settings.image_tones, true);
                Outcome::UpdateSettings(self.settings)
            }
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
            Item::SetClock => Outcome::Push(ActivityKind::SetClock),
        }
    }
}

impl Activity for SettingsActivity {
    fn name(&self) -> &'static str {
        "settings"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                self.select(cycle(&self.items(), self.selected, true))
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                self.select(cycle(&self.items(), self.selected, false))
            }
            Event::Action(InputEvent::Press(Button::Confirm)) => self.activate(),
            Event::Action(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
        let items = self.items();
        if self.values.len() != items.len() {
            return Widget::Skip;
        }
        let mut rows = Vec::new();
        if rows.try_reserve_exact(items.len()).is_err() {
            return Widget::Skip;
        }
        for (item, value) in items.iter().zip(&self.values) {
            rows.push(widgets::list_row(
                Cow::Borrowed(item.label()),
                value,
                *item == self.selected,
                content_w,
            ));
        }
        widgets::screen("Settings", rows)
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: Some(match self.selected {
                Item::FrontButtons => "Remap",
                Item::FontSize | Item::ImageTones | Item::RefreshFrequency => "Change",
                Item::TextAntialias | Item::DisableCache => "Toggle",
                Item::SetClock => "Set",
            }),
            left: Some("Up"),
            right: Some("Down"),
        }
    }
}
