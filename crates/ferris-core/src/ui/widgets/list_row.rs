//! The list row: label left, value right, selection highlight behind, with
//! ellipsis truncation so the two never collide.

use alloc::borrow::Cow;

use crate::layout::Widget;
use crate::render::EntryIconKind;
use crate::typography::{text_width, Font, Weight};

use super::text::fit_prefix;

const ICON_LABEL_OFFSET: u32 = 28;
const RECENT_ROW_HEIGHT: u32 = 52;
const RECENT_BAR_WIDTH: u32 = 88;

/// One list row: a fixed-height stack of the selection highlight (when
/// `selected`) behind the label (left) and its value (right). The label is
/// truncated with `...` so it never collides with the value; an empty value
/// draws nothing. `content_w` is the width the row lays out into (the
/// margin-inset content area), used to size the truncation.
#[must_use]
pub fn list_row<'a>(
    label: Cow<'a, str>,
    value: &'a str,
    selected: bool,
    content_w: u32,
) -> Widget<'a> {
    Widget::ListRow {
        label: fit_label(label, value, content_w),
        value,
        selected,
        inset: 0,
    }
}

/// A list row with extra symmetric space for edge controls.
#[must_use]
pub fn list_row_inset<'a>(
    label: Cow<'a, str>,
    value: &'a str,
    selected: bool,
    content_w: u32,
    inset: i32,
) -> Widget<'a> {
    Widget::ListRow {
        label: fit_label(label, value, content_w),
        value,
        selected,
        inset,
    }
}

/// A Library row with a folder/document icon, bare label, and right value.
#[must_use]
pub fn library_row<'a>(
    label: Cow<'a, str>,
    value: &'a str,
    is_dir: bool,
    selected: bool,
    content_w: u32,
) -> Widget<'a> {
    let icon = if is_dir {
        EntryIconKind::Folder
    } else {
        EntryIconKind::Document
    };
    Widget::IconListRow {
        label: fit_label_with_left(label, value, content_w, ICON_LABEL_OFFSET),
        value,
        selected,
        icon,
    }
}

/// A two-line Recent Books row: title, author, and optional percentage/bar.
#[must_use]
pub fn recent_book_row<'a>(
    title: Cow<'a, str>,
    author: &'a str,
    progress: &'a str,
    percent: Option<u8>,
    selected: bool,
    content_w: u32,
) -> Widget<'a> {
    let progress_space = percent.map_or(0, |_| {
        text_width(Font::Small, Weight::Regular, progress) + 24
    });
    let detail_space = percent.map_or(0, |_| RECENT_BAR_WIDTH + 24);
    Widget::RecentBookRow {
        title: fit_prefix(
            title,
            Font::Body,
            content_w.saturating_sub(progress_space + 8),
        ),
        author: fit_prefix(
            Cow::Borrowed(author),
            Font::Small,
            content_w.saturating_sub(detail_space + 8),
        ),
        progress,
        percent,
        selected,
        height: RECENT_ROW_HEIGHT,
    }
}

/// Truncate `label` with a trailing `...` so it never collides with the
/// right-aligned `value` on a `content_w`-wide row. Returns the label
/// unchanged when it already fits (the common case), borrowing straight through
/// without allocating.
fn fit_label<'a>(label: Cow<'a, str>, value: &str, content_w: u32) -> Cow<'a, str> {
    fit_label_with_left(label, value, content_w, 0)
}

fn fit_label_with_left<'a>(
    label: Cow<'a, str>,
    value: &str,
    content_w: u32,
    left: u32,
) -> Cow<'a, str> {
    let value_w = text_width(Font::Small, Weight::Regular, value);
    // Label runs from the content edge to where the value begins, less a gap.
    let available = content_w.saturating_sub(value_w + 24 + left);
    fit_prefix(label, Font::Body, available)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::{count_allocations, with_refused_next};
    use crate::render::{Element, Ink};
    use crate::ui::widgets::test_util::{lay, texts, CONTENT_W};
    use alloc::string::String;

    #[test]
    fn selected_row_draws_a_highlight_and_inverts_its_label() {
        let row = list_row(Cow::Borrowed("Item"), "", true, CONTENT_W);
        let elements = lay(row);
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
        let elements = lay(row);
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
        let elements = lay(row);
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
        let elements = lay(row);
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
            texts(&lay(row)).len(),
            1,
            "no value text for an empty value"
        );
    }

    #[test]
    fn library_row_draws_an_icon_and_keeps_the_directory_name_bare() {
        let elements = lay(library_row(
            Cow::Borrowed("Novels"),
            ">",
            true,
            true,
            CONTENT_W,
        ));
        assert!(matches!(
            elements.as_slice(),
            [
                Element::FillRounded { .. },
                Element::EntryIcon {
                    kind: EntryIconKind::Folder,
                    ..
                },
                ..
            ]
        ));
        assert_eq!(
            texts(&elements),
            [
                (String::from("Novels"), Ink::White),
                (String::from(">"), Ink::White),
            ]
        );
    }

    #[test]
    fn recent_book_row_keeps_author_and_progress_separate() {
        let elements = lay(recent_book_row(
            Cow::Borrowed("The Book"),
            "A. Reader",
            "42%",
            Some(42),
            false,
            CONTENT_W,
        ));
        assert_eq!(
            texts(&elements),
            [
                (String::from("The Book"), Ink::Black),
                (String::from("A. Reader"), Ink::Black),
                (String::from("42%"), Ink::Black),
            ]
        );
        assert!(elements.iter().any(|element| matches!(
            element,
            Element::ProgressBar {
                percent: 42,
                color: Ink::Black,
                ..
            }
        )));
    }
}
