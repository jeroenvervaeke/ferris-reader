//! Wall-clock setter: a boxed `HH : MM` + `AM/PM` time picker reached from
//! Settings on RTC-capable models, styled after a Material time picker's top
//! strip (the analog dial is a touch control, omitted on a button device).
//!
//! Pure 24-hour (`00..=23`), no AM/PM. Controls (the X3 has four front buttons
//! plus side Up/Down):
//! - **Side `-` / `+`** — step the highlighted field by one, wrapping (the `+`
//!   button steps up, `-` steps down; see `on_event` for the physical mapping).
//! - **Left / Right** — big step on the highlighted field: ∓12h on the hour,
//!   ∓30m on the minute (wrapping), so a target is a few presses away.
//! - **Confirm** — step Hour → Minute, then commit (the tab reads "Next" then
//!   "Set"). The app updates the indicator and hands the value to the shell to
//!   write to the RTC.
//! - **Back** — cancel.
//!
//! It seeds from the current time so a small correction is a nudge.

use alloc::borrow::Cow;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{Button, Clock, InputEvent};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::render::{Dimensions, Element, RenderCtx, RoundedCorners};
use crate::typography::{Align, Font, Weight};
use crate::ui::METRICS;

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
        let start = start.unwrap_or_else(|| Clock::new(12, 0).expect("12:00 is valid"));
        Self {
            hour: start.hour(),
            minute: start.minute(),
            field: Field::Hour,
        }
    }

    /// The drafted time. Always in range by construction.
    fn drafted(&self) -> Clock {
        Clock::new(self.hour, self.minute).expect("in-range draft")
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

    /// Big step on the highlighted field — ±12 hours or ±30 minutes, wrapping
    /// within the field so fewer presses reach a target (e.g. `04:00 - 12h =
    /// 16:00`, `00:50 + 30m = 00:20`). `forward` = `+`, else `-`.
    fn big_step(&mut self, forward: bool) -> Outcome {
        match self.field {
            Field::Hour => {
                let delta: i16 = if forward { 12 } else { -12 };
                self.hour = (self.hour as i16 + delta).rem_euclid(24) as u8;
            }
            Field::Minute => {
                let delta: i16 = if forward { 30 } else { -30 };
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
            Field::Minute => Outcome::SetClockAndPop(self.drafted()),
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
            Event::Input(InputEvent::Press(Button::Down)) => self.adjust(1),
            Event::Input(InputEvent::Press(Button::Up)) => self.adjust(-1),
            // Front Left/Right are the big-step buttons (±12h / ±30m).
            Event::Input(InputEvent::Press(Button::Left)) => self.big_step(false),
            Event::Input(InputEvent::Press(Button::Right)) => self.big_step(true),
            Event::Input(InputEvent::Press(Button::Confirm)) => self.confirm(),
            Event::Input(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        Widget::Absolute(self.strip(ctx.dimensions))
    }

    fn button_labels(&self) -> ButtonLabels {
        // The big-step labels track the field: ±12h on the hour, ±30m on the
        // minute.
        let (left, right) = match self.field {
            Field::Hour => ("-12h", "+12h"),
            Field::Minute => ("-30m", "+30m"),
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
}

impl SetClockActivity {
    /// Build the whole screen as absolutely-positioned elements: header, a
    /// screen-centered `HH : MM` (active field filled), and `-`/`+` step buttons
    /// at the left/right edges. AM/PM live in the button sheet, not here. There
    /// is no horizontal-layout widget, so it is composed directly like the chrome.
    fn strip(&self, dims: Dimensions) -> alloc::vec::Vec<Element<'static>> {
        const DIGIT_W: i32 = 108;
        const DIGIT_H: i32 = 84;
        const COLON_W: i32 = 28;
        const GAP: i32 = 14;

        let w = dims.width as i32;
        let margin = METRICS.margin;
        let top = METRICS.content_top as i32;
        let mut out = alloc::vec::Vec::new();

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

        // The `-`/`+` buttons hang one bottom-button height below the title rule
        // (plus a 2px nudge to line up with the physical side buttons); the time
        // sits centered between them, so the whole cluster shares this vertical
        // center (button top + half the button length).
        let button_gap = METRICS.sheet_height as i32; // = the bottom buttons' height
        let button_top = rule_y + button_gap + 4;
        let cy = button_top + SIDE_BTN_LEN / 2;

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

        // `-` / `+` hugging the side edges, their rounded caps facing inward —
        // the bottom-sheet tab rotated onto the sides. `-` on the left, `+` on
        // the right; `+` steps up, `-` steps down (see `on_event`).
        side_button(&mut out, w, cy, Side::Left, "-");
        side_button(&mut out, w, cy, Side::Right, "+");

        out
    }
}

/// Which edge a [`side_button`] hugs.
#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

/// Vertical length of the `-`/`+` side buttons (shared so the layout can center
/// the time on them). Sized to match the physical side buttons.
const SIDE_BTN_LEN: i32 = 152;

/// A vertical `-`/`+` step button flush against a side edge, its rounded cap
/// facing inward (the bottom-sheet tab rotated 90°). The flat outer side is
/// drawn one pixel past the screen edge so no line shows there, matching how the
/// sheet tabs rise from the bottom. `cy` is its vertical center.
fn side_button(
    out: &mut alloc::vec::Vec<Element<'static>>,
    screen_w: i32,
    cy: i32,
    side: Side,
    label: &str,
) {
    const DEPTH: i32 = 44; // how far it protrudes from the edge
    let y = cy - SIDE_BTN_LEN / 2;
    let (x, corners, symbol_cx) = match side {
        // Flush left: extend 1px off the left edge, round the right (inner) side.
        Side::Left => (-1, RoundedCorners::Right, DEPTH / 2),
        // Flush right: extend 1px off the right edge, round the left (inner) side.
        Side::Right => (screen_w - DEPTH, RoundedCorners::Left, screen_w - DEPTH / 2),
    };
    out.push(Element::TabOutline {
        x,
        y,
        w: (DEPTH + 1) as u32,
        h: SIDE_BTN_LEN as u32,
        radius: METRICS.corner_radius,
        corners,
    });
    out.push(text(
        Cow::Owned(label.into()),
        Font::Body,
        Weight::Bold,
        Align::Center,
        symbol_cx,
        cy,
        true,
    ));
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
        color: BinaryColor::On,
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
        align,
        x,
        y,
        color: if black {
            BinaryColor::On
        } else {
            BinaryColor::Off
        },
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
        let ctx = Ctx {
            model: ferris_hal::DeviceModel::X3,
            storage: &mut storage,
        };
        activity.on_event(ctx, Event::Input(InputEvent::Press(button)))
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
    fn left_right_big_step_the_minute_by_thirty_wrapping() {
        // On the minute field, Left/Right are -30m / +30m, wrapping in-field
        // (no carry into the hour).
        let mut activity = SetClockActivity::new(Clock::new(0, 50));
        press(&mut activity, Button::Confirm); // -> minute field
        press(&mut activity, Button::Right); // +30m : 00:50 -> 00:20
        assert_eq!((activity.hour, activity.minute), (0, 20));
        press(&mut activity, Button::Left); // -30m : 00:20 -> 00:50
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
