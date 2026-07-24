//! Screen frames: the margin-inset column under a header, and the centered
//! splash variant.

use alloc::vec::Vec;

use crate::layout::{MainAlign, Widget};
use crate::ui::METRICS;

/// The standard list-screen frame: a left-aligned header (title + rule) over a
/// margin-inset column of `body` widgets. Screens that are a list under a header
/// (library, recents, settings, remap) build with this so none of them repeats
/// the margin/header geometry.
#[must_use]
pub fn screen<'a>(title: &'a str, body: Vec<Widget<'a>>) -> Widget<'a> {
    Widget::Screen { title, body }
}

/// A centered splash: `children` stacked and centered both axes within the
/// content area (the boot screen, the About page).
#[must_use]
pub fn centered_screen<'a>(spacing: u32, children: Vec<Widget<'a>>) -> Widget<'a> {
    Widget::Column {
        spacing,
        main_align: MainAlign::Center,
        inset: METRICS.margin,
        children,
    }
}
