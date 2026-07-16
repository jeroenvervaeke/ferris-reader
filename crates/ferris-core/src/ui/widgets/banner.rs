//! The progress banner: a solid rounded pill announcing that a background job
//! (re-decoding a book, restoring a reading place) is working.

use alloc::borrow::Cow;
use alloc::string::String;

use embedded_graphics::pixelcolor::BinaryColor;

use crate::layout::Widget;
use crate::render::{Dimensions, Element};
use crate::typography::{text_width, Align, Font, Slant, Weight};
use crate::ui::METRICS;

/// Inner horizontal padding between the pill's edge and its label.
const PAD_X: i32 = 18;

/// Extra pill height around the label's line box.
const PAD_Y: i32 = 16;

/// Gap between the pill and the button sheet below it.
const SHEET_GAP: i32 = 8;

/// A knocked-out bold label in a black pill, centered above the button sheet —
/// the reader's "working on it" state (restoring a place, decoding at the
/// edge). Returned as [`Widget::Absolute`] chrome drawn *over* the page, not
/// flow: the page-height budget must not change with a transient banner
/// (pagination — and the persisted page-map — are keyed to it), and covering
/// the page's last line while working is fine. Deliberately loud: its
/// predecessor was a `Small` centered line that blended straight into the
/// body text and was routinely missed.
pub fn progress_banner(message: String, dims: Dimensions) -> Widget<'static> {
    let font = Font::Heading; // bold, ~2x the Small face the old marker used
    let text_w = text_width(font, Weight::Regular, &message) as i32;
    let w = text_w + 2 * PAD_X;
    let h = font.line_advance() as i32 + PAD_Y;
    let x = (dims.width as i32 - w) / 2;
    let y = dims.height as i32 - METRICS.sheet_height as i32 - SHEET_GAP - h;
    let elements = alloc::vec![
        Element::FillRounded {
            x,
            y,
            w: w as u32,
            h: h as u32,
            radius: METRICS.corner_radius * 2,
        },
        Element::Text {
            text: Cow::Owned(message),
            font,
            weight: Weight::Regular,
            slant: Slant::Regular,
            align: Align::Center,
            x: x + w / 2,
            y: y + h / 2,
            color: BinaryColor::Off,
        },
    ];
    Widget::Absolute(elements)
}
