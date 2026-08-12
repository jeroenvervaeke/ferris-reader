//! The button-lock badge: the filled bar held over the current page while
//! physical controls are locked.

use alloc::borrow::Cow;

use crate::render::Ink;

use crate::render::{Dimensions, Element};
use crate::typography::{text_width, Align, Font, Slant, Weight};
use crate::ui::METRICS;

/// A square-edged full-width bar over the button-sheet strip with a white key
/// and "locked" label. Drawn *instead of* the sheet while physical buttons are
/// locked — the tabs' labels would lie because only Power responds. Twice the
/// sheet's height so the reminder reads at arm's length (it may cover the
/// page's last lines; unlocking restores them).
///
/// App chrome like [`sheet`](super::sheet): absolute screen position, emits
/// [`Element`]s directly.
pub fn lock_badge(elements: &mut crate::layout::ElementSink<'_>, dims: Dimensions) {
    let badge_h = METRICS.sheet_height as i32 * 2;
    let top = dims.height as i32 - badge_h;
    elements.push(Element::Fill {
        x: 0,
        y: top,
        w: dims.width,
        h: badge_h as u32,
        color: Ink::Black,
    });
    // Key + label centered as one group on the bar's centerline. Both center on the text anchor (the
    // u8g2 vertical center) — measured against the rendered `Medium` face,
    // that anchor coincides with the visual center of the label's x-height.
    const LABEL: &str = "locked";
    const GAP: i32 = 10;
    let text_w = text_width(Font::Medium, Weight::Regular, LABEL) as i32;
    let group_x = (dims.width as i32 - (KEY_W + GAP + text_w)) / 2;
    let center_y = top + badge_h / 2;
    key(elements, group_x, center_y - KEY_H / 2 - 2);
    elements.push(Element::Text {
        text: Cow::Borrowed(LABEL),
        font: Font::Medium,
        weight: Weight::Regular,
        slant: Slant::Regular,
        align: Align::Center,
        x: group_x + KEY_W + GAP + text_w / 2,
        y: center_y,
        color: Ink::White,
    });
}

const KEY_W: i32 = 31;
const KEY_H: i32 = 15;

fn key(elements: &mut crate::layout::ElementSink<'_>, x: i32, y: i32) {
    elements.push(Element::Fill {
        x: x + 12,
        y: y + 5,
        w: 19,
        h: 5,
        color: Ink::White,
    });
    for (dx, dy, w, h) in [(22, 9, 4, 6), (27, 9, 4, 3)] {
        elements.push(Element::Fill {
            x: x + dx,
            y: y + dy,
            w,
            h,
            color: Ink::White,
        });
    }
    disc(elements, x, y, 15, Ink::White);
    disc(elements, x + 4, y + 4, 7, Ink::Black);
}

fn disc(elements: &mut crate::layout::ElementSink<'_>, x: i32, y: i32, diameter: i32, color: Ink) {
    let r = diameter / 2;
    for row in 0..diameter {
        let dy = row - r;
        let half = isqrt(r * r - dy * dy);
        elements.push(Element::Fill {
            x: x + r - half,
            y: y + row,
            w: (2 * half + 1) as u32,
            h: 1,
            color,
        });
    }
}

/// Integer square root by counting up — `v` never exceeds `(KEY_H/2)²`.
fn isqrt(v: i32) -> i32 {
    let mut root = 0;
    while (root + 1) * (root + 1) <= v {
        root += 1;
    }
    root
}
