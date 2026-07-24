//! The progress banner: a solid rounded pill announcing that a background job
//! (re-decoding a book, restoring a reading place) is working.

use alloc::borrow::Cow;
use alloc::string::String;

use crate::render::Ink;

use crate::layout::Widget;
use crate::render::{Dimensions, Element};
use crate::typography::{Align, Font, Slant, Weight};
use crate::ui::METRICS;

/// Pill height — a home menu entry's highlight bar (its 48px row minus the
/// 3px vertical insets), so the banner reads as one of the device's own
/// controls rather than page content.
const BANNER_HEIGHT: u32 = 42;

/// The pill reaches `inset` outside the side margins, exactly like a menu
/// row's selection bar (`inset_x: -4`).
const SIDE_INSET: i32 = 4;

/// A knocked-out label in a black pill, centered on the content area — the
/// reader's "working on it" state (restoring a place, decoding at the edge).
/// Styled as a selected menu entry (same bar height, margins, corner radius,
/// and `Mono` face as the home menu) so it reads as device chrome, not book
/// text. Returned as [`Widget::Absolute`] and drawn *over* the page, not in
/// flow: the page-height budget must not change with a transient banner
/// (pagination — and the persisted page-map — are keyed to it), and covering
/// a line of the page while working is fine.
pub fn progress_banner(message: String, dims: Dimensions) -> Widget<'static> {
    let font = Font::Mono; // the menu-entry face
    let x = METRICS.margin - SIDE_INSET;
    let w = dims.width.saturating_sub(2 * x as u32);
    let h = BANNER_HEIGHT;
    // Centered in the area between the top margin and the button sheet.
    let area_top = METRICS.content_top as i32;
    let area_bottom = dims.height as i32 - METRICS.sheet_height as i32;
    let y = area_top + (area_bottom - area_top - h as i32) / 2;
    let mut elements = alloc::vec::Vec::new();
    if elements.try_reserve_exact(2).is_err() {
        return Widget::Skip;
    }
    elements.push(Element::FillRounded {
        x,
        y,
        w,
        h,
        radius: METRICS.corner_radius,
    });
    elements.push(Element::Text {
        text: Cow::Owned(message),
        font,
        weight: Weight::Regular,
        slant: Slant::Regular,
        align: Align::Center,
        x: x + w as i32 / 2,
        // Mono anchors at its baseline; +5 centers its 20px cell on the
        // pill's centerline (the same offset `layout` uses for Mono rows).
        y: y + h as i32 / 2 + 5,
        color: Ink::White,
    });
    Widget::Absolute(elements)
}
