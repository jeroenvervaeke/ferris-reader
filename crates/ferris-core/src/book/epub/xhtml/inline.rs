//! The inline-style extractor: which emphasis an element switches on, and the
//! nesting stack that tracks it. This is the "styling" half of the parse — the
//! counterpart to the block-[`structure`](super::structure) half — so text
//! shape and text styling are decided by separate, pure tables.
//!
//! The result is an [`InlineStyle`] (bold / italic / code, combinable) attached
//! to each run of text the [`super::BlockEmitter`] emits. Rendering degrades what
//! the panel's font set can't show (there is no italic face today), but the true
//! style is preserved in the cache for a future face.

use crate::doc::InlineStyle;

/// Deepest inline nesting tracked. Past this, further opens are ignored (their
/// style just isn't applied) — a bound against pathological markup, far above any
/// real prose (`<b><i><code>…` is depth 3).
const MAX_DEPTH: usize = 16;

/// The inline style an element switches on while open, or `None` if the element
/// carries no styling this pass renders. Case-insensitive; applies to both the
/// open tag (push) and the close tag (pop).
#[must_use]
pub fn style_of(name: &str) -> Option<InlineStyle> {
    // Presentational and semantic emphasis are treated the same — the reader
    // renders emphasis, not the distinction between `<b>` and `<strong>`.
    const BOLD: &[&str] = &["b", "strong"];
    const ITALIC: &[&str] = &["i", "em", "cite", "dfn", "var"];
    const CODE: &[&str] = &["code", "tt", "kbd", "samp"];

    let is = |set: &[&str]| set.iter().any(|k| name.eq_ignore_ascii_case(k));
    if is(BOLD) {
        Some(InlineStyle::BOLD)
    } else if is(ITALIC) {
        Some(InlineStyle::ITALIC)
    } else if is(CODE) {
        Some(InlineStyle::CODE)
    } else {
        None
    }
}

/// The stack of currently-open inline styles. The active style is the union of
/// everything on the stack, so `<b><em>x</em></b>` yields bold+italic on `x`;
/// closing a tag pops its most recent open. A block boundary [`clear`]s it, so an
/// unclosed `<b>` cannot bleed emphasis into the next paragraph.
///
/// [`clear`]: StyleStack::clear
#[derive(Default)]
pub struct StyleStack {
    stack: heapless::Vec<InlineStyle, MAX_DEPTH>,
}

impl StyleStack {
    /// The active style: the union of every open span.
    #[must_use]
    pub fn current(&self) -> InlineStyle {
        self.stack
            .iter()
            .fold(InlineStyle::PLAIN, |acc, &s| acc.with(s))
    }

    /// Open an inline span. A push past [`MAX_DEPTH`] is dropped (its style is not
    /// applied) rather than growing without bound.
    pub fn push(&mut self, style: InlineStyle) {
        let _ = self.stack.push(style);
    }

    /// Close the most recently-opened span of `style`. A close with no matching
    /// open (malformed markup) is ignored.
    pub fn pop(&mut self, style: InlineStyle) {
        if let Some(i) = self.stack.iter().rposition(|&s| s == style) {
            self.stack.remove(i);
        }
    }

    /// Drop every open span — called at a block boundary so emphasis never
    /// crosses paragraphs.
    pub fn clear(&mut self) {
        self.stack.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_presentational_and_semantic_emphasis_to_one_style() {
        assert_eq!(style_of("b"), Some(InlineStyle::BOLD));
        assert_eq!(style_of("strong"), Some(InlineStyle::BOLD));
        assert_eq!(style_of("EM"), Some(InlineStyle::ITALIC));
        assert_eq!(style_of("i"), Some(InlineStyle::ITALIC));
        assert_eq!(style_of("code"), Some(InlineStyle::CODE));
        assert_eq!(style_of("span"), None);
        assert_eq!(style_of("p"), None);
    }

    #[test]
    fn nested_styles_union_and_pop_in_reverse() {
        let mut s = StyleStack::default();
        assert_eq!(s.current(), InlineStyle::PLAIN);
        s.push(InlineStyle::BOLD);
        s.push(InlineStyle::ITALIC);
        assert_eq!(
            s.current(),
            InlineStyle::BOLD.with(InlineStyle::ITALIC),
            "nested emphasis combines"
        );
        s.pop(InlineStyle::ITALIC);
        assert_eq!(s.current(), InlineStyle::BOLD);
        s.pop(InlineStyle::BOLD);
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }

    #[test]
    fn an_unmatched_close_is_ignored() {
        let mut s = StyleStack::default();
        s.pop(InlineStyle::BOLD); // never opened
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }

    #[test]
    fn clear_drops_unclosed_spans() {
        let mut s = StyleStack::default();
        s.push(InlineStyle::BOLD);
        s.clear();
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }
}
