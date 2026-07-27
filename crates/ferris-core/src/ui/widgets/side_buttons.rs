//! The side-button tabs: `-`/`+` (or any-label) affordances flush against the
//! left and right screen edges, level with the physical side buttons.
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

/// Draw the side-button tabs a screen declared (each side independently
/// optional). A vertical tab hugs its edge with the rounded cap facing inward
/// (the sheet tab rotated 90°); its flat outer side is drawn one pixel past the
/// screen edge so no line shows there, matching how the sheet tabs rise from the
/// bottom.
pub fn side_buttons<'a>(
    elements: &mut crate::layout::ElementSink<'a>,
    labels: SideButtons,
    dims: Dimensions,
) {
    let screen_w = dims.width as i32;
    if let Some(label) = labels.left {
        tab(elements, screen_w, Edge::Left, label);
    }
    if let Some(label) = labels.right {
        tab(elements, screen_w, Edge::Right, label);
    }
}

/// The vertical center of the side-button tabs — where a screen may center
/// content to line up with them (the clock setter centers its time here).
#[must_use]
pub fn side_button_center_y() -> i32 {
    METRICS.side_button_top as i32 + METRICS.side_button_len as i32 / 2
}

enum Edge {
    Left,
    Right,
}

fn tab<'a>(
    elements: &mut crate::layout::ElementSink<'a>,
    screen_w: i32,
    edge: Edge,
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
        y: METRICS.side_button_top as i32,
        w: (depth + 1) as u32,
        h: METRICS.side_button_len,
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
        y: side_button_center_y(),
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
        side_buttons(&mut none, SideButtons::NONE, dims());
        assert!(none.is_empty(), "no labels, nothing drawn");
    }

    #[test]
    fn left_rounds_inward_right_and_right_rounds_inward_left() {
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        side_buttons(
            &mut out,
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
    fn word_labels_use_the_small_face_and_fit_the_tabs() {
        for width in [480, 528, 792, 800] {
            let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
            side_buttons(
                &mut out,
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
