//! Recent-book hero used by Home.

use alloc::borrow::Cow;

use crate::book::image::BandImage;
use crate::layout::{book_preview_text_width, Widget};
use crate::render::ImageData;
use crate::typography::{char_width, Font, Slant, Weight};

use super::text::fit_prefix;

const HEIGHT: u32 = 240;

#[must_use]
pub fn book_preview<'a>(
    title: &'a str,
    author: &'a str,
    cover: Option<&'a BandImage>,
    selected: bool,
    content_width: u32,
) -> Widget<'a> {
    let text_width = book_preview_text_width(content_width);
    let title = title_lines(title, text_width);
    let author = fit_prefix(Cow::Borrowed(author), Font::Body, text_width);
    let (cover_id, cover_w, cover_h, cover) = cover.map_or((0, 2, 3, None), |cover| {
        (
            0,
            u32::from(cover.width()),
            u32::from(cover.height()),
            Some(ImageData::Banded(cover)),
        )
    });
    Widget::BookPreview {
        title,
        author,
        cover_id,
        cover_w,
        cover_h,
        cover,
        selected,
        height: HEIGHT,
    }
}

fn title_lines(title: &str, width: u32) -> [Cow<'_, str>; 2] {
    let mut used: u32 = 0;
    let mut end = title.len();
    let mut last_space = None;
    for (index, ch) in title.char_indices() {
        let next = used.saturating_add(char_width(Font::Heading, Weight::Bold, Slant::Regular, ch));
        if next > width {
            end = last_space.unwrap_or(index);
            break;
        }
        used = next;
        if ch.is_whitespace() {
            last_space = Some(index);
        }
    }
    let first = title.get(..end).unwrap_or(title).trim_end();
    let rest = title.get(end..).unwrap_or("").trim_start();
    [
        Cow::Borrowed(first),
        fit_prefix(Cow::Borrowed(rest), Font::Heading, width),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_use_two_bounded_lines() {
        let lines = title_lines(
            "A deliberately long title that needs a second line and then truncation",
            150,
        );
        assert!(!lines[0].is_empty());
        assert!(!lines[1].is_empty());
        for line in &lines {
            assert!(crate::typography::text_width(Font::Heading, Weight::Bold, line) <= 150);
        }
    }
}
