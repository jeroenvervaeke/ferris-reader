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
use ferris_hal::DeviceModel;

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
                Element::Fill { x, y, w, h } => Element::Fill { x, y, w, h },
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
