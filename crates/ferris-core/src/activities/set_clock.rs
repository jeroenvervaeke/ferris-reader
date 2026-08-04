//! Wall-clock setter: a boxed `HH : MM` + `AM/PM` time picker reached from
//! Settings on RTC-capable models, styled after a Material time picker's top
//! strip (the analog dial is a touch control, omitted on a button device).
//!
//! Pure 24-hour (`00..=23`), no AM/PM. Controls (the X3 has four front buttons
//! plus side Up/Down):
//! - **Side `-` / `+`** — step the highlighted field by one, wrapping (the `+`
//!   button steps up, `-` steps down; see `on_event` for the physical mapping).
//! - **Left / Right** — big step on the highlighted field: ∓12h on the hour,
//!   ∓10m on the minute (wrapping), so a target is a few presses away.
//! - **Confirm** — step Hour → Minute, then commit (the tab reads "Next" then
//!   "Set"). The app updates the indicator and hands the value to the shell to
//!   write to the RTC.
//! - **Back** — cancel.
//!
//! It seeds from the current time so a small correction is a nudge.

use alloc::borrow::Cow;

use crate::render::Ink;
use ferris_hal::{Button, Clock, InputEvent};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest, SideButtons};
use crate::layout::Widget;
use crate::render::{Dimensions, Element, RenderCtx, RoundedCorners};
use crate::typography::{Align, Font, Slant, Weight};
use crate::ui::{widgets, METRICS};
use crate::Direction;

/// Which field the Up/Down buttons currently adjust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Hour,
    Minute,
}

pub struct SetClockActivity {
    /// Hour of day, `0..=23`, shown directly (24-hour). AM/PM is derived from
    /// it, not stored — `12:00` is noon (PM), `00:00` is midnight (AM).
    hour: u8,
    minute: u8,
    field: Field,
}

impl SetClockActivity {
    /// Seed from the current time if the RTC has reported one, else a neutral
    /// midday default.
    pub fn new(start: Option<Clock>) -> Self {
        // Neutral midday default when the RTC hasn't reported — as bare h/m so no
        // fallible `Clock` construction is needed.
        let (hour, minute) = start.map_or((12, 0), |c| (c.hour(), c.minute()));
        Self {
            hour,
            minute,
            field: Field::Hour,
        }
    }

    /// The drafted time. `None` only if `hour`/`minute` ever left their range
    /// (they can't — the field steppers wrap within it), so the caller treats it
    /// as "nothing to commit" rather than panicking.
    fn drafted(&self) -> Option<Clock> {
        Clock::new(self.hour, self.minute)
    }

