//! The widget vocabulary: header, list row, notes/footers, button-sheet.
//! Every dimension comes from [`METRICS`](crate::ui::METRICS); look and
//! geometry follow the CrossPoint Lyra theme (`LyraTheme` in the reference
//! firmware).
//!
//! Widgets don't draw — they *append* [`Element`]s to a screen's layout, so
//! a screen is testable data ([`crate::render`]). Multi-row list labels are
//! borrowed (`Cow`) to stay zero-copy; single short lines (notes, footers)
//! are copied, which costs nothing worth a lifetime for.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::DeviceModel;

use crate::render::{Align, Dimensions, Element, Font};
use crate::ui::{text, METRICS};

/// Screen header: bold title with a bold rule under it.
pub fn header<'a>(elements: &mut Vec<Element<'a>>, title: &'a str, screen_w: u32) {
    elements.push(Element::Text {
        text: Cow::Borrowed(title),
        font: Font::Title,
        align: Align::Left,
        x: METRICS.margin,
        y: METRICS.header_title_y,
        color: BinaryColor::On,
    });
    elements.push(Element::Fill {
        x: METRICS.margin,
        y: METRICS.header_rule_y,
        w: screen_w - 2 * METRICS.margin as u32,
        h: METRICS.header_rule_weight,
    });
}

/// One list row at `index` (0-based from `METRICS.list_top`): label left in
/// the body font, value right in the small font, rounded dark highlight
/// when selected. A label too long for the space left by `value` is
/// truncated with `...` so the two never collide.
pub fn row<'a>(
    elements: &mut Vec<Element<'a>>,
    index: usize,
    label: Cow<'a, str>,
    value: &str,
    selected: bool,
    screen_w: u32,
) {
    let height = METRICS.row_height;
    let y = METRICS.list_top + index as i32 * height + height / 2;
    let ink = if selected {
        elements.push(Element::FillRounded {
            x: METRICS.margin - 8,
            y: y - height / 2 + 3,
            w: screen_w - 2 * (METRICS.margin as u32 - 8),
            h: height as u32 - 6,
            radius: METRICS.corner_radius,
        });
        BinaryColor::Off
    } else {
        BinaryColor::On
    };
    elements.push(Element::Text {
        text: fit_label(label, value, screen_w),
        font: Font::Body,
        align: Align::Left,
        x: METRICS.margin + 4,
        y,
        color: ink,
    });
    // An empty value draws nothing; skip it (and its allocation).
    if !value.is_empty() {
        elements.push(Element::Text {
            text: Cow::Owned(String::from(value)),
            font: Font::Small,
            align: Align::Right,
            x: screen_w as i32 - METRICS.margin - 4,
            y,
            color: ink,
        });
    }
}

/// A centered helper sentence (medium font) under `count` list rows.
pub fn note_below_rows<'a>(
    elements: &mut Vec<Element<'a>>,
    message: &str,
    count: usize,
    screen_w: u32,
) {
    let y = METRICS.list_top + count as i32 * METRICS.row_height + 32;
    elements.push(Element::Text {
        text: Cow::Owned(String::from(message)),
        font: Font::Medium,
        align: Align::Center,
        x: (screen_w / 2) as i32,
        y,
        color: BinaryColor::On,
    });
}

/// A file path as small print just above the button-sheet strip,
/// left-truncated with `...` so the deepest path segment stays visible
/// (CrossPoint's ellipsized path line in the file browser).
pub fn path_footer<'a>(elements: &mut Vec<Element<'a>>, path: &str, dims: Dimensions) {
    let Dimensions {
        width: w,
        height: h,
    } = dims;
    let font = text::small_font();
    let available = w as i32 - 2 * METRICS.margin;
    let mut line = String::from(path);
    if text::width(&font, path) as i32 > available {
        line = String::from("...");
        for (i, _) in path.char_indices().skip(1) {
            let mut out = String::from("...");
            out.push_str(&path[i..]);
            if text::width(&font, &out) as i32 <= available {
                line = out;
                break;
            }
        }
    }
    elements.push(Element::Text {
        text: Cow::Owned(line),
        font: Font::Small,
        align: Align::Center,
        x: (w / 2) as i32,
        y: h as i32 - METRICS.sheet_height as i32 - METRICS.footer_gap,
        color: BinaryColor::On,
    });
}

