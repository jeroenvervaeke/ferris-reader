//! Reusable bottom-sheet chrome: shadow, outline, drag handle, title, and page overlay.
//! Callers own the sheet's content and interaction state.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use crate::layout::{MainAlign, Widget};
use crate::render::{Dimensions, Element, RoundedCorners};
use crate::typography::{Align, Font};
use crate::ui::METRICS;

const HEADER_TOP: u32 = 32;
const HEADER_GAP: u32 = 8;

/// Place `content` in a bottom sheet over `page`. An empty title leaves only
/// the drag-handle header.
///
/// `height` is the sheet body above the app's physical-button strip. Returns
/// `None` when the small chrome/layer allocations are refused.
pub fn bottom_sheet<'a>(
    page: Widget<'a>,
    title: Cow<'a, str>,
    height: u32,
    mut content: Vec<Widget<'a>>,
    dimensions: Dimensions,
) -> Option<Widget<'a>> {
    let top = top(dimensions, height);
    let radius = METRICS.corner_radius * 3;
    let mut background = Vec::new();
    background.try_reserve_exact(3).ok()?;
    background.push(Element::DitherLine {
        x: radius as i32,
        y: top.saturating_sub(1) as i32,
        w: dimensions.width.saturating_sub(2 * radius),
    });
    background.push(Element::TabOutline {
        x: 0,
        y: top as i32,
        w: dimensions.width,
        h: dimensions.height.saturating_sub(top) + 1,
        radius,
        corners: RoundedCorners::Top,
    });
    background.push(Element::FillRounded {
        x: dimensions.width.saturating_sub(48) as i32 / 2,
        y: top as i32 + 10,
        w: 48,
        h: 4,
        radius: 2,
    });

    content.try_reserve_exact(5).ok()?;
    if !title.is_empty() {
        content.insert(0, Widget::Spacer { height: HEADER_GAP });
        content.insert(0, super::text(title, Font::Medium, Align::Center));
    }
    content.insert(0, Widget::Spacer { height: HEADER_TOP });
    content.insert(0, Widget::Absolute(background));
    content.insert(
        0,
        Widget::Spacer {
            height: top.saturating_sub(METRICS.content_top),
        },
    );

    let overlay = Widget::Column {
        spacing: 0,
        main_align: MainAlign::Start,
        inset: METRICS.margin,
        children: content,
    };
    let mut layers = Vec::new();
    layers.try_reserve_exact(2).ok()?;
    layers.push(page);
    layers.push(overlay);
    Some(Widget::Stack {
        height: dimensions.height,
        children: layers,
    })
}

/// Absolute y-coordinate where a sheet caller's first content row begins.
#[must_use]
pub fn bottom_sheet_content_top(dimensions: Dimensions, height: u32) -> i32 {
    top(dimensions, height) as i32
        + HEADER_TOP as i32
        + Font::Medium.line_advance() as i32
        + HEADER_GAP as i32
}

fn top(dimensions: Dimensions, height: u32) -> u32 {
    dimensions
        .height
        .saturating_sub(METRICS.sheet_height + height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{ElementSink, Rect};
    use crate::render::Ink;

    #[test]
    fn sheet_owns_its_chrome_and_places_caller_content_below_the_title() {
        let dimensions = Dimensions {
            width: 480,
            height: 800,
        };
        let content = alloc::vec![super::super::text(
            Cow::Borrowed("Item"),
            Font::Body,
            Align::Left,
        )];
        let widget = bottom_sheet(
            Widget::Spacer { height: 0 },
            Cow::Borrowed("Menu"),
            200,
            content,
            dimensions,
        )
        .expect("sheet");
        let mut out = ElementSink::with_reserve(16).expect("sink");
        widget.layout(
            Rect::new(
                0,
                METRICS.content_top as i32,
                dimensions.width,
                dimensions
                    .height
                    .saturating_sub(METRICS.content_top + METRICS.sheet_height),
            ),
            &mut out,
        );

        let expected_top = top(dimensions, 200) as i32;
        assert!(out.iter().any(|element| matches!(
            element,
            Element::DitherLine { x, y, w }
                if *x == (METRICS.corner_radius * 3) as i32
                    && *y == expected_top - 1
                    && *w == dimensions.width - 2 * METRICS.corner_radius * 3
        )));
        assert!(out.iter().any(|element| matches!(
            element,
            Element::TabOutline { y, corners: RoundedCorners::Top, .. } if *y == expected_top
        )));
        let texts: Vec<(&str, i32, Ink)> = out
            .iter()
            .filter_map(|element| match element {
                Element::Text { text, y, color, .. } => Some((text.as_ref(), *y, *color)),
                _ => None,
            })
            .collect();
        assert_eq!(texts[0].0, "Menu");
        assert_eq!(texts[1].0, "Item");
        assert!(texts[0].1 < texts[1].1);
    }
}
