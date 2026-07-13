//! The widget vocabulary: the shared building blocks every screen composes —
//! screen frame, header, list row, notes/footers, and the button-sheet. Every
//! dimension comes from [`METRICS`](crate::ui::METRICS); look and geometry
//! follow the CrossPoint Lyra theme (`LyraTheme` in the reference firmware).
//!
//! These build [`Widget`]s (a screen is a tree of them, laid out by
//! [`crate::layout`]) rather than drawing — so a screen stays testable data. The
//! one exception is [`sheet`]: it is app-level chrome positioned at the physical
//! button locations (not flow content), so it still appends [`Element`]s
//! directly, and the app composes it over the laid-out body.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{BatteryReading, DeviceModel};

use crate::layout::{MainAlign, Widget};
use crate::render::{Dimensions, Element};
use crate::typography::{text_width, Align, Font, Weight};
use crate::ui::METRICS;

/// The standard list-screen frame: a left-aligned header (title + rule) over a
/// margin-inset column of `body` widgets. Screens that are a list under a header
/// (library, recents, settings, remap) build with this so none of them repeats
/// the margin/header geometry.
#[must_use]
pub fn screen<'a>(title: &'a str, body: Vec<Widget<'a>>) -> Widget<'a> {
    let mut children = vec![header(title)];
    children.extend(body);
    margin(Widget::Column {
        spacing: 0,
        main_align: MainAlign::Start,
        children,
    })
}

/// A centered splash: `children` stacked and centered both axes within the
/// content area (the boot screen, the About page).
#[must_use]
pub fn centered_screen<'a>(spacing: u32, children: Vec<Widget<'a>>) -> Widget<'a> {
    margin(Widget::Column {
        spacing,
        main_align: MainAlign::Center,
        children,
    })
}

/// Screen header: bold title over a bold rule, with a gap before the list.
#[must_use]
pub fn header(title: &str) -> Widget<'_> {
    Widget::Column {
        spacing: 6,
        main_align: MainAlign::Start,
        children: vec![
            text(Cow::Borrowed(title), Font::Title, Align::Left),
            Widget::Rule {
                weight: METRICS.header_rule_weight,
            },
            Widget::Spacer { height: 20 },
        ],
    }
}

/// One list row: a fixed-height stack of the selection highlight (when
/// `selected`) behind the label (left) and its value (right). The label is
/// truncated with `...` so it never collides with the value; an empty value
/// draws nothing. `content_w` is the width the row lays out into (the
/// margin-inset content area), used to size the truncation.
#[must_use]
pub fn list_row<'a>(
    label: Cow<'a, str>,
    value: &str,
    selected: bool,
    content_w: u32,
) -> Widget<'a> {
    let ink = if selected {
        BinaryColor::Off
    } else {
        BinaryColor::On
    };
    let mut children: Vec<Widget<'a>> = Vec::new();
    if selected {
        children.push(Widget::Highlight {
            radius: METRICS.corner_radius,
            inset_x: -8,
            inset_y: 3,
        });
    }
    children.push(Widget::Padding {
        left: 4,
        right: 0,
        top: 0,
        bottom: 0,
        child: Box::new(colored(
            fit_label(label, value, content_w),
            Font::Body,
            Align::Left,
            ink,
        )),
    });
    if !value.is_empty() {
        children.push(Widget::Padding {
            left: 0,
            right: 4,
            top: 0,
            bottom: 0,
            child: Box::new(colored(
                Cow::Owned(String::from(value)),
                Font::Small,
                Align::Right,
                ink,
            )),
        });
    }
    Widget::Stack {
        height: METRICS.row_height as u32,
        children,
    }
}

/// A centered helper sentence (medium font) — e.g. an empty-list message or a
/// wizard prompt. Placed wherever the caller stacks it.
#[must_use]
pub fn note(message: &str) -> Widget<'static> {
    text(
        Cow::Owned(String::from(message)),
        Font::Medium,
        Align::Center,
    )
}

/// Centered small print, for a hint line above the sheet.
#[must_use]
pub fn footer_hint(message: &str) -> Widget<'static> {
    text(
        Cow::Owned(String::from(message)),
        Font::Small,
        Align::Center,
    )
}

