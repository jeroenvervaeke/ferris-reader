//! Borrowed blockquote line: semantic reader content with shared quote geometry.

use alloc::borrow::Cow;

use crate::layout::Widget;
use crate::typography::Font;

/// A plain blockquote line. `text` stays borrowed from the pager's reused page
/// buffer; the layout pass adds the inset and grouped bars without copying it.
pub fn quote_line<'a>(text: Cow<'a, str>, font: Font, depth: u8) -> Widget<'a> {
    Widget::QuoteLine { text, font, depth }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Element;
    use crate::ui::widgets::test_util::lay;

    #[test]
    fn quote_line_keeps_text_borrowed_and_groups_nested_bars() {
        let widget = quote_line(Cow::Borrowed("quoted"), Font::Body, 2);
        assert!(matches!(
            &widget,
            Widget::QuoteLine {
                text: Cow::Borrowed("quoted"),
                depth: 2,
                ..
            }
        ));

        let elements = lay(widget);
        assert!(matches!(
            elements.as_slice(),
            [
                Element::QuoteBars { count: 2, .. },
                Element::Text { text, .. }
            ] if text == "quoted"
        ));
    }
}