/// Centered small print just above the button-sheet strip.
pub fn footer_hint<'a>(elements: &mut Vec<Element<'a>>, message: &str, dims: Dimensions) {
    let Dimensions {
        width: w,
        height: h,
    } = dims;
    elements.push(Element::Text {
        text: Cow::Owned(String::from(message)),
        font: Font::Small,
        align: Align::Center,
        x: (w / 2) as i32,
        y: h as i32 - METRICS.sheet_height as i32 - METRICS.footer_gap,
        color: BinaryColor::On,
    });
}

/// The button-sheet: rounded tabs rising from the bottom edge showing what
/// each physical front button currently does. `labels` are per *physical
/// position* in hardware order; `None` = short stub tab, so the row of
/// four always shows which physical buttons exist.
///
/// Appended by `App` as chrome after the activity's own elements — activities
/// only declare logical labels (`Activity::button_labels`) and never place
/// tabs themselves, which is what keeps the sheet truthful under any remap.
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
                align: Align::Center,
                x: x + METRICS.sheet_tab_width as i32 / 2,
                y: top + METRICS.sheet_height as i32 / 2 - 4,
                color: BinaryColor::On,
            });
        }
    }
}

/// Truncate `label` with a trailing `...` so it never collides with the
/// right-aligned `value` on a `screen_w`-wide row. Returns the label
/// unchanged when it already fits (the common case), borrowing straight
/// through without allocating.
fn fit_label<'a>(label: Cow<'a, str>, value: &str, screen_w: u32) -> Cow<'a, str> {
    let font = text::body_font();
    let value_w = text::width(&text::small_font(), value) as i32;
    // Label runs from `margin + 4` to where the value begins, less a gap.
    let available = screen_w as i32 - 2 * METRICS.margin - 8 - value_w - 16;
    if text::width(&font, &label) as i32 <= available {
        return label;
    }
    let ellipsis_w = text::width(&font, "...") as i32;
    let mut out = String::new();
    for c in label.chars() {
        out.push(c);
        if text::width(&font, &out) as i32 + ellipsis_w > available {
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

    const W: u32 = 480;

    /// (text, ink) of every `Element::Text`, in order.
    fn texts<'a>(elements: &'a [Element<'a>]) -> Vec<(&'a str, BinaryColor)> {
        elements
            .iter()
            .filter_map(|c| match c {
                Element::Text { text, color, .. } => Some((text.as_ref(), *color)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn selected_row_draws_a_highlight_and_inverts_its_label() {
        let mut elements = Vec::new();
        row(&mut elements, 0, Cow::Borrowed("Item"), "", true, W);
        assert!(
            elements
                .iter()
                .any(|c| matches!(c, Element::FillRounded { .. })),
            "selected row draws a highlight bar"
        );
        assert_eq!(
            texts(&elements),
            [("Item", BinaryColor::Off)],
            "label draws inverted over the bar"
        );
    }

    #[test]
    fn unselected_row_has_no_highlight_and_normal_ink() {
        let mut elements = Vec::new();
        row(&mut elements, 0, Cow::Borrowed("Item"), "v", false, W);
        assert!(!elements
            .iter()
            .any(|c| matches!(c, Element::FillRounded { .. })));
        assert_eq!(
            texts(&elements),
            [("Item", BinaryColor::On), ("v", BinaryColor::On)],
            "label and value both in normal ink"
        );
    }

    #[test]
    fn overlong_row_label_is_truncated_with_an_ellipsis() {
        let long = "a very very very very very very very very long book title here";
        let mut elements = Vec::new();
        row(&mut elements, 0, Cow::Borrowed(long), "txt", false, W);
        let (label, _) = texts(&elements)[0];
        assert!(
            label.ends_with("..."),
            "expected an ellipsis, got {label:?}"
        );
        assert!(label.len() < long.len(), "truncated below the original");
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
