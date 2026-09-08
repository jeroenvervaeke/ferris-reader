//! Settings screens: end-user controls and a separate developer page.
//!
//! Compact list: one line per setting, name left, current
//! value right, thin rounded highlight on the selected row. The front Up/Down
//! controls move the selection, Confirm changes or opens the selected row, and
//! the physical side -/+ buttons optionally step enum values in either
//! direction.

use core::fmt::Write;

use alloc::borrow::Cow;
use alloc::vec::Vec;

use ferris_hal::{Button, Clock, DeviceModel, InputEvent};

use crate::activity::{
    Activity, ActivityKind, ActivityTag, ButtonLabels, Ctx, Event, Outcome, RenderRequest,
    SideButtons,
};
use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::settings::{
    cycle, ImageTones, InactivityTimeout, LightSleepDelay, RefreshFrequency, Settings,
};
use crate::typography::{Align, Font, ReadSize};
use crate::ui::{widgets, METRICS};
use crate::Direction;

const SIDE_CONTROL_INSET: i32 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Developer,
}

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
    InactivityTimeout,
    LightSleepDelay,
    PredecodeBooks,
    Developer,
    DisableCache,
    SetClock,
}

impl Item {
    fn label(self) -> &'static str {
        match self {
            Item::FrontButtons => "Front buttons",
            Item::FontSize => "Font size",
            Item::TextAntialias => "Text smoothing",
            Item::ImageTones => "Images",
            Item::RefreshFrequency => "Clean screen",
            Item::InactivityTimeout => "Auto sleep",
            Item::LightSleepDelay => "Light sleep",
            Item::PredecodeBooks => "Pre-decode books",
            Item::Developer => "Developer",
            Item::DisableCache => "Disable cache",
            Item::SetClock => "Set clock",
        }
    }

    fn applies_on_book_open(self) -> bool {
        matches!(
            self,
            Item::FontSize | Item::TextAntialias | Item::ImageTones
        )
    }

    fn is_enum(self) -> bool {
        matches!(
            self,
            Item::FontSize
                | Item::ImageTones
                | Item::RefreshFrequency
                | Item::InactivityTimeout
                | Item::LightSleepDelay
        )
    }

    fn speed_hint(self) -> Option<&'static str> {
        match self {
            Item::TextAntialias => Some("Smoothing can make page turns slower."),
            Item::ImageTones => Some("B&W modes make image pages faster."),
            _ => None,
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
    page: Page,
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
            page: Page::Main,
            settings,
            model,
            clock,
            selected: Item::FrontButtons,
            values: Vec::new(),
        };
        activity.refresh_values();
        activity
    }

    pub fn developer(settings: Settings, model: DeviceModel, clock: Option<Clock>) -> Self {
        let mut activity = Self {
            page: Page::Developer,
            settings,
            model,
            clock,
            selected: Item::DisableCache,
            values: Vec::new(),
        };
        activity.refresh_values();
        activity
    }

    /// The rows that apply to this device, in display order. "Set clock" is
    /// omitted on models without an RTC (the X4) — it sits last in the const
    /// list exactly so that model difference is a slice, not a per-call
    /// rebuild of the whole list.
    fn items(&self) -> &'static [Item] {
        const DEVELOPER_ITEMS: &[Item] = &[Item::DisableCache];
        const MAIN_ITEMS: &[Item] = &[
            Item::FrontButtons,
            Item::FontSize,
            Item::TextAntialias,
            Item::ImageTones,
            Item::RefreshFrequency,
            Item::InactivityTimeout,
            Item::LightSleepDelay,
            Item::PredecodeBooks,
            Item::Developer,
            Item::SetClock,
        ];
        if self.page == Page::Developer {
            return DEVELOPER_ITEMS;
        }
        if self.model.caps().rtc {
            return MAIN_ITEMS;
        }
        match MAIN_ITEMS.split_last() {
            Some((_, without_clock)) => without_clock,
            None => MAIN_ITEMS,
        }
    }

    /// Which page this instance shows, as the shells' resume discriminant.
    pub(crate) fn tag(&self) -> ActivityTag {
        match self.page {
            Page::Main => ActivityTag::Settings,
            Page::Developer => ActivityTag::DeveloperSettings,
        }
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
            Item::InactivityTimeout => {
                let _ = value.push_str(self.settings.inactivity_timeout.label());
            }
            Item::LightSleepDelay => {
                let _ = value.push_str(self.settings.light_sleep_delay.label());
            }
            Item::PredecodeBooks => {
                let _ = value.push_str(if self.settings.predecode_books {
                    "On"
                } else {
                    "Off"
                });
            }
            Item::Developer => {}
            Item::DisableCache => {
                let _ = value.push_str(if self.settings.disable_cache {
                    "On"
                } else {
                    "Off"
                });
            }
            Item::SetClock => match self.clock {
                Some(clock) => {
                    let _ = write!(value, "{clock}");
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
            let value = self.value_text(*item);
            self.values.push(value);
        }
    }

    fn select(&mut self, item: Item) -> Outcome {
        self.selected = item;
        Outcome::Stay(RenderRequest::Fast)
    }

    fn adjust(&mut self, direction: Direction) -> Outcome {
        match self.selected {
            Item::FontSize => {
                self.settings.font_size = cycle(&ReadSize::ALL, self.settings.font_size, direction);
                Outcome::UpdateSettings(self.settings)
            }
            Item::ImageTones => {
                self.settings.image_tones =
                    cycle(&ImageTones::ALL, self.settings.image_tones, direction);
                Outcome::UpdateSettings(self.settings)
            }
            Item::RefreshFrequency => {
                self.settings.refresh_frequency = cycle(
                    &RefreshFrequency::ALL,
                    self.settings.refresh_frequency,
                    direction,
                );
                Outcome::UpdateSettings(self.settings)
            }
            Item::InactivityTimeout => {
                self.settings.inactivity_timeout = cycle(
                    &InactivityTimeout::ALL,
                    self.settings.inactivity_timeout,
                    direction,
                );
                Outcome::UpdateSettings(self.settings)
            }
            Item::LightSleepDelay => {
                self.settings.light_sleep_delay = cycle(
                    &LightSleepDelay::ALL,
                    self.settings.light_sleep_delay,
                    direction,
                );
                Outcome::UpdateSettings(self.settings)
            }
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    /// Confirm changes the selected row: cycle enums, toggle booleans, or open
    /// action screens.
    fn activate(&mut self) -> Outcome {
        match self.selected {
            Item::FrontButtons => Outcome::Push(ActivityKind::ButtonRemap),
            Item::TextAntialias => {
                self.settings.text_antialias = !self.settings.text_antialias;
                Outcome::UpdateSettings(self.settings)
            }
            Item::Developer => Outcome::Push(ActivityKind::DeveloperSettings),
            Item::DisableCache => {
                self.settings.disable_cache = !self.settings.disable_cache;
                Outcome::UpdateSettings(self.settings)
            }
            Item::PredecodeBooks => {
                self.settings.predecode_books = !self.settings.predecode_books;
                Outcome::UpdateSettings(self.settings)
            }
            Item::SetClock => Outcome::Push(ActivityKind::SetClock),
            Item::FontSize
            | Item::ImageTones
            | Item::RefreshFrequency
            | Item::InactivityTimeout
            | Item::LightSleepDelay => self.adjust(Direction::Forward),
        }
    }
}

impl Activity for SettingsActivity {
    fn name(&self) -> &'static str {
        match self.page {
            Page::Main => "settings",
            Page::Developer => "developer",
        }
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Action(InputEvent::Press(Button::Right)) => {
                self.select(cycle(self.items(), self.selected, Direction::Forward))
            }
            Event::Action(InputEvent::Press(Button::Left)) => {
                self.select(cycle(self.items(), self.selected, Direction::Backward))
            }
            Event::Action(InputEvent::Press(Button::Up)) => self.adjust(Direction::Backward),
            Event::Action(InputEvent::Press(Button::Down)) => self.adjust(Direction::Forward),
            Event::Action(InputEvent::Press(Button::Confirm)) => self.activate(),
            Event::Action(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let content_w = ctx.dimensions.width - 2 * (METRICS.margin + SIDE_CONTROL_INSET) as u32;
        let items = self.items();
        if self.values.len() != items.len() {
            return Widget::Skip;
        }
        let show_open_hint = self.page == Page::Main && self.selected.applies_on_book_open();
        let speed_hint = self.selected.speed_hint();
        let extra = if self.page == Page::Developer {
            3
        } else {
            usize::from(show_open_hint) * 2 + usize::from(speed_hint.is_some())
        };
        let mut rows = Vec::new();
        if rows.try_reserve_exact(items.len() + extra).is_err() {
            return Widget::Skip;
        }
        if self.page == Page::Developer {
            rows.push(widgets::text(
                Cow::Borrowed("Warning: diagnostics only."),
                Font::Small,
                Align::Left,
            ));
            rows.push(widgets::text(
                Cow::Borrowed("Disable cache forces EPUB re-decoding."),
                Font::Small,
                Align::Left,
            ));
            rows.push(Widget::Spacer { height: 16 });
        }
        for (item, value) in items.iter().zip(&self.values) {
            rows.push(widgets::list_row_inset(
                Cow::Borrowed(item.label()),
                value,
                *item == self.selected,
                content_w,
                SIDE_CONTROL_INSET,
            ));
        }
        if show_open_hint {
            rows.push(Widget::Spacer { height: 16 });
            rows.push(widgets::text(
                Cow::Borrowed("Applies when a book opens."),
                Font::Small,
                Align::Left,
            ));
        }
        if let Some(hint) = speed_hint {
            rows.push(widgets::text(Cow::Borrowed(hint), Font::Small, Align::Left));
        }
        widgets::screen(
            match self.page {
                Page::Main => "Settings",
                Page::Developer => "Developer",
            },
            rows,
        )
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: match self.selected {
                Item::FrontButtons => Some("Remap"),
                Item::Developer => Some("Open"),
                Item::TextAntialias | Item::DisableCache | Item::PredecodeBooks => Some("Toggle"),
                Item::SetClock => Some("Set"),
                Item::FontSize
                | Item::ImageTones
                | Item::RefreshFrequency
                | Item::InactivityTimeout
                | Item::LightSleepDelay => Some("Change"),
            },
            left: Some("Up"),
            right: Some("Down"),
        }
    }

    fn side_buttons(&self) -> SideButtons {
        if self.selected.is_enum() {
            SideButtons {
                left: Some("-"),
                right: Some("+"),
            }
        } else {
            SideButtons::NONE
        }
    }
}
