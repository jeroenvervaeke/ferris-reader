//! Shared helpers for the widget tests: lay a widget out into the standard
//! content area and pick apart the resulting elements.

use alloc::borrow::Cow;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::render::Ink;

use crate::layout::{Rect, Widget};
use crate::render::Element;
use crate::ui::METRICS;

pub(super) const W: u32 = 480;
pub(super) const CONTENT_W: u32 = W - 2 * METRICS.margin as u32;

/// Lay a widget out into the content area and collect its elements.
pub(super) fn lay(widget: Widget<'_>) -> Vec<Element<'static>> {
    let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
    widget.layout(Rect::new(METRICS.margin, 0, CONTENT_W, 200), &mut out);
    // The row tests only inspect kind/text/color, which are owned or
    // 'static here, so cloning to 'static is sound for assertions.
    out.into_elements()
        .expect("test layouts never truncate")
        .into_iter()
        .map(|e| match e {
            Element::Text {
                text,
                font,
                weight,
                slant,
                align,
                x,
                y,
                color,
            } => Element::Text {
                text: Cow::Owned(text.into_owned()),
                font,
                weight,
                slant,
                align,
                x,
                y,
                color,
            },
            Element::Fill { x, y, w, h, color } => Element::Fill { x, y, w, h, color },
            Element::DitherLine { x, y, w } => Element::DitherLine { x, y, w },
            Element::QuoteBars {
                x,
                y,
                h,
                count,
                step,
            } => Element::QuoteBars {
                x,
                y,
                h,
                count,
                step,
            },
            Element::TableBorders {
                xs,
                count,
                y,
                h,
                top,
                bottom,
            } => Element::TableBorders {
                xs,
                count,
                y,
                h,
                top,
                bottom,
            },
            Element::EntryIcon { x, y, kind, color } => Element::EntryIcon { x, y, kind, color },
            Element::ProgressBar {
                x,
                y,
                w,
                h,
                percent,
                color,
            } => Element::ProgressBar {
                x,
                y,
                w,
                h,
                percent,
                color,
            },
            Element::FillRounded { x, y, w, h, radius } => {
                Element::FillRounded { x, y, w, h, radius }
            }
            Element::TabOutline {
                x,
                y,
                w,
                h,
                radius,
                corners,
            } => Element::TabOutline {
                x,
                y,
                w,
                h,
                radius,
                corners,
            },
            // `data` borrows the widget; the UI screens under test never carry
            // image pixels, so dropping it keeps the clone 'static.
            Element::Image { x, y, w, h, id, .. } => Element::Image {
                x,
                y,
                w,
                h,
                id,
                data: crate::render::ImageData::Missing,
            },
        })
        .collect()
}

/// (text, ink) of every `Element::Text`, in order.
pub(super) fn texts(elements: &[Element<'_>]) -> Vec<(String, Ink)> {
    elements
        .iter()
        .filter_map(|c| match c {
            Element::Text { text, color, .. } => Some((text.to_string(), *color)),
            _ => None,
        })
        .collect()
}
