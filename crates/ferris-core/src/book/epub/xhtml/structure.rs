//! The block-structure extractor: what an element name means for the *shape* of
//! the document — a paragraph/heading boundary, a rule, a hard break, or an
//! element whose whole content is dropped. This is the "structure" half of the
//! parse; the "styling" half (which inline runs an element switches on) lives
//! next door in [`super::inline`]. Neither allocates or holds state — they are
//! pure name → meaning tables the streaming [`super::BlockEmitter`] consults.

/// What an element tag does to the block structure. `NotStructural` means the
/// tag carries no block meaning — the emitter then asks [`super::inline`] whether
/// it is an inline-style tag, and otherwise ignores it.
pub enum Structure {
    /// Start of an element whose text content is markup/metadata, not prose
    /// (`head`/`script`/`style`) — dropped until its matching close.
    Skip(SkipKind),
    /// A block-level boundary (`<p>`, `</div>`, `<h2>`, `<li>`, …): the current
    /// block ends and the next one is of the carried [`BlockKind`].
    Block(BlockKind),
    /// An opening or closing `<blockquote>` boundary. The emitter owns the
    /// nesting depth because it spans child paragraphs.
    Quote(bool),
    /// An opening or closing `<pre>` boundary.
    Pre(bool),
    /// An `<hr>`: a horizontal rule.
    Rule,
    /// A `<br>`: a single hard line break within the current block.
    LineBreak,
    /// Not a structural element (inline, or unknown): no block meaning.
    NotStructural,
}

/// The kind of block a boundary starts.
#[derive(Clone, Copy)]
pub enum BlockKind {
    Paragraph,
    Pre,
    Heading(u8),
    Quote(u8),
    ListItem {
        marker: Option<crate::doc::ListMarker>,
        depth: u8,
    },
}

/// The three elements whose text content is markup/metadata, not prose.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SkipKind {
    Head,
    Script,
    Style,
}

impl SkipKind {
    pub fn name(self) -> &'static str {
        match self {
            SkipKind::Head => "head",
            SkipKind::Script => "script",
            SkipKind::Style => "style",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [SkipKind::Head, SkipKind::Script, SkipKind::Style]
            .into_iter()
            .find(|k| name.eq_ignore_ascii_case(k.name()))
    }
}

/// Classify an element `name` (with `closing` set for a `</…>` tag) into its
/// block-structure meaning.
pub fn classify(name: &str, closing: bool) -> Structure {
    if !closing {
        if let Some(kind) = SkipKind::from_name(name) {
            return Structure::Skip(kind);
        }
    }
    if let Some(level) = heading_level(name) {
        // Opening a heading starts a Heading block; closing one ends it and the
        // following text falls back to a paragraph.
        return Structure::Block(if closing {
            BlockKind::Paragraph
        } else {
            BlockKind::Heading(level)
        });
    }
    if name.eq_ignore_ascii_case("blockquote") {
        return Structure::Quote(closing);
    }
    if name.eq_ignore_ascii_case("pre") {
        return Structure::Pre(closing);
    }
    if name.eq_ignore_ascii_case("br") {
        return Structure::LineBreak;
    }
    if name.eq_ignore_ascii_case("hr") {
        return if closing {
            Structure::NotStructural
        } else {
            Structure::Rule
        };
    }
    if is_block(name) {
        return Structure::Block(BlockKind::Paragraph);
    }
    Structure::NotStructural
}

/// The heading level of an `h1`…`h6` element name, or `None` for any other name.
fn heading_level(name: &str) -> Option<u8> {
    let b = name.as_bytes();
    match b {
        [h, d] if h | 0x20 == b'h' && (b'1'..=b'6').contains(d) => Some(d - b'0'),
        _ => None,
    }
}

/// Block-level elements (excluding headings and `<hr>`, handled by [`classify`]
/// directly): their boundaries become paragraph breaks. Both open and close map
/// to a break, so a block is always separated from its neighbours regardless of
/// which side carries text.
fn is_block(name: &str) -> bool {
    const BLOCK: &[&str] = &[
        "p",
        "div",
        "li",
        "ul",
        "ol",
        "dl",
        "dd",
        "dt",
        "table",
        "tr",
        "section",
        "article",
        "header",
        "footer",
        "figure",
        "figcaption",
        "aside",
        "nav",
        "main",
        "body",
        "caption",
        "address",
    ];
    BLOCK.iter().any(|k| name.eq_ignore_ascii_case(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_open_a_heading_block_and_close_to_a_paragraph() {
        assert!(matches!(
            classify("h3", false),
            Structure::Block(BlockKind::Heading(3))
        ));
        assert!(matches!(
            classify("H1", false),
            Structure::Block(BlockKind::Heading(1))
        ));
        assert!(matches!(
            classify("h2", true),
            Structure::Block(BlockKind::Paragraph)
        ));
    }

    #[test]
    fn block_elements_break_on_both_open_and_close() {
        assert!(matches!(
            classify("p", false),
            Structure::Block(BlockKind::Paragraph)
        ));
        assert!(matches!(
            classify("div", true),
            Structure::Block(BlockKind::Paragraph)
        ));
    }

    #[test]
    fn blockquotes_keep_their_open_or_close_direction() {
        assert!(matches!(
            classify("blockquote", false),
            Structure::Quote(false)
        ));
        assert!(matches!(
            classify("BLOCKQUOTE", true),
            Structure::Quote(true)
        ));
    }

    #[test]
    fn pre_keeps_its_open_or_close_direction() {
        assert!(matches!(classify("pre", false), Structure::Pre(false)));
        assert!(matches!(classify("PRE", true), Structure::Pre(true)));
    }

    #[test]
    fn rule_and_break_and_skip_are_recognised() {
        assert!(matches!(classify("hr", false), Structure::Rule));
        assert!(matches!(classify("hr", true), Structure::NotStructural));
        assert!(matches!(classify("br", false), Structure::LineBreak));
        assert!(matches!(
            classify("style", false),
            Structure::Skip(SkipKind::Style)
        ));
        // A skip element only opens a skip; its close is not structural (the
        // emitter matches the close by name while inside the skip).
        assert!(matches!(classify("script", true), Structure::NotStructural));
    }

    #[test]
    fn inline_and_unknown_elements_are_not_structural() {
        assert!(matches!(classify("em", false), Structure::NotStructural));
        assert!(matches!(classify("span", true), Structure::NotStructural));
        assert!(matches!(
            classify("frobnicate", false),
            Structure::NotStructural
        ));
    }
}