/// A file path as centered small print, left-truncated with `...` so the deepest
/// path segment stays visible (CrossPoint's ellipsized path line). `content_w`
/// is the width it lays out into.
#[must_use]
pub fn path_footer(path: &str, content_w: u32) -> Widget<'static> {
    let mut line = String::from(path);
    if text_width(Font::Small, Weight::Regular, path) > content_w {
        line = String::from("...");
        for (i, _) in path.char_indices().skip(1) {
            let mut out = String::from("...");
            out.push_str(&path[i..]);
            if text_width(Font::Small, Weight::Regular, &out) <= content_w {
                line = out;
                break;
            }
        }
    }
    text(Cow::Owned(line), Font::Small, Align::Center)
}

/// A single line of text in `font`/`align`, normal ink.
#[must_use]
pub fn text(content: Cow<'_, str>, font: Font, align: Align) -> Widget<'_> {
    colored(content, font, align, BinaryColor::On)
}

/// A single line of text in `font`/`align` with an explicit ink color.
#[must_use]
pub fn colored(content: Cow<'_, str>, font: Font, align: Align, color: BinaryColor) -> Widget<'_> {
    Widget::Text {
        text: content,
        font,
        weight: Weight::Regular,
        align,
        color,
    }
}

/// Wrap a widget in the standard side margins.
#[must_use]
pub fn margin(child: Widget<'_>) -> Widget<'_> {
    Widget::Padding {
        left: METRICS.margin,
        right: METRICS.margin,
        top: 0,
        bottom: 0,
        child: Box::new(child),
    }
}

/// The button-sheet: rounded tabs rising from the bottom edge showing what each
/// physical front button currently does. `labels` are per *physical position* in
/// hardware order; `None` = short stub tab, so the row of four always shows which
/// physical buttons exist.
///
/// Appended by `App` as chrome over the laid-out body — activities only declare
/// logical labels ([`crate::activity::Activity::button_labels`]) and never place
/// tabs themselves, which is what keeps the sheet truthful under any remap. It
/// emits [`Element`]s directly because tab x-positions are physical hardware
/// locations, not flow layout.
pub fn sheet<'a>(
    elements: &mut Vec<Element<'a>>,
    model: DeviceModel,
    labels: [Option<&'a str>; 4],
    dims: Dimensions,
) {
    let h = dims.height;
    for (x, label) in sheet_tab_positions(model).into_iter().zip(labels) {
        let height = if label.is_some() {
            METRICS.sheet_height
        } else {
            METRICS.sheet_stub_height
        };
        let top = h as i32 - height as i32;
        // Top corners rounded, bottom square: the tab visually rises out of
        // the screen edge. Drawn one pixel taller than the strip so its
        // bottom edge lands off-panel — no bottom line.
        elements.push(Element::TabOutline {
            x,
            y: top,
            w: METRICS.sheet_tab_width,
            h: height + 1,
            radius: METRICS.corner_radius,
        });
        if let Some(label) = label {
            elements.push(Element::Text {
                text: Cow::Borrowed(label),
                font: Font::Small,
                weight: Weight::Regular,
                align: Align::Center,
                x: x + METRICS.sheet_tab_width as i32 / 2,
                y: top + METRICS.sheet_height as i32 / 2 - 4,
                color: BinaryColor::On,
            });
        }
    }
}

/// The sleep badge: a full-width filled bar over the button-sheet strip with
/// a knocked-out crescent and "sleeping" label. Drawn *instead of* the sheet
/// while the device sleeps — the tabs' labels would lie (buttons do nothing
/// asleep), so the strip explains why instead. The panel then holds this
/// frame at zero power for the whole sleep. Twice the sheet's height so the
/// reminder reads at arm's length (it may cover the page's last lines; the
/// wake repaint restores them).
///
/// App chrome like [`sheet`]: absolute screen position, emits [`Element`]s
/// directly. Bottom corners land off-panel (the sheet tabs' taller-than-strip
/// trick), so only the top corners read as rounded.
pub fn sleep_badge(elements: &mut Vec<Element<'_>>, dims: Dimensions) {
    let badge_h = METRICS.sheet_height as i32 * 2;
    // Corner radius scaled with the doubled bar so it still reads as rounded.
    let radius = METRICS.corner_radius * 2;
    let top = dims.height as i32 - badge_h;
    elements.push(Element::FillRounded {
        x: 0,
        y: top,
        w: dims.width,
        h: badge_h as u32 + radius,
        radius,
    });
    // Crescent + label centered as one group (the moon sits left of the
    // text), on the bar's centerline. Both center on the text anchor (the
    // u8g2 vertical center) — measured against the rendered `Medium` face,
    // that anchor coincides with the visual center of "sleeping"'s x-height
    // body, so moon and word share one centerline with no fudge offset.
    const LABEL: &str = "sleeping";
    const GAP: i32 = 10;
    let text_w = text_width(Font::Medium, Weight::Regular, LABEL) as i32;
    let group_x = (dims.width as i32 - (MOON_D + GAP + text_w)) / 2;
    let center_y = top + badge_h / 2;
    crescent(elements, group_x, center_y - MOON_D / 2);
    elements.push(Element::Text {
        text: Cow::Borrowed(LABEL),
        font: Font::Medium,
        weight: Weight::Regular,
        align: Align::Center,
        x: group_x + MOON_D + GAP + text_w / 2,
        y: center_y,
        color: BinaryColor::Off,
    });
}

/// Diameter of the crescent's cell (and of its outer disc), sized against
/// the badge label's `Medium` face.
const MOON_D: i32 = 21;

/// A crescent moon knocked out white (`BinaryColor::Off`) of the sleep
/// badge's solid fill, at `(x, y)` (top-left of its [`MOON_D`]² cell). No
/// arc primitive and no U+23FE glyph in the u8g2 faces, so it is computed:
/// an outer disc minus the same disc shifted right — one white row-span per
/// scanline, giving a genuinely round crescent (open to the right, like ⏾)
/// instead of hand-drawn segments.
fn crescent(elements: &mut Vec<Element<'_>>, x: i32, y: i32) {
    let r = MOON_D / 2;
    /// How far right the subtracted disc is shifted — the crescent's
    /// thickness at its waist.
    const BITE_OFFSET: i32 = 7;
    for row in 0..MOON_D {
        let dy = row - r;
        // Half-width of a disc of radius `r` at this scanline.
        let half = isqrt(r * r - dy * dy);
        let left = x + r - half;
        // The outer edge, or the subtracted disc's left edge — whichever
        // bites first. Near the tips the outer edge wins, rounding them.
        let right = (x + r + half).min(x + r + BITE_OFFSET - half);
        if right > left {
            elements.push(Element::Fill {
                x: left,
                y: y + row,
                w: (right - left) as u32,
                h: 1,
                color: BinaryColor::Off,
            });
        }
    }
}

/// Integer square root by counting up — `v` never exceeds `(MOON_D/2)²`.
fn isqrt(v: i32) -> i32 {
    let mut root = 0;
    while (root + 1) * (root + 1) <= v {
        root += 1;
    }
    root
}

/// The battery indicator: a small battery glyph (outline + charge-proportional
/// fill + terminal nub) with the percent as small print to its left, pinned to
/// the top-right corner in the margin band above a screen's content.
///
/// App chrome like [`sheet`] — appended by `App` over the laid-out body at an
/// absolute screen position, so it emits [`Element`]s directly rather than
/// flowing through layout. Drawn only on screens that already carry chrome (the
/// boot splash has none).
pub fn battery_indicator(
    elements: &mut Vec<Element<'_>>,
    reading: BatteryReading,
    dims: Dimensions,
) {
    const BODY_W: u32 = 26;
    const BODY_H: u32 = 13;
    const NUB_W: u32 = 3;
    const NUB_H: u32 = 5;
    const TOP: i32 = 7;
    const INSET: i32 = 8;
    const PAD: u32 = 2;

    let pct = reading.percent.min(100);
    // Right edge of the whole glyph (nub included), then work leftward.
    let glyph_right = dims.width as i32 - INSET;
    let nub_x = glyph_right - NUB_W as i32;
    let body_x = nub_x - BODY_W as i32;

    let black = |elements: &mut Vec<Element<'_>>, x: i32, y: i32, w: u32, h: u32| {
        elements.push(Element::Fill {
            x,
            y,
            w,
            h,
            color: BinaryColor::On,
        });
    };
    // Terminal nub, vertically centered on the body.
    black(
        elements,
        nub_x,
        TOP + (BODY_H - NUB_H) as i32 / 2,
        NUB_W,
        NUB_H,
    );
    // Body outline as four 1px edges (no stroked-rect primitive exists).
    black(elements, body_x, TOP, BODY_W, 1);
    black(elements, body_x, TOP + BODY_H as i32 - 1, BODY_W, 1);
    black(elements, body_x, TOP, 1, BODY_H);
    black(elements, body_x + BODY_W as i32 - 1, TOP, 1, BODY_H);
    // Interior box, inset from the outline by PAD on every side.
    let inner_x = body_x + PAD as i32;
    let inner_y = TOP + PAD as i32;
    let inner_max = BODY_W - 2 * PAD;
    let inner_h = BODY_H - 2 * PAD;
    if reading.charging() {
        // Charging: fill the whole body black and knock a white lightning bolt
        // out of it (the classic charging look). The level is still legible in
        // the percent label.
        black(elements, inner_x, inner_y, inner_max, inner_h);
        charge_bolt(elements, inner_x, inner_y, inner_max, inner_h);
    } else {
        // Charge level: a fill inside the outline, width proportional to
        // percent. Rounds down, so only a full pack fills to the edge and 0% is
        // empty.
        let fill_w = inner_max * pct as u32 / 100;
        if fill_w > 0 {
            black(elements, inner_x, inner_y, fill_w, inner_h);
        }
    }
    // Percent as small print, right-aligned just left of the glyph. Nudged
    // down from the geometric center: the label is digits + `%` with no
    // descenders, so u8g2's ascent-to-descent Center anchor renders it high
    // relative to the battery box — this drops its optical center onto the
    // box center.
    const LABEL_BASELINE_NUDGE: i32 = 3;
    elements.push(Element::Text {
        text: Cow::Owned(alloc::format!("{pct}%")),
        font: Font::Small,
        weight: Weight::Regular,
        align: Align::Right,
        x: body_x - 6,
        y: TOP + BODY_H as i32 / 2 + LABEL_BASELINE_NUDGE,
        color: BinaryColor::On,
    });
}

/// A lightning bolt centered in `(box_x, box_y, box_w, box_h)`, knocked out in
/// white (`BinaryColor::Off`) over the battery's solid black fill — the charging
/// glyph. Drawn as a per-row stack of bars (there is no diagonal/line
/// primitive).
fn charge_bolt(elements: &mut Vec<Element<'_>>, box_x: i32, box_y: i32, box_w: u32, box_h: u32) {
    const BOLT_W: u32 = 7;
    const BOLT_H: u32 = 9;
    // Segments within a BOLT_W×BOLT_H cell: an upper stroke stepping down-left,
    // a crossbar, then a lower stroke — the horizontal jog is what reads as a
    // bolt rather than a plain diagonal.
    const SEGMENTS: [(i32, i32, u32, u32); 5] = [
        (4, 0, 3, 2), // top, right side
        (2, 2, 3, 2), // upper, stepping left
        (0, 4, 7, 1), // crossbar
        (3, 5, 3, 2), // lower, right of center
        (1, 7, 3, 2), // bottom, stepping left
    ];
    let ox = box_x + (box_w as i32 - BOLT_W as i32) / 2;
    let oy = box_y + (box_h as i32 - BOLT_H as i32) / 2;
    for (dx, dy, w, h) in SEGMENTS {
        elements.push(Element::Fill {
            x: ox + dx,
            y: oy + dy,
            w,
            h,
            color: BinaryColor::Off,
        });
    }
}

/// Truncate `label` with a trailing `...` so it never collides with the
/// right-aligned `value` on a `content_w`-wide row. Returns the label
/// unchanged when it already fits (the common case), borrowing straight through
/// without allocating.
fn fit_label<'a>(label: Cow<'a, str>, value: &str, content_w: u32) -> Cow<'a, str> {
    let value_w = text_width(Font::Small, Weight::Regular, value);
    // Label runs from the content edge to where the value begins, less a gap.
    let available = content_w.saturating_sub(value_w + 24);
    if text_width(Font::Body, Weight::Regular, &label) <= available {
        return label;
    }
    let ellipsis_w = text_width(Font::Body, Weight::Regular, "...");
    let mut out = String::new();
    for c in label.chars() {
        out.push(c);
        if text_width(Font::Body, Weight::Regular, &out) + ellipsis_w > available {
            out.pop();
            break;
        }
    }
    out.push_str("...");
    Cow::Owned(out)
}

