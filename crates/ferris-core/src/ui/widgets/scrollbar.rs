use alloc::vec::Vec;

use crate::layout::Widget;
use crate::render::{Element, Ink};
use crate::ui::METRICS;

/// Right-edge list scrollbar. The thumb tracks the first visible row rather
/// than a coarse page number, so centered selections and page jumps share the
/// same feedback.
pub fn scrollbar(
    total: usize,
    visible: usize,
    first: usize,
    screen_w: u32,
    list_top: i32,
) -> Option<Widget<'static>> {
    if total <= visible || visible == 0 {
        return None;
    }
    let track_height = (visible * METRICS.row_height as usize) as u32;
    let x = screen_w as i32 - 8;
    let thumb_height = ((track_height as usize * visible) / total).max(8) as u32;
    let travel = track_height.saturating_sub(thumb_height);
    let positions = total.saturating_sub(visible);
    let thumb_top =
        list_top + (first.min(positions) as u32 * travel / positions.max(1) as u32) as i32;
    let mut elements = Vec::new();
    if elements.try_reserve_exact(2).is_err() {
        return Some(Widget::Skip);
    }
    elements.push(Element::Fill {
        x,
        y: list_top,
        w: 2,
        h: track_height,
        color: Ink::Black,
    });
    elements.push(Element::Fill {
        x: x - 2,
        y: thumb_top,
        w: 6,
        h: thumb_height,
        color: Ink::Black,
    });
    Some(Widget::Absolute(elements))
}
