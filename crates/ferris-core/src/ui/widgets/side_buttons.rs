//! The side-button tabs: `-`/`+` (or any-label) affordances flush against the
//! screen edge, level with the physical side buttons.
//!
//! App chrome like the [`sheet`](super::sheet): a screen declares labels via
//! [`Activity::side_buttons`](crate::activity::Activity::side_buttons) and the
//! app places the tabs here. Geometry comes from [`METRICS`], tuned on hardware
//! to line up with the physical buttons, so every screen's side buttons land in
//! the same spot.

use alloc::borrow::Cow;

use crate::render::Ink;

use crate::activity::SideButtons;
use crate::render::{Dimensions, Element, RoundedCorners};
use crate::typography::{text_width, Align, Font, Slant, Weight};
use crate::ui::METRICS;
use ferris_hal::DeviceModel;

// X4 right-side rocker calibration in portrait panel coordinates. Keep these
// explicit: the physical button molding, not panel geometry, determines them.
const X4_SIDE_TOP: i32 = 340;
const X4_SIDE_LEN: u32 = 80;
const X4_SIDE_GAP: i32 = 8;

/// Draw the side-button tabs a screen declared (each side independently
/// optional). A vertical tab hugs its edge with the rounded cap facing inward
/// (the sheet tab rotated 90°); its flat outer side is drawn one pixel past the
/// screen edge so no line shows there, matching how the sheet tabs rise from the
/// bottom.
pub fn side_buttons<'a>(
    elements: &mut crate::layout::ElementSink<'a>,
    model: DeviceModel,
    labels: SideButtons,
    dims: Dimensions,
) {
    let screen_w = dims.width as i32;
    match model {
        DeviceModel::X3 => {
            if let Some(label) = labels.left {
                tab(
                    elements,
                    screen_w,
                    Edge::Left,
                    METRICS.side_button_top as i32,
                    METRICS.side_button_len,
                    label,
                );
            }
            if let Some(label) = labels.right {
                tab(
                    elements,
                    screen_w,
                    Edge::Right,
                    METRICS.side_button_top as i32,
                    METRICS.side_button_len,
                    label,
                );
            }
        }
        DeviceModel::X4 => {
            if let Some(label) = labels.left {
                tab(
                    elements,
                    screen_w,
                    Edge::Right,
                    X4_SIDE_TOP,
                    X4_SIDE_LEN,
                    label,
                );
            }
            if let Some(label) = labels.right {
                tab(
                    elements,
                    screen_w,
                    Edge::Right,
                    X4_SIDE_TOP + X4_SIDE_LEN as i32 + X4_SIDE_GAP,
                    X4_SIDE_LEN,
                    label,
                );
            }
        }
    }
}

/// The vertical center of the side-button tabs — where a screen may center
/// content to line up with them (the clock setter centers its time here).
#[must_use]
pub fn side_button_center_y(model: DeviceModel) -> i32 {
    match model {
        DeviceModel::X3 => METRICS.side_button_top as i32 + METRICS.side_button_len as i32 / 2,
        DeviceModel::X4 => X4_SIDE_TOP + X4_SIDE_LEN as i32 + X4_SIDE_GAP / 2,
    }
}

enum Edge {
    Left,
    Right,
}

fn tab<'a>(
    elements: &mut crate::layout::ElementSink<'a>,
    screen_w: i32,
    edge: Edge,
    y: i32,
    height: u32,
    label: &'a str,
) {
    let word = label.len() > 1;
    let font = if word { Font::Small } else { Font::Body };
    let weight = if word { Weight::Regular } else { Weight::Bold };
    let depth = METRICS
        .side_button_depth
        .max(text_width(font, weight, label).saturating_add(8)) as i32;
    let (x, corners, symbol_cx) = match edge {
        // Flush left: extend 1px off the left edge, round the right (inner) side.
        Edge::Left => (-1, RoundedCorners::Right, depth / 2),
        // Flush right: extend 1px off the right edge, round the left (inner) side.
        Edge::Right => (screen_w - depth, RoundedCorners::Left, screen_w - depth / 2),
    };
    elements.push(Element::TabOutline {
        x,
        y,
        w: (depth + 1) as u32,
        h: height,
        radius: METRICS.corner_radius,
        corners,
    });
    elements.push(Element::Text {
        text: Cow::Borrowed(label),
        font,
        weight,
        slant: Slant::Regular,
        align: Align::Center,
        x: symbol_cx,
        y: y + height as i32 / 2,
        color: Ink::Black,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets::test_util::W;
    use alloc::vec::Vec;

    fn dims() -> Dimensions {
        Dimensions {
            width: W,
            height: 800,
        }
    }

    #[test]
    fn draws_only_the_sides_that_are_labelled() {
        let mut only_left = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        side_buttons(
            &mut only_left,
            DeviceModel::X3,
            SideButtons {
                left: Some("-"),
                right: None,
            },
            dims(),
        );
        let tabs = only_left
            .iter()
            .filter(|e| matches!(e, Element::TabOutline { .. }))
            .count();
        assert_eq!(tabs, 1, "one labelled side, one tab");

        let mut none = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        side_buttons(&mut none, DeviceModel::X3, SideButtons::NONE, dims());
        assert!(none.is_empty(), "no labels, nothing drawn");
    }

    #[test]
    fn left_rounds_inward_right_and_right_rounds_inward_left() {
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        side_buttons(
            &mut out,
            DeviceModel::X3,
            SideButtons {
                left: Some("-"),
                right: Some("+"),
            },
            dims(),
        );
        let corners: Vec<RoundedCorners> = out
            .iter()
            .filter_map(|e| match e {
                Element::TabOutline { corners, .. } => Some(*corners),
                _ => None,
            })
            .collect();
        // Left tab's cap faces right (inward); right tab's faces left.
        assert_eq!(corners, [RoundedCorners::Right, RoundedCorners::Left]);
    }

    #[test]
    fn x4_stacks_both_actions_on_the_right_rocker() {
        const X4_W: u32 = 480;
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        side_buttons(
            &mut out,
            DeviceModel::X4,
            SideButtons {
                left: Some("-"),
                right: Some("+"),
            },
            Dimensions {
                width: X4_W,
                height: 800,
            },
        );
        let tabs: Vec<(i32, i32, u32, RoundedCorners)> = out
            .iter()
            .filter_map(|e| match e {
                Element::TabOutline {
                    x, y, h, corners, ..
                } => Some((*x, *y, *h, *corners)),
                _ => None,
            })
            .collect();

        assert_eq!(
            tabs,
            [
                (
                    X4_W as i32 - METRICS.side_button_depth as i32,
                    340,
                    80,
                    RoundedCorners::Left
                ),
                (
                    X4_W as i32 - METRICS.side_button_depth as i32,
                    428,
                    80,
                    RoundedCorners::Left
                ),
            ]
        );
        assert_eq!(side_button_center_y(DeviceModel::X4), 424);
    }

    #[test]
    fn word_labels_use_the_small_face_and_fit_the_tabs() {
        for width in [480, 528, 792, 800] {
            let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
            side_buttons(
                &mut out,
                DeviceModel::X3,
                SideButtons {
                    left: Some("Reset"),
                    right: Some("Cancel"),
                },
                Dimensions { width, height: 800 },
            );
            for element in out.iter() {
                if let Element::Text {
                    text,
                    font,
                    weight,
                    x,
                    ..
                } = element
                {
                    assert_eq!(*font, Font::Small);
                    let half = text_width(*font, *weight, text) as i32 / 2;
                    assert!(*x - half >= 0 && *x + half < width as i32);
                }
            }
        }
    }
}