/// Sheet tab x positions in portrait, in physical front-button order
/// (Back, Confirm, Left, Right) — Lyra's per-device tables.
fn sheet_tab_positions(model: DeviceModel) -> [i32; 4] {
    match model {
        DeviceModel::X3 => [65, 157, 291, 383],
        DeviceModel::X4 => [58, 146, 254, 342],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Rect;
    use alloc::string::ToString;

    const W: u32 = 480;
    const CONTENT_W: u32 = W - 2 * METRICS.margin as u32;

    /// Lay a widget out into the content area and collect its elements.
    fn lay(widget: &Widget<'_>) -> Vec<Element<'static>> {
        let mut out = Vec::new();
        widget.layout(Rect::new(METRICS.margin, 0, CONTENT_W, 200), &mut out);
        // The row tests only inspect kind/text/color, which are owned or
        // 'static here, so cloning to 'static is sound for assertions.
        out.into_iter()
            .map(|e| match e {
                Element::Text {
                    text,
                    font,
                    weight,
                    align,
                    x,
                    y,
                    color,
                } => Element::Text {
                    text: Cow::Owned(text.into_owned()),
                    font,
                    weight,
                    align,
                    x,
                    y,
                    color,
                },
                Element::Fill { x, y, w, h, color } => Element::Fill { x, y, w, h, color },
                Element::FillRounded { x, y, w, h, radius } => {
                    Element::FillRounded { x, y, w, h, radius }
                }
                Element::TabOutline { x, y, w, h, radius } => {
                    Element::TabOutline { x, y, w, h, radius }
                }
                Element::Image { x, y, w, h, id } => Element::Image { x, y, w, h, id },
            })
            .collect()
    }

    /// (text, ink) of every `Element::Text`, in order.
    fn texts(elements: &[Element<'_>]) -> Vec<(String, BinaryColor)> {
        elements
            .iter()
            .filter_map(|c| match c {
                Element::Text { text, color, .. } => Some((text.to_string(), *color)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn selected_row_draws_a_highlight_and_inverts_its_label() {
        let row = list_row(Cow::Borrowed("Item"), "", true, CONTENT_W);
        let elements = lay(&row);
        assert!(
            elements
                .iter()
                .any(|c| matches!(c, Element::FillRounded { .. })),
            "selected row draws a highlight bar"
        );
        assert_eq!(
            texts(&elements),
            [(String::from("Item"), BinaryColor::Off)],
            "label draws inverted over the bar"
        );
    }

    #[test]
    fn unselected_row_has_no_highlight_and_normal_ink() {
        let row = list_row(Cow::Borrowed("Item"), "v", false, CONTENT_W);
        let elements = lay(&row);
        assert!(!elements
            .iter()
            .any(|c| matches!(c, Element::FillRounded { .. })));
        assert_eq!(
            texts(&elements),
            [
                (String::from("Item"), BinaryColor::On),
                (String::from("v"), BinaryColor::On)
            ],
            "label and value both in normal ink"
        );
    }

    #[test]
    fn overlong_row_label_is_truncated_with_an_ellipsis() {
        let long = "a very very very very very very very very long book title here";
        let row = list_row(Cow::Borrowed(long), "txt", false, CONTENT_W);
        let elements = lay(&row);
        let (label, _) = &texts(&elements)[0];
        assert!(
            label.ends_with("..."),
            "expected an ellipsis, got {label:?}"
        );
        assert!(label.len() < long.len(), "truncated below the original");
    }

    #[test]
    fn empty_value_draws_only_the_label() {
        let row = list_row(Cow::Borrowed("Only"), "", false, CONTENT_W);
        assert_eq!(
            texts(&lay(&row)).len(),
            1,
            "no value text for an empty value"
        );
    }

    /// Height of the charge fill (`BODY_H - 2*PAD`), the signature that tells it
    /// apart from the 1px/full-height outline edges and the 5px nub.
    const FILL_H: u32 = 9;

    /// Width of the black interior bar (proportional level, or the full body
    /// when charging) — matched by its inner height and black ink.
    fn charge_fill_width(elements: &[Element<'_>]) -> Option<u32> {
        elements.iter().find_map(|e| match e {
            Element::Fill {
                w,
                h,
                color: BinaryColor::On,
                ..
            } if *h == FILL_H => Some(*w),
            _ => None,
        })
    }

    /// Count of white (knocked-out) fills — the charging bolt's segments.
    fn white_fill_count(elements: &[Element<'_>]) -> usize {
        elements
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Element::Fill {
                        color: BinaryColor::Off,
                        ..
                    }
                )
            })
            .count()
    }

    #[test]
    fn battery_indicator_fill_scales_with_percent() {
        let dims = Dimensions {
            width: W,
            height: 800,
        };
        let read = |percent| BatteryReading {
            percent,
            millivolts: 3900,
            milliamps: -100,
        };

        // inner width = BODY_W(26) - 2*PAD(2) = 22.
        let mut full = Vec::new();
        battery_indicator(&mut full, read(100), dims);
        assert_eq!(charge_fill_width(&full), Some(22), "100% fills the outline");

        let mut half = Vec::new();
        battery_indicator(&mut half, read(50), dims);
        assert_eq!(charge_fill_width(&half), Some(11), "50% fills half");

        let mut empty = Vec::new();
        battery_indicator(&mut empty, read(0), dims);
        assert_eq!(charge_fill_width(&empty), None, "0% draws no fill");

        // A discharging reading never knocks out white pixels.
        assert_eq!(white_fill_count(&half), 0, "no bolt while discharging");
    }

    #[test]
    fn battery_indicator_fills_black_with_a_white_bolt_when_charging() {
        let dims = Dimensions {
            width: W,
            height: 800,
        };
        let charging = BatteryReading {
            percent: 55,
            millivolts: 4000,
            milliamps: 320,
        };
        assert!(charging.charging(), "positive current past the deadband");
        let mut out = Vec::new();
        battery_indicator(&mut out, charging, dims);
        // Body fills solid black regardless of the 55% level...
        assert_eq!(
            charge_fill_width(&out),
            Some(22),
            "charging fills the whole body black"
        );
        // ...with a white lightning bolt knocked out of it.
        assert!(
            white_fill_count(&out) > 0,
            "charging knocks out a white bolt"
        );
    }

    #[test]
    fn battery_indicator_labels_the_percent_and_clamps_over_100() {
        let dims = Dimensions {
            width: W,
            height: 800,
        };
        let mut out = Vec::new();
        // A garbage over-100 reading is clamped, not rendered raw. Discharging
        // (negative current) so the proportional fill — not the charge bolt —
        // is what gets clamped.
        battery_indicator(
            &mut out,
            BatteryReading {
                percent: 200,
                millivolts: 4200,
                milliamps: -100,
            },
            dims,
        );
        assert_eq!(
            texts(&out).into_iter().map(|(t, _)| t).collect::<Vec<_>>(),
            ["100%"],
            "percent is clamped to 100 for both the label and the fill"
        );
        assert_eq!(charge_fill_width(&out), Some(22), "clamped fill is full");
    }

    #[test]
    fn sheet_places_a_full_tab_per_label_and_a_stub_where_none() {
        let mut elements = Vec::new();
        sheet(
            &mut elements,
            DeviceModel::X4,
            [Some("Back"), None, Some("Up"), Some("Down")],
            Dimensions {
                width: W,
                height: 800,
            },
        );
        let tab_heights: Vec<u32> = elements
            .iter()
            .filter_map(|c| match c {
                Element::TabOutline { h, .. } => Some(*h),
                _ => None,
            })
            .collect();
        // One tab per physical position; the unlabeled slot is the short stub.
        let full = METRICS.sheet_height + 1;
        let stub = METRICS.sheet_stub_height + 1;
        assert_eq!(tab_heights, [full, stub, full, full]);
        // A label per non-empty position, in hardware order.
        assert_eq!(
            texts(&elements)
                .into_iter()
                .map(|(t, _)| t)
                .collect::<Vec<_>>(),
            ["Back", "Up", "Down"]
        );
    }
}
