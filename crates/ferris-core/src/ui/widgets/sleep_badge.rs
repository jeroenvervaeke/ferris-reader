//! The sleep badge: the filled bar with a crescent and "sleeping" label the
//! panel holds while the device sleeps.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;

use crate::render::{Dimensions, Element};
use crate::typography::{text_width, Align, Font, Slant, Weight};
use crate::ui::METRICS;

/// The sleep badge: a full-width filled bar over the button-sheet strip with
/// a knocked-out crescent and "sleeping" label. Drawn *instead of* the sheet
/// while the device sleeps — the tabs' labels would lie (buttons do nothing
/// asleep), so the strip explains why instead. The panel then holds this
/// frame at zero power for the whole sleep. Twice the sheet's height so the
/// reminder reads at arm's length (it may cover the page's last lines; the
/// wake repaint restores them).
///
/// App chrome like [`sheet`](super::sheet): absolute screen position, emits
/// [`Element`]s directly. Bottom corners land off-panel (the sheet tabs'
/// taller-than-strip trick), so only the top corners read as rounded.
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
        slant: Slant::Regular,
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
