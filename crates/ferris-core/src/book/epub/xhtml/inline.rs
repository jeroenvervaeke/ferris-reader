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

/// Deepest inline nesting tracked. Past this, opens are counted but their style
/// isn't applied (the stack is full) — a bound against pathological markup, far
/// above real prose. Every inline element occupies a slot now (not just the
/// emphasis ones), so this sits well above the old emphasis-only depth.
const MAX_DEPTH: usize = 32;

/// The inline style a *semantic* element switches on, or `None` for an element
/// this pass gives no emphasis of its own (a `<span>`, `<a>`, or unknown tag —
/// which may still gain emphasis from CSS, resolved separately). Case-insensitive.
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

/// Whether `name` is a void element — one that never has a close tag, so it must
/// not open a span the stack would wait to pop. `<br>`/`<hr>` are handled as
/// structure elsewhere; the rest are inline voids that could otherwise unbalance
/// the stack (an `<img>` written without a self-closing slash).
#[must_use]
pub fn is_void(name: &str) -> bool {
    const VOID: &[&str] = &[
        "br", "hr", "img", "wbr", "area", "base", "col", "embed", "input", "link", "meta", "param",
        "source", "track",
    ];
    VOID.iter().any(|k| name.eq_ignore_ascii_case(k))
}

/// The stack of currently-open inline **elements** — one slot per open element,
/// carrying the emphasis it contributes ([`InlineStyle::PLAIN`] for an
/// unemphasised wrapper like a bare `<span>`). The active style is the union of
/// the stack, so `<b><span class="i">x</span></b>` yields bold+italic on `x`.
///
/// Tracking *every* inline element (not only emphasis ones) is what keeps
/// `<span class="i"><span>plain</span> more</span>` correct: the inner plain
/// `</span>` pops the plain slot, not the outer italic one. A block boundary
/// [`clear`]s the stack so an unclosed element cannot bleed into the next block.
///
/// [`clear`]: StyleStack::clear
#[derive(Default)]
pub struct StyleStack {
    stack: heapless::Vec<InlineStyle, MAX_DEPTH>,
    /// Opens dropped because the stack was full; their closes are swallowed too,
    /// so markup nested past [`MAX_DEPTH`] stays balanced instead of over-popping
    /// a real span.
    overflow: u32,
}

impl StyleStack {
    /// The active style: the union of every open element's emphasis.
    #[must_use]
    pub fn current(&self) -> InlineStyle {
        self.stack
            .iter()
            .fold(InlineStyle::PLAIN, |acc, &s| acc.with(s))
    }

    /// Open an inline element carrying `style`. If the stack is full the open is
    /// counted as overflow (its style not applied) rather than growing unbounded.
    pub fn open(&mut self, style: InlineStyle) {
        if self.stack.push(style).is_err() {
            self.overflow = self.overflow.saturating_add(1);
        }
    }

    /// Close the most recently-opened element. An overflowed open is swallowed
    /// first (keeping the pairing balanced); a close with nothing open (malformed
    /// markup) is ignored.
    pub fn close(&mut self) {
        if self.overflow > 0 {
            self.overflow -= 1;
            return;
        }
        self.stack.pop();
    }

    /// Drop every open element — called at a block boundary so emphasis never
    /// crosses paragraphs.
    pub fn clear(&mut self) {
        self.stack.clear();
        self.overflow = 0;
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
    fn nested_styles_union_and_close_in_reverse() {
        let mut s = StyleStack::default();
        assert_eq!(s.current(), InlineStyle::PLAIN);
        s.open(InlineStyle::BOLD);
        s.open(InlineStyle::ITALIC);
        assert_eq!(
            s.current(),
            InlineStyle::BOLD.with(InlineStyle::ITALIC),
            "nested emphasis combines"
        );
        s.close();
        assert_eq!(s.current(), InlineStyle::BOLD);
        s.close();
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }

    #[test]
    fn a_plain_element_nested_in_an_emphasised_one_pops_its_own_slot() {
        // `<i><span>x</span> more</i>`: the inner plain `</span>` must pop the
        // plain slot, leaving italic in force — not pop the italic early.
        let mut s = StyleStack::default();
        s.open(InlineStyle::ITALIC); // <i>
        s.open(InlineStyle::PLAIN); // <span>
        assert_eq!(s.current(), InlineStyle::ITALIC);
        s.close(); // </span>
        assert_eq!(
            s.current(),
            InlineStyle::ITALIC,
            "italic survives the inner close"
        );
        s.close(); // </i>
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }

    #[test]
    fn an_unmatched_close_is_ignored() {
        let mut s = StyleStack::default();
        s.close(); // nothing open
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }

    #[test]
    fn overflow_opens_stay_balanced_with_their_closes() {
        // Open past the cap, then close the same number: the real spans below the
        // cap must be intact (no over-pop from the overflowed opens).
        let mut s = StyleStack::default();
        s.open(InlineStyle::BOLD);
        for _ in 0..MAX_DEPTH + 5 {
            s.open(InlineStyle::ITALIC);
        }
        for _ in 0..MAX_DEPTH + 5 {
            s.close();
        }
        assert_eq!(
            s.current(),
            InlineStyle::BOLD,
            "the pre-overflow span survives"
        );
        s.close();
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }

    #[test]
    fn void_elements_are_recognised() {
        assert!(is_void("img"));
        assert!(is_void("BR"));
        assert!(is_void("wbr"));
        assert!(!is_void("span"));
        assert!(!is_void("em"));
    }

    #[test]
    fn clear_drops_unclosed_spans() {
        let mut s = StyleStack::default();
        s.open(InlineStyle::BOLD);
        s.clear();
        assert_eq!(s.current(), InlineStyle::PLAIN);
    }
}
