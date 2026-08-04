//! The battery indicator: glyph + percent label pinned to the top-right
//! corner, with a knocked-out bolt while charging.

use crate::render::Ink;
use ferris_hal::{BatteryReading, DeviceModel};

use crate::render::{Dimensions, Element};
use crate::typography::{Align, Font, Slant, Weight};

/// The battery indicator: a small battery glyph (outline + charge-proportional
/// fill + terminal nub) with the percent as small print to its left, pinned to
/// the top-right corner in the margin band above a screen's content.
///
/// App chrome like [`sheet`](super::sheet) — appended by `App` over the
/// laid-out body at an absolute screen position, so it emits [`Element`]s
/// directly rather than flowing through layout. Drawn only on screens that
/// already carry chrome (the boot splash has none).
pub fn battery_indicator<'a>(
    elements: &mut crate::layout::ElementSink<'a>,
    model: DeviceModel,
    reading: BatteryReading,
    label: &'a str,
    dims: Dimensions,
) {
    const BODY_W: u32 = 26;
    const BODY_H: u32 = 13;
    const NUB_W: u32 = 3;
    const NUB_H: u32 = 5;
    const INSET: i32 = 8;
    const PAD: u32 = 2;

    let top = match model {
        DeviceModel::X3 => 7,
        DeviceModel::X4 => 15,
    };

    let pct = reading.percent.min(100);
    // Right edge of the whole glyph (nub included), then work leftward.
    let glyph_right = dims.width as i32 - INSET;
    let nub_x = glyph_right - NUB_W as i32;
    let body_x = nub_x - BODY_W as i32;

    let black = |elements: &mut crate::layout::ElementSink<'_>, x: i32, y: i32, w: u32, h: u32| {
        elements.push(Element::Fill {
            x,
            y,
            w,
            h,
            color: Ink::Black,
        });
    };
    // Terminal nub, vertically centered on the body.
    black(
        elements,
        nub_x,
        top + (BODY_H - NUB_H) as i32 / 2,
        NUB_W,
        NUB_H,
    );
    // Body outline as four 1px edges (no stroked-rect primitive exists).
    black(elements, body_x, top, BODY_W, 1);
    black(elements, body_x, top + BODY_H as i32 - 1, BODY_W, 1);
    black(elements, body_x, top, 1, BODY_H);
    black(elements, body_x + BODY_W as i32 - 1, top, 1, BODY_H);
    // Interior box, inset from the outline by PAD on every side.
    let inner_x = body_x + PAD as i32;
    let inner_y = top + PAD as i32;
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
        text: alloc::borrow::Cow::Borrowed(label),
        font: Font::Small,
        weight: Weight::Regular,
        slant: Slant::Regular,
        align: Align::Right,
        x: body_x - 6,
        y: top + BODY_H as i32 / 2 + LABEL_BASELINE_NUDGE,
        color: Ink::Black,
    });
}

/// A lightning bolt centered in `(box_x, box_y, box_w, box_h)`, knocked out in
/// white (`Ink::White`) over the battery's solid black fill — the charging
/// glyph. Drawn as a per-row stack of bars (there is no diagonal/line
/// primitive).
fn charge_bolt(
    elements: &mut crate::layout::ElementSink<'_>,
    box_x: i32,
    box_y: i32,
    box_w: u32,
    box_h: u32,
) {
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
            color: Ink::White,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets::test_util::{texts, W};
    use alloc::vec::Vec;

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
                color: Ink::Black,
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
                        color: Ink::White,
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
        let mut full = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        battery_indicator(&mut full, DeviceModel::X3, read(100), "100%", dims);
        assert_eq!(charge_fill_width(&full), Some(22), "100% fills the outline");

        let mut half = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        battery_indicator(&mut half, DeviceModel::X3, read(50), "50%", dims);
        assert_eq!(charge_fill_width(&half), Some(11), "50% fills half");

        let mut empty = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        battery_indicator(&mut empty, DeviceModel::X3, read(0), "0%", dims);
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
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        battery_indicator(&mut out, DeviceModel::X3, charging, "55%", dims);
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
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        // A garbage over-100 reading is clamped, not rendered raw. Discharging
        // (negative current) so the proportional fill — not the charge bolt —
        // is what gets clamped.
        battery_indicator(
            &mut out,
            DeviceModel::X3,
            BatteryReading {
                percent: 200,
                millivolts: 4200,
                milliamps: -100,
            },
            "100%",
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
    fn battery_indicator_keeps_x3_top_and_lowers_x4() {
        let dims = Dimensions {
            width: W,
            height: 800,
        };
        let reading = BatteryReading {
            percent: 50,
            millivolts: 3900,
            milliamps: -100,
        };
        let top = |model| {
            let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
            battery_indicator(&mut out, model, reading, "50%", dims);
            out.iter()
                .filter_map(|element| match element {
                    Element::Fill { y, .. } => Some(*y),
                    _ => None,
                })
                .min()
        };

        assert_eq!(top(DeviceModel::X3), Some(7));
        assert_eq!(top(DeviceModel::X4), Some(15));
    }
}