    /// Step the highlighted field by `delta` (±1), wrapping within its range
    /// (hour `00`↔`23`, minute `00`↔`59`).
    fn adjust(&mut self, delta: i16) -> Outcome {
        match self.field {
            Field::Hour => self.hour = (self.hour as i16 + delta).rem_euclid(24) as u8,
            Field::Minute => self.minute = (self.minute as i16 + delta).rem_euclid(60) as u8,
        }
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Big step on the highlighted field — ±12 hours or ±10 minutes, wrapping
    /// within the field so fewer presses reach a target (e.g. `04:00 - 12h =
    /// 16:00`, `00:50 + 10m = 00:00`).
    fn big_step(&mut self, direction: Direction) -> Outcome {
        match self.field {
            Field::Hour => {
                let delta: i16 = match direction {
                    Direction::Forward => 12,
                    Direction::Backward => -12,
                };
                self.hour = (self.hour as i16 + delta).rem_euclid(24) as u8;
            }
            Field::Minute => {
                let delta: i16 = match direction {
                    Direction::Forward => 10,
                    Direction::Backward => -10,
                };
                self.minute = (self.minute as i16 + delta).rem_euclid(60) as u8;
            }
        }
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Confirm: on the hour, advance to the minute; on the minute, commit.
    fn confirm(&mut self) -> Outcome {
        match self.field {
            Field::Hour => {
                self.field = Field::Minute;
                Outcome::Stay(RenderRequest::Fast)
            }
            Field::Minute => match self.drafted() {
                Some(clock) => Outcome::SetClockAndPop(clock),
                None => Outcome::Stay(RenderRequest::None),
            },
        }
    }
}

impl Activity for SetClockActivity {
    fn name(&self) -> &'static str {
        "set-clock"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            // The physical side buttons are laid out with the up-stepping one
            // (`+`) on the right, so it reports `Down`; map so `+` steps up and
            // `-` (which reports `Up`) steps down.
            Event::PhysicalInput(InputEvent::Press(Button::Down)) => self.adjust(1),
            Event::PhysicalInput(InputEvent::Press(Button::Up)) => self.adjust(-1),
            // Front Left/Right are the big-step buttons (±12h / ±10m).
            Event::Action(InputEvent::Press(Button::Left)) => self.big_step(Direction::Backward),
            Event::Action(InputEvent::Press(Button::Right)) => self.big_step(Direction::Forward),
            Event::Action(InputEvent::Press(Button::Confirm)) => self.confirm(),
            Event::Action(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        self.strip(ctx.model, ctx.dimensions)
            .map(Widget::Absolute)
            .unwrap_or(Widget::Skip)
    }

    fn button_labels(&self) -> ButtonLabels {
        // The big-step labels track the field: ±12h on the hour, ±10m on the
        // minute.
        let (left, right) = match self.field {
            Field::Hour => ("-12h", "+12h"),
            Field::Minute => ("-10m", "+10m"),
        };
        ButtonLabels {
            back: Some("Cancel"),
            // Confirm steps to the minute, then commits.
            confirm: Some(match self.field {
                Field::Hour => "Next",
                Field::Minute => "Set",
            }),
            left: Some(left),
            right: Some(right),
        }
    }

    /// The `-`/`+` step buttons on the screen edges (drawn by the app). `-` on
    /// the left, `+` on the right.
    fn side_buttons(&self) -> SideButtons {
        SideButtons {
            left: Some("-"),
            right: Some("+"),
        }
    }
}

impl SetClockActivity {
    /// Build the whole screen as absolutely-positioned elements: header, a
    /// screen-centered `HH : MM` (active field filled), and `-`/`+` step buttons
    /// at the left/right edges. AM/PM live in the button sheet, not here. There
    /// is no horizontal-layout widget, so it is composed directly like the chrome.
    fn strip(
        &self,
        model: ferris_hal::DeviceModel,
        dims: Dimensions,
    ) -> Option<alloc::vec::Vec<Element<'static>>> {
        const DIGIT_W: i32 = 108;
        const DIGIT_H: i32 = 84;
        const COLON_W: i32 = 28;
        const GAP: i32 = 14;

        let w = dims.width as i32;
        let margin = METRICS.margin;
        let top = METRICS.content_top as i32;
        let mut out = alloc::vec::Vec::new();
        out.try_reserve_exact(7).ok()?;

        // Header: title over a rule, matching the standard screen header look.
        let rule_y = top + 40;
        out.push(text(
            Cow::Borrowed("Set Clock"),
            Font::Title,
            Weight::Bold,
            Align::Left,
            margin,
            top + 18,
            true,
        ));
        out.push(fill(
            margin,
            rule_y,
            (w - 2 * margin) as u32,
            METRICS.header_rule_weight,
        ));

        // Center the time on the app-drawn side buttons (declared via
        // `side_buttons`), so the digits sit between the `-`/`+` tabs.
        let cy = widgets::side_button_center_y(model);

        // HH : MM centered horizontally; the active field is filled.
        let group_w = DIGIT_W + GAP + COLON_W + GAP + DIGIT_W;
        let gx = (w - group_w) / 2;
        let by = cy - DIGIT_H / 2;
        boxed(
            &mut out,
            gx,
            by,
            DIGIT_W,
            DIGIT_H,
            &two_digits(self.hour),
            self.field == Field::Hour,
            Font::Title,
        );
        out.push(text(
            Cow::Borrowed(":"),
            Font::Title,
            Weight::Bold,
            Align::Center,
            gx + DIGIT_W + GAP + COLON_W / 2,
            cy,
            true,
        ));
        boxed(
            &mut out,
            gx + DIGIT_W + GAP + COLON_W + GAP,
            by,
            DIGIT_W,
            DIGIT_H,
            &two_digits(self.minute),
            self.field == Field::Minute,
            Font::Title,
        );

        Some(out)
    }
}

/// One boxed value: filled black with white text when `active`, else a thin
/// outline with black text. Text is vertically centered (u8g2 anchors on `y`).
#[allow(clippy::too_many_arguments)]
fn boxed(
    out: &mut alloc::vec::Vec<Element<'static>>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    active: bool,
    font: Font,
) {
    const RADIUS: u32 = 10;
    let (w, h) = (w as u32, h as u32);
    if active {
        out.push(Element::FillRounded {
            x,
            y,
            w,
            h,
            radius: RADIUS,
        });
    } else {
        // Same rounded shape as the filled box, just outlined — so both digit
        // boxes read as equally rounded.
        out.push(Element::TabOutline {
            x,
            y,
            w,
            h,
            radius: RADIUS,
            corners: RoundedCorners::All,
        });
    }
    out.push(text(
        Cow::Owned(label.into()),
        font,
        Weight::Bold,
        Align::Center,
        x + w as i32 / 2,
        y + h as i32 / 2,
        !active,
    ));
}

fn fill(x: i32, y: i32, w: u32, h: u32) -> Element<'static> {
    Element::Fill {
        x,
        y,
        w,
        h,
        color: Ink::Black,
    }
}

