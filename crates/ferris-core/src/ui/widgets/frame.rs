//! Screen frames: the margin-inset column under a header, and the centered
//! splash variant.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::layout::{MainAlign, Widget};
use crate::typography::{Align, Font};
use crate::ui::METRICS;

use super::text::text;

/// The standard list-screen frame: a left-aligned header (title + rule) over a
/// margin-inset column of `body` widgets. Screens that are a list under a header
/// (library, recents, settings, remap) build with this so none of them repeats
/// the margin/header geometry.
#[must_use]
pub fn screen<'a>(title: &'a str, body: Vec<Widget<'a>>) -> Widget<'a> {
    let mut children = vec![header(title)];
    children.extend(body);
    margin(Widget::Column {
        spacing: 0,
        main_align: MainAlign::Start,
        children,
    })
}

/// A centered splash: `children` stacked and centered both axes within the
/// content area (the boot screen, the About page).
#[must_use]
pub fn centered_screen<'a>(spacing: u32, children: Vec<Widget<'a>>) -> Widget<'a> {
    margin(Widget::Column {
        spacing,
        main_align: MainAlign::Center,
        children,
    })
}

/// Screen header: bold title over a bold rule, with a gap before the list.
#[must_use]
pub fn header(title: &str) -> Widget<'_> {
    Widget::Column {
        spacing: 6,
        main_align: MainAlign::Start,
        children: vec![
            text(Cow::Borrowed(title), Font::Title, Align::Left),
            Widget::Rule {
                weight: METRICS.header_rule_weight,
            },
            Widget::Spacer { height: 20 },
        ],
    }
}

/// Wrap a widget in the standard side margins.
#[must_use]
pub fn margin(child: Widget<'_>) -> Widget<'_> {
    Widget::Padding {
        left: METRICS.margin,
        right: METRICS.margin,
        top: 0,
        bottom: 0,
        child: Box::new(child),
    }
}
