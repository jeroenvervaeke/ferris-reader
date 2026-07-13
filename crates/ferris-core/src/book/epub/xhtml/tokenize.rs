//! The XHTML lexer: scan a `<…>` tag or `&…;` entity at the front of a slice
//! and report what it means, without allocating. The streaming block assembly
//! that consumes these tokens lives in the parent [`super`] module.

use super::{BlockKind, SkipKind};

/// The markup constructs this pass distinguishes; everything else is either
/// inline (dropped, no break) or plain text.
pub enum Tag<'a> {
    /// Start of an element whose content is dropped (`head`/`script`/`style`).
    SkipOpen(SkipKind),
    /// Close tag; carries the name so a `SkipOpen` can be matched.
    Close(&'a str),
    /// A block-level boundary (`<p>`, `</div>`, `<h2>`, `<li>`, …); the kind is
    /// the block that *starts* after it.
    Block(BlockKind),
    /// An `<hr>`: a horizontal rule.
    Rule,
    /// A `<br>`: a single hard line break.
    LineBreak,
    /// Inline element, comment, doctype, or `<?xml …?>`: contributes nothing.
    Ignore,
}

/// Classify the tag starting at `s[0] == '<'`. Returns how many bytes it spans
/// and its meaning, or `None` when the tag is not yet complete and `is_final`
/// is false (the caller then carries it to the next chunk).
pub fn tag_span(s: &str, is_final: bool) -> Option<(usize, Tag<'_>)> {
    // Comment: <!-- … --> (may legally contain '>').
    if s.starts_with("<!--") {
        return match s.find("-->") {
            Some(i) => Some((i + 3, Tag::Ignore)),
            None if is_final => Some((s.len(), Tag::Ignore)),
            None => None,
        };
    }
    // A `<!` or `<?` we can't yet tell is a comment must wait for more bytes.
    if !is_final && (s == "<" || s == "<!" || s.starts_with("<!-") && s.len() < 4) {
        return None;
    }
    // Doctype / processing instruction / CDATA: skip to '>'.
    if matches!(s.as_bytes().get(1), Some(b'!') | Some(b'?')) {
        return match s.find('>') {
            Some(gt) => Some((gt + 1, Tag::Ignore)),
            None if is_final => Some((s.len(), Tag::Ignore)),
            None => None,
        };
    }
    let (end, body_end) = match s.find('>') {
        Some(gt) => (gt + 1, gt),
        None if is_final => (s.len(), s.len()),
        None => return None, // element tag not closed yet
    };
    let inner = &s[1..body_end];
    let closing = inner.starts_with('/');
    Some((end, classify(tag_name(inner), closing)))
}

/// Decode the entity at `s[0] == '&'`. Returns the bytes consumed and the
/// decoded char (`None` = keep the literal text), or `None` when the entity is
/// not yet complete and `is_final` is false. Bounded scan for the `;` so a bare
/// `&` in prose costs O(1).
pub fn entity_span(s: &str, is_final: bool) -> Option<(usize, Option<char>)> {
    let window = &s[..12.min(s.len())];
    let Some(semi) = window.find(';') else {
        // No terminator in range. If we scanned every byte we have and more may
        // follow, wait; otherwise it is not an entity — a literal `&`.
        return if window.len() == s.len() && !is_final {
            None
        } else {
            Some((1, None))
        };
    };
    let body = &s[1..semi];
    let consumed = semi + 1;
    if let Some(num) = body.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => num.parse::<u32>().ok(),
        };
        return Some((consumed, code.and_then(char::from_u32)));
    }
    let decoded = match body {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        // Non-breaking space renders as an ordinary, wrappable space.
        "nbsp" => Some(' '),
        "mdash" => Some('\u{2014}'),
        "ndash" => Some('\u{2013}'),
        "hellip" => Some('\u{2026}'),
        "lsquo" => Some('\u{2018}'),
        "rsquo" => Some('\u{2019}'),
        "ldquo" => Some('\u{201c}'),
        "rdquo" => Some('\u{201d}'),
        _ => None,
    };
    Some((consumed, decoded))
}

/// The element name at the start of a tag body (after any leading `/`), bounded
/// to ASCII letters/digits — `p`, `h2`, `br`, `div`.
fn tag_name(inner: &str) -> &str {
    let inner = inner.strip_prefix('/').unwrap_or(inner);
    let end = inner
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(inner.len());
    &inner[..end]
}

fn classify(name: &str, closing: bool) -> Tag<'_> {
    if !closing {
        if let Some(kind) = SkipKind::from_name(name) {
            return Tag::SkipOpen(kind);
        }
    }
    if let Some(level) = heading_level(name) {
        // Opening a heading starts a Heading block; closing one ends it and the
        // following text falls back to a paragraph.
        return Tag::Block(if closing {
            BlockKind::Paragraph
        } else {
            BlockKind::Heading(level)
        });
    }
    if name.eq_ignore_ascii_case("br") {
        return Tag::LineBreak;
    }
    if name.eq_ignore_ascii_case("hr") {
        return if closing { Tag::Ignore } else { Tag::Rule };
    }
    if is_block(name) {
        return Tag::Block(BlockKind::Paragraph);
    }
    if closing {
        Tag::Close(name)
    } else {
        Tag::Ignore
    }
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
        "blockquote",
        "pre",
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
