//! The list row: label left, value right, selection highlight behind, with
//! ellipsis truncation so the two never collide.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::render::Ink;

use crate::layout::Widget;
use crate::typography::{text_width, Font, Weight};
use crate::ui::METRICS;

use super::text::{colored, fit_prefix};
use crate::typography::Align;

/// One list row: a fixed-height stack of the selection highlight (when
/// `selected`) behind the label (left) and its value (right). The label is
/// truncated with `...` so it never collides with the value; an empty value
/// draws nothing. `content_w` is the width the row lays out into (the
/// margin-inset content area), used to size the truncation.
#[must_use]
pub fn list_row<'a>(
    label: Cow<'a, str>,
    value: &str,
    selected: bool,
    content_w: u32,
) -> Widget<'a> {
    let ink = if selected { Ink::White } else { Ink::Black };
    let mut children: Vec<Widget<'a>> = Vec::new();
    if selected {
        children.push(Widget::Highlight {
            radius: METRICS.corner_radius,
            inset_x: -8,
            inset_y: 3,
        });
    }
    children.push(Widget::Padding {
        left: 4,
        right: 0,
        top: 0,
        bottom: 0,
        child: Box::new(colored(
            fit_label(label, value, content_w),
            Font::Body,
            Align::Left,
            ink,
        )),
    });
    if !value.is_empty() {
        children.push(Widget::Padding {
            left: 0,
            right: 4,
            top: 0,
            bottom: 0,
            child: Box::new(colored(
                Cow::Owned(String::from(value)),
                Font::Small,
                Align::Right,
                ink,
            )),
        });
    }
    Widget::Stack {
        height: METRICS.row_height as u32,
        children,
    }
}

/// Truncate `label` with a trailing `...` so it never collides with the
/// right-aligned `value` on a `content_w`-wide row. Returns the label
/// unchanged when it already fits (the common case), borrowing straight through
/// without allocating.
fn fit_label<'a>(label: Cow<'a, str>, value: &str, content_w: u32) -> Cow<'a, str> {
    let value_w = text_width(Font::Small, Weight::Regular, value);
    // Label runs from the content edge to where the value begins, less a gap.
    let available = content_w.saturating_sub(value_w + 24);
    fit_prefix(label, Font::Body, available)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::{count_allocations, with_refused_next};
    use crate::render::Element;
    use crate::ui::widgets::test_util::{lay, texts, CONTENT_W};
    use alloc::string::String;

    #[test]
    fn selected_row_draws_a_highlight_and_inverts_its_label() {
        let row = list_row(Cow::Borrowed("Item"), "", true, CONTENT_W);
        let elements = lay(&row);
        assert!(
            elements
                .iter()
                .any(|c| matches!(c, Element::FillRounded { .. })),
            "selected row draws a highlight bar"
        );
        assert_eq!(
            texts(&elements),
            [(String::from("Item"), Ink::White)],
            "label draws inverted over the bar"
        );
    }

    #[test]
    fn unselected_row_has_no_highlight_and_normal_ink() {
        let row = list_row(Cow::Borrowed("Item"), "v", false, CONTENT_W);
        let elements = lay(&row);
        assert!(!elements
            .iter()
            .any(|c| matches!(c, Element::FillRounded { .. })));
        assert_eq!(
            texts(&elements),
            [
                (String::from("Item"), Ink::Black),
                (String::from("v"), Ink::Black)
            ],
            "label and value both in normal ink"
        );
    }

    #[test]
    fn overlong_row_label_is_truncated_with_an_ellipsis() {
        let long = "a very very very very very very very very long book title here";
        let row = list_row(Cow::Borrowed(long), "txt", false, CONTENT_W);
        let elements = lay(&row);
        let (label, _) = &texts(&elements)[0];
        assert!(
            label.ends_with("..."),
            "expected an ellipsis, got {label:?}"
        );
        assert!(label.len() < long.len(), "truncated below the original");
    }

    #[test]
    fn overlong_utf8_label_is_truncated_on_a_character_boundary() {
        let long = "L'été très très long à Zürich, édition révisée et augmentée";
        let row = list_row(Cow::Borrowed(long), "epub", false, 180);
        let elements = lay(&row);
        let (label, _) = &texts(&elements)[0];
        assert!(label.ends_with("..."), "{label:?}");
        assert!(
            text_width(Font::Body, Weight::Regular, label)
                <= 180 - text_width(Font::Small, Weight::Regular, "epub") - 24
        );
    }

    #[test]
    fn label_truncation_allocates_once_and_survives_refusal() {
        const LONG: &str = "A very long label repeated until it cannot fit in the row";

        let (label, allocations) =
            count_allocations(|| fit_label(Cow::Borrowed(LONG), "epub", 180));
        assert_eq!(allocations, 1);
        drop(label);

        let owned = String::from(LONG);
        let (label, allocations) = count_allocations(|| fit_label(Cow::Owned(owned), "epub", 180));
        assert_eq!(allocations, 0, "an owned label reuses its buffer");
        assert!(label.ends_with("..."));
        drop(label);

        let label = with_refused_next(|| fit_label(Cow::Borrowed(LONG), "epub", 180));
        assert!(!label.is_empty());
        assert!(!label.ends_with("..."));
    }

    #[test]
    fn empty_value_draws_only_the_label() {
        let row = list_row(Cow::Borrowed("Only"), "", false, CONTENT_W);
        assert_eq!(
            texts(&lay(&row)).len(),
            1,
            "no value text for an empty value"
        );
    }
}
