//! Ferris logo treatments shared by Home and the powered-off screen.

use alloc::borrow::Cow;

use crate::doc::ImageId;
use crate::framebuffer::Rotation;
use crate::layout::{ElementSink, Widget};
use crate::render::{Dimensions, Element, ImageData, Ink, StaticBwImage};
use crate::typography::{text_width, Align, Font, Slant, Weight};
use ferris_hal::DeviceModel;

const HOME_LOGO: StaticBwImage =
    StaticBwImage::new(176, 134, include_bytes!("../../../assets/logo-home.2bpp"));

#[must_use]
pub fn home_logo() -> Widget<'static> {
    Widget::Image {
        id: ImageId::NONE,
        w: u32::from(HOME_LOGO.width()),
        h: u32::from(HOME_LOGO.height()),
        align: Align::Center,
        data: ImageData::Static(HOME_LOGO),
    }
}

/// Powered-off treatment: black paper with the normal Ferris mark outlined in
/// white, the product name, and a cue pointing toward the physical Power key.
pub fn power_off_screen(
    elements: &mut ElementSink<'_>,
    model: DeviceModel,
    rotation: Rotation,
    dims: Dimensions,
) {
    const LABEL: &str = "Ferris reader";
    const GAP: u32 = 24;
    let text_h = Font::Title.line_advance();
    let group_h = u32::from(HOME_LOGO.height()) + GAP + text_h;
    let top = dims.height.saturating_sub(group_h) / 2;

    elements.push(Element::Fill {
        x: 0,
        y: 0,
        w: dims.width,
        h: dims.height,
        color: Ink::Black,
    });
    elements.push(Element::Image {
        x: dims.width.saturating_sub(u32::from(HOME_LOGO.width())) as i32 / 2,
        y: top as i32,
        w: u32::from(HOME_LOGO.width()),
        h: u32::from(HOME_LOGO.height()),
        id: ImageId::NONE,
        data: ImageData::Static(HOME_LOGO.outlined_on_dark()),
    });
    elements.push(Element::Text {
        text: Cow::Borrowed(LABEL),
        font: Font::Title,
        weight: Weight::Regular,
        slant: Slant::Regular,
        align: Align::Center,
        x: dims.width as i32 / 2,
        y: (top + u32::from(HOME_LOGO.height()) + GAP + text_h / 2) as i32,
        color: Ink::White,
    });
    power_hint(elements, model, rotation, dims);
}

#[derive(Clone, Copy)]
enum Edge {
    Top,
    Right,
    Bottom,
    Left,
}

/// Point at the model's real Power key. Offsets are logical screen pixels
/// measured from the emulator's hardware shell and rotate with the device.
fn power_hint(
    elements: &mut ElementSink<'_>,
    model: DeviceModel,
    rotation: Rotation,
    dims: Dimensions,
) {
    let (edge, offset, inset) = match (model, rotation) {
        (DeviceModel::X3, Rotation::Portrait) => {
            let nudge = text_width(Font::Medium, Weight::Regular, "on");
            (Edge::Top, dims.width - 49 - nudge, nudge)
        }
        (DeviceModel::X3, Rotation::PortraitInverted) => (Edge::Bottom, 48, 0),
        (DeviceModel::X3, Rotation::LandscapeCcw) => (Edge::Left, 48, 0),
        (DeviceModel::X3, Rotation::LandscapeCw) => (Edge::Right, dims.height - 49, 0),
        (DeviceModel::X4, Rotation::Portrait) => (Edge::Right, 146, 0),
        (DeviceModel::X4, Rotation::PortraitInverted) => (Edge::Left, dims.height - 147, 0),
        (DeviceModel::X4, Rotation::LandscapeCcw) => (Edge::Top, 146, 0),
        (DeviceModel::X4, Rotation::LandscapeCw) => (Edge::Bottom, dims.width - 147, 0),
    };
    let (x, y, align) = match edge {
        Edge::Top => (offset as i32, 34 + inset as i32, Align::Center),
        Edge::Right => (dims.width as i32 - 28, offset as i32, Align::Right),
        Edge::Bottom => (offset as i32, dims.height as i32 - 34, Align::Center),
        Edge::Left => (28, offset as i32, Align::Left),
    };
    elements.push(Element::Text {
        text: Cow::Borrowed("turn on"),
        font: Font::Medium,
        weight: Weight::Regular,
        slant: Slant::Regular,
        align,
        x,
        y,
        color: Ink::White,
    });
    arrow(elements, edge, offset, inset, dims);
}

fn arrow(elements: &mut ElementSink<'_>, edge: Edge, offset: u32, inset: u32, dims: Dimensions) {
    let offset = offset as i32;
    let inset = inset as i32;
    let (shaft, head) = match edge {
        Edge::Top => (
            (offset - 1, inset + 3, 3, 16),
            [
                (offset - 1, inset + 1, 3, 2),
                (offset - 3, inset + 3, 7, 2),
                (offset - 5, inset + 5, 11, 2),
            ],
        ),
        Edge::Bottom => {
            let y = dims.height as i32;
            (
                (offset - 1, y - 19, 3, 16),
                [
                    (offset - 5, y - 7, 11, 2),
                    (offset - 3, y - 5, 7, 2),
                    (offset - 1, y - 3, 3, 2),
                ],
            )
        }
        Edge::Left => (
            (3, offset - 1, 16, 3),
            [
                (1, offset - 1, 2, 3),
                (3, offset - 3, 2, 7),
                (5, offset - 5, 2, 11),
            ],
        ),
        Edge::Right => {
            let x = dims.width as i32;
            (
                (x - 19, offset - 1, 16, 3),
                [
                    (x - 7, offset - 5, 2, 11),
                    (x - 5, offset - 3, 2, 7),
                    (x - 3, offset - 1, 2, 3),
                ],
            )
        }
    };
    for (x, y, w, h) in [shaft, head[0], head[1], head[2]] {
        elements.push(Element::Fill {
            x,
            y,
            w,
            h,
            color: Ink::White,
        });
    }
}
