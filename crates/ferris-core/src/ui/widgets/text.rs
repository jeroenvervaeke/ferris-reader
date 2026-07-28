//! Text lines: the base single-line text widgets and conveniences built on
//! them.

use alloc::borrow::Cow;
use alloc::string::String;

use crate::render::Ink;

use crate::layout::Widget;
use crate::typography::{char_width, text_width, Align, Font, Slant, Weight};

const ELLIPSIS: &str = "...";

/// A centered helper sentence (medium font) — e.g. an empty-list message or a
/// wizard prompt. Placed wherever the caller stacks it.
#[must_use]
pub fn note(message: &str) -> Widget<'_> {
    text(Cow::Borrowed(message), Font::Medium, Align::Center)
}

/// A file path as centered small print, left-truncated with `...` so the deepest
/// path segment stays visible. `content_w` is the width it lays out into.
#[must_use]
pub fn path_footer<'a>(path: Cow<'a, str>, content_w: u32) -> Widget<'a> {
    if text_width(Font::Small, Weight::Regular, &path) <= content_w {
        return text(path, Font::Small, Align::Center);
    }

    let ellipsis_w = text_width(Font::Small, Weight::Regular, ELLIPSIS);
    if ellipsis_w > content_w {
        return text(Cow::Borrowed(""), Font::Small, Align::Center);
    }

    let mut width = ellipsis_w;
    let mut start = path.len();
    for (i, ch) in path.char_indices().rev() {
        let next =
            width.saturating_add(char_width(Font::Small, Weight::Regular, Slant::Regular, ch));
        if next > content_w {
            break;
        }
        width = next;
        start = i;
    }

    let line = match path {
        Cow::Borrowed(path) => {
            let suffix = path.get(start..).unwrap_or("");
            let mut out = String::new();
            if out
                .try_reserve_exact(ELLIPSIS.len().saturating_add(suffix.len()))
                .is_err()
            {
                Cow::Borrowed(suffix)
            } else {
                out.push_str(ELLIPSIS);
                out.push_str(suffix);
                Cow::Owned(out)
            }
        }
        Cow::Owned(mut path) => {
            let growth = ELLIPSIS.len().saturating_sub(start);
            if path.try_reserve_exact(growth).is_err() {
                path.replace_range(..start, "");
            } else {
                path.replace_range(..start, ELLIPSIS);
            }
            Cow::Owned(path)
        }
    };
    text(line, Font::Small, Align::Center)
}

/// A book title as centered small print, right-truncated with `...` so an
/// overlong title (OPF titles often carry a subtitle) stays within
/// `content_w`. Borrows straight through when it already fits.
#[must_use]
#[cfg(test)]
pub fn title_line(title: &str, content_w: u32) -> Widget<'_> {
    text(
        fit_prefix(Cow::Borrowed(title), Font::Small, content_w),
        Font::Small,
        Align::Center,
    )
}

/// A centered reader title with an optional value at the right edge. Reserve
/// the same width on both sides so the title stays centered and never collides
/// with the value.
#[must_use]
pub fn title_value<'a>(title: &'a str, value: &'a str, content_w: u32) -> Widget<'a> {
    let value_w = text_width(Font::Small, Weight::Regular, value);
    let side_w = if value.is_empty() { 0 } else { value_w + 16 };
    let title_w = content_w.saturating_sub(2 * side_w);
    Widget::TitleValue {
        title: fit_prefix(Cow::Borrowed(title), Font::Small, title_w),
        value,
    }
}

/// Right-truncate one line, reusing an owned input or allocating one exact
/// output buffer. If that allocation is refused, borrow the fitting prefix.
pub(crate) fn fit_prefix<'a>(content: Cow<'a, str>, font: Font, available: u32) -> Cow<'a, str> {
    if text_width(font, Weight::Regular, &content) <= available {
        return content;
    }

    let ellipsis_w = text_width(font, Weight::Regular, ELLIPSIS);
    if ellipsis_w > available {
        return Cow::Borrowed("");
    }

    let mut width: u32 = 0;
    let mut end = 0;
    for (i, ch) in content.char_indices() {
        let next = width.saturating_add(char_width(font, Weight::Regular, Slant::Regular, ch));
        if next > available - ellipsis_w {
            break;
        }
        width = next;
        end = i + ch.len_utf8();
    }

    match content {
        Cow::Borrowed(content) => {
            let prefix = content.get(..end).unwrap_or("");
            let mut out = String::new();
            if out
                .try_reserve_exact(prefix.len().saturating_add(ELLIPSIS.len()))
                .is_err()
            {
                Cow::Borrowed(prefix)
            } else {
                out.push_str(prefix);
                out.push_str(ELLIPSIS);
                Cow::Owned(out)
            }
        }
        Cow::Owned(mut content) => {
            content.truncate(end);
            if content.try_reserve_exact(ELLIPSIS.len()).is_ok() {
                content.push_str(ELLIPSIS);
            }
            Cow::Owned(content)
        }
    }
}

