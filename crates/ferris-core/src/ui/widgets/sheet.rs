//! The button-sheet: rounded tabs at the physical front-button positions
//! showing what each button currently does.

use alloc::borrow::Cow;

use crate::render::Ink;
use ferris_hal::DeviceModel;

use crate::render::{Dimensions, Element, RoundedCorners};
use crate::typography::{Align, Font, Slant, Weight};
use crate::ui::METRICS;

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
    elements: &mut crate::layout::ElementSink<'a>,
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
            corners: RoundedCorners::Top,
        });
        if let Some(label) = label {
            elements.push(Element::Text {
                text: Cow::Borrowed(label),
                font: Font::Small,
                weight: Weight::Regular,
                slant: Slant::Regular,
                align: Align::Center,
                x: x + METRICS.sheet_tab_width as i32 / 2,
                y: top + METRICS.sheet_height as i32 / 2 - 4,
                color: Ink::Black,
            });
        }
    }
}

/// Sheet tab x positions in portrait, in physical front-button order
/// (Back, Confirm, Left, Right) — per-device tables.
fn sheet_tab_positions(model: DeviceModel) -> [i32; 4] {
    match model {
        DeviceModel::X3 => [65, 157, 291, 383],
        DeviceModel::X4 => [58, 146, 254, 342],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets::test_util::{texts, W};
    use alloc::string::String;
    use alloc::vec::Vec;

    #[test]
    fn sheet_places_a_full_tab_per_label_and_a_stub_where_none() {
        let mut elements = crate::layout::ElementSink::with_reserve(96).expect("test sink");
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
                .collect::<Vec<String>>(),
            ["Back", "Up", "Down"]
        );
    }
}