#[allow(clippy::too_many_arguments)]
fn text(
    text: Cow<'static, str>,
    font: Font,
    weight: Weight,
    align: Align,
    x: i32,
    y: i32,
    black: bool,
) -> Element<'static> {
    Element::Text {
        text,
        font,
        weight,
        // The clock setter's digits are UI chrome — always upright.
        slant: Slant::Regular,
        align,
        x,
        y,
        color: if black { Ink::Black } else { Ink::White },
    }
}

fn two_digits(value: u8) -> heapless::String<2> {
    let mut s = heapless::String::new();
    let _ = core::write!(s, "{value:02}");
    s
}

use core::fmt::Write as _;

#[cfg(test)]
mod tests {
    use super::*;

    fn press(activity: &mut SetClockActivity, button: Button) -> Outcome {
        let mut storage = crate::test_support::MemStorage::default();
        let env = crate::book::SyncEnv::new(crate::test_support::MemStorage::default());
        let mut pool = crate::book::InflatePool::new();
        let ctx = Ctx {
            model: ferris_hal::DeviceModel::X3,
            storage: &mut storage,
            pool: &mut pool,
            env: &env,
        };
        let event = match button {
            Button::Up | Button::Down => Event::PhysicalInput(InputEvent::Press(button)),
            _ => Event::Action(InputEvent::Press(button)),
        };
        activity.on_event(ctx, event)
    }

    #[test]
    fn seeds_from_the_current_time() {
        let activity = SetClockActivity::new(Clock::new(14, 37));
        assert_eq!((activity.hour, activity.minute), (14, 37));
    }

    #[test]
    fn seeds_to_noon_without_a_current_time() {
        let activity = SetClockActivity::new(None);
        assert_eq!((activity.hour, activity.minute), (12, 0));
    }

    #[test]
    fn plus_steps_up_and_minus_steps_down_over_24_hours_and_wrap() {
        // `+` (the physical Down button) steps up; `-` (Up) steps down.
        let mut activity = SetClockActivity::new(Clock::new(23, 0));
        press(&mut activity, Button::Down); // + : 23 -> 00 (wrap to midnight)
        assert_eq!(activity.hour, 0);
        press(&mut activity, Button::Up); // - : 00 -> 23 (wrap back)
        assert_eq!(activity.hour, 23);
        // Minute field wraps 59 -> 0 on `+`.
        let mut m = SetClockActivity::new(Clock::new(9, 59));
        press(&mut m, Button::Confirm); // to minute
        press(&mut m, Button::Down); // +
        assert_eq!(m.minute, 0);
    }

    #[test]
    fn left_right_big_step_the_hour_by_twelve_wrapping() {
        // Right = +12h, Left = -12h, on the hour field (selected first).
        let mut activity = SetClockActivity::new(Clock::new(4, 0));
        press(&mut activity, Button::Left); // -12h : 04 -> 16
        assert_eq!(activity.hour, 16);
        let mut b = SetClockActivity::new(Clock::new(17, 0));
        press(&mut b, Button::Right); // +12h : 17 -> 05 (wraps)
        assert_eq!(b.hour, 5);
        assert_eq!(b.minute, 0, "the minute is untouched");
    }

    #[test]
    fn left_right_big_step_the_minute_by_ten_wrapping() {
        // On the minute field, Left/Right are -10m / +10m, wrapping in-field
        // (no carry into the hour) in both directions.
        let mut activity = SetClockActivity::new(Clock::new(0, 50));
        press(&mut activity, Button::Confirm); // -> minute field
        press(&mut activity, Button::Right); // +10m : 00:50 -> 00:00
        assert_eq!((activity.hour, activity.minute), (0, 0));
        press(&mut activity, Button::Left); // -10m : 00:00 -> 00:50
        assert_eq!((activity.hour, activity.minute), (0, 50));
    }

    #[test]
    fn confirm_steps_hour_to_minute_then_commits() {
        let mut activity = SetClockActivity::new(Clock::new(8, 15));
        // First Confirm advances to the minute field, does not commit.
        assert_eq!(
            press(&mut activity, Button::Confirm),
            Outcome::Stay(RenderRequest::Fast)
        );
        assert_eq!(activity.field, Field::Minute);
        // Second Confirm commits.
        assert_eq!(
            press(&mut activity, Button::Confirm),
            Outcome::SetClockAndPop(Clock::new(8, 15).unwrap())
        );
    }

    #[test]
    fn back_cancels_without_committing() {
        let mut activity = SetClockActivity::new(Clock::new(8, 15));
        assert_eq!(press(&mut activity, Button::Back), Outcome::Pop);
    }
}