/// A single line of text in `font`/`align`, normal ink.
#[must_use]
pub fn text(content: Cow<'_, str>, font: Font, align: Align) -> Widget<'_> {
    colored(content, font, align, Ink::Black)
}

/// A single line of text in `font`/`align` with an explicit ink color.
#[must_use]
pub fn colored(content: Cow<'_, str>, font: Font, align: Align, color: Ink) -> Widget<'_> {
    Widget::Text {
        text: content,
        font,
        weight: Weight::Regular,
        align,
        color,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::{count_allocations, with_refused_next};
    use crate::ui::widgets::test_util::{lay, texts, CONTENT_W};
    use crate::ui::METRICS;
    use alloc::string::ToString;

    fn content<'a>(widget: &'a Widget<'_>) -> &'a str {
        let Widget::Text { text, .. } = widget else {
            panic!("expected text widget");
        };
        text
    }

    #[test]
    fn title_line_borrows_a_fitting_title_unchanged() {
        let widget = title_line("A Short Name", CONTENT_W);
        let elements = lay(widget);
        let (text, _) = &texts(&elements)[0];
        assert_eq!(text, "A Short Name");
    }

    #[test]
    fn title_line_truncates_an_overlong_title_with_an_ellipsis() {
        let long = "An Exceedingly Long Book Title: Or, a Subtitle That Rambles On Far \
                    Past the Width of Any Reasonable Panel Whatsoever"
            .to_string();
        let widget = title_line(&long, CONTENT_W);
        let elements = lay(widget);
        let (text, _) = &texts(&elements)[0];
        assert!(text.ends_with("..."), "expected an ellipsis, got {text:?}");
        assert!(text.len() < long.len(), "truncated below the original");
        assert!(
            crate::typography::text_width(Font::Small, Weight::Regular, text) <= CONTENT_W,
            "the truncated line fits the content width"
        );
    }

    #[test]
    fn title_line_truncates_ascii_and_utf8_on_character_boundaries() {
        for title in [
            "A long ASCII title with enough words to exceed the available width",
            "L'été très très long à Zürich: édition révisée et augmentée",
        ] {
            let widget = title_line(title, 120);
            let elements = lay(widget);
            let (text, _) = &texts(&elements)[0];
            assert!(text.ends_with(ELLIPSIS), "{text:?}");
            assert!(text.is_char_boundary(text.len()));
            assert!(text_width(Font::Small, Weight::Regular, text) <= 120);
        }
    }

    #[test]
    fn title_value_keeps_the_title_centered_and_value_at_the_edge() {
        let widget = title_value("A Book", "42%", CONTENT_W);
        let elements = lay(widget);
        let positions: alloc::vec::Vec<_> = elements
            .iter()
            .filter_map(|element| match element {
                crate::render::Element::Text { text, align, x, .. } => {
                    Some((text.as_ref(), *align, *x))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            positions,
            [
                (
                    "A Book",
                    Align::Center,
                    METRICS.margin + (CONTENT_W / 2) as i32
                ),
                ("42%", Align::Right, METRICS.margin + CONTENT_W as i32)
            ]
        );
    }

    #[test]
    fn path_footer_keeps_ascii_and_utf8_suffixes() {
        for path in [
            "/long/ascii/directory/with/a/deep/book-title.epub",
            "/livres/écrivain-très-prolifique/édition-révisée-à-Zürich.epub",
        ] {
            let widget = path_footer(Cow::Borrowed(path), 120);
            let elements = lay(widget);
            let (text, _) = &texts(&elements)[0];
            assert!(text.starts_with(ELLIPSIS), "{text:?}");
            assert!(path.ends_with(text.trim_start_matches(ELLIPSIS)));
            assert!(text_width(Font::Small, Weight::Regular, text) <= 120);
        }
    }

    #[test]
    fn truncated_title_and_path_allocate_once_and_survive_refusal() {
        const LONG: &str = "A very long title or path component repeated until it cannot fit";

        let (title, allocations) = count_allocations(|| title_line(LONG, 100));
        assert_eq!(allocations, 1);
        drop(title);
        let (path, allocations) = count_allocations(|| path_footer(Cow::Borrowed(LONG), 100));
        assert_eq!(allocations, 1);
        drop(path);

        let title = with_refused_next(|| title_line(LONG, 100));
        assert!(!content(&title).is_empty());
        assert!(!content(&title).ends_with(ELLIPSIS));

        let path = with_refused_next(|| path_footer(Cow::Borrowed(LONG), 100));
        assert!(!content(&path).is_empty());
        assert!(!content(&path).starts_with(ELLIPSIS));
    }
}
