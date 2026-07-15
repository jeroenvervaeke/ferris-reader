//! Text lines: the base single-line text widgets and the note/footer
//! conveniences built on them.

use alloc::borrow::Cow;
use alloc::string::String;

use embedded_graphics::pixelcolor::BinaryColor;

use crate::layout::Widget;
use crate::typography::{text_width, Align, Font, Weight};

/// A centered helper sentence (medium font) — e.g. an empty-list message or a
/// wizard prompt. Placed wherever the caller stacks it.
#[must_use]
pub fn note(message: &str) -> Widget<'static> {
    text(
        Cow::Owned(String::from(message)),
        Font::Medium,
        Align::Center,
    )
}

/// Centered small print, for a hint line above the sheet.
#[must_use]
pub fn footer_hint(message: &str) -> Widget<'static> {
    text(
        Cow::Owned(String::from(message)),
        Font::Small,
        Align::Center,
    )
}

/// A file path as centered small print, left-truncated with `...` so the deepest
/// path segment stays visible. `content_w` is the width it lays out into.
#[must_use]
pub fn path_footer(path: &str, content_w: u32) -> Widget<'static> {
    let mut line = String::from(path);
    if text_width(Font::Small, Weight::Regular, path) > content_w {
        line = String::from("...");
        for (i, _) in path.char_indices().skip(1) {
            let mut out = String::from("...");
            // `i` is a char boundary from `char_indices`, so this slice is valid.
            out.push_str(path.get(i..).unwrap_or(""));
            if text_width(Font::Small, Weight::Regular, &out) <= content_w {
                line = out;
                break;
            }
        }
    }
    text(Cow::Owned(line), Font::Small, Align::Center)
}

/// A single line of text in `font`/`align`, normal ink.
#[must_use]
pub fn text(content: Cow<'_, str>, font: Font, align: Align) -> Widget<'_> {
    colored(content, font, align, BinaryColor::On)
}

/// A single line of text in `font`/`align` with an explicit ink color.
#[must_use]
pub fn colored(content: Cow<'_, str>, font: Font, align: Align, color: BinaryColor) -> Widget<'_> {
    Widget::Text {
        text: content,
        font,
        weight: Weight::Regular,
        align,
        color,
    }
}
