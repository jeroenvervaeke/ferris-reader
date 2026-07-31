//! The XHTML lexer: scan a `<…>` tag or `&…;` entity at the front of a slice
//! and report the *raw* token — an element name plus open/close, or "ignore" —
//! without allocating and without deciding what the tag *means*. Turning a tag
//! name into block structure or inline styling is the job of the two extractors
//! ([`super::structure`], [`super::inline`]); the streaming assembly that routes
//! between them lives in the parent [`super`] module.

/// Whether an element tag opens, closes, or immediately ends an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    Open,
    Close,
    Empty,
}

impl TagKind {
    #[must_use]
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Open)
    }

    #[must_use]
    pub const fn is_close(self) -> bool {
        matches!(self, Self::Close)
    }
}

/// A lexed `<…>` tag, before any meaning is attached to its name.
pub enum RawTag<'a> {
    /// An element start or close tag, with its name (`p`, `h2`, `em`, `br`), the
    /// raw attribute text after the name (`class="i" style="…"`, empty for a
    /// close tag), and its [`TagKind`]. The attributes let the styling pass
    /// resolve CSS class / inline emphasis (see [`super::super::css`]);
    /// [`TagKind::Empty`] keeps the emphasis stack balanced.
    Element {
        name: &'a str,
        attrs: &'a str,
        kind: TagKind,
    },
    /// Comment, doctype, processing instruction, or `<?xml …?>`: contributes
    /// nothing and is dropped whole.
    Ignore,
}

/// Lex the tag starting at `s[0] == '<'`. Returns how many bytes it spans and
/// the raw token, or `None` when the tag is not yet complete and `is_final` is
/// false (the caller then carries it to the next chunk).
pub fn tag_span(s: &str, is_final: bool) -> Option<(usize, RawTag<'_>)> {
    // Comment: <!-- … --> (may legally contain '>').
    if s.starts_with("<!--") {
        return match s.find("-->") {
            Some(i) => Some((i + 3, RawTag::Ignore)),
            None if is_final => Some((s.len(), RawTag::Ignore)),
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
            Some(gt) => Some((gt + 1, RawTag::Ignore)),
            None if is_final => Some((s.len(), RawTag::Ignore)),
            None => None,
        };
    }
    let (end, body_end) = match s.find('>') {
        Some(gt) => (gt + 1, gt),
        None if is_final => (s.len(), s.len()),
        None => return None, // element tag not closed yet
    };
    // `1` and `body_end` are char boundaries (`s[0]` is `<`, `body_end` is a
    // `find('>')` index), so this is a total slice; `.get` keeps it panic-free.
    let inner = s.get(1..body_end).unwrap_or("");
    let closing = inner.starts_with('/');
    // Name is the leading run of ASCII letters/digits after any `/`; the rest is
    // the attribute text, ending in a `/` for a self-closing tag.
    let after_slash = inner.strip_prefix('/').unwrap_or(inner);
    let name_end = after_slash
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(after_slash.len());
    let (name, attrs) = after_slash
        .split_at_checked(name_end)
        .unwrap_or((after_slash, ""));
    // Self-closing (`<br/>`, `<img … />`): a trailing `/` that closes the tag,
    // not one buried in an unquoted value like `<a href=http://x/>`. So it only
    // counts when the `/` follows the name, whitespace, or a closed quote — the
    // only places a real self-close marker sits — never an unquoted value char.
    let empty = attrs
        .trim_end()
        .strip_suffix('/')
        .is_some_and(|before| before.is_empty() || before.ends_with(['"', '\'', ' ', '\t']));
    let kind = if closing {
        TagKind::Close
    } else if empty {
        TagKind::Empty
    } else {
        TagKind::Open
    };
    Some((end, RawTag::Element { name, attrs, kind }))
}

/// Decode the entity at `s[0] == '&'`. Returns the bytes consumed and the
/// decoded char (`None` = keep the literal text), or `None` when the entity is
/// not yet complete and `is_final` is false. Bounded scan for the `;` so a bare
/// `&` in prose costs O(1).
pub fn entity_span(s: &str, is_final: bool) -> Option<(usize, Option<char>)> {
    // Bound the `;` scan to ~12 bytes, backed off to a char boundary — a `&`
    // followed within that window by a multi-byte char (e.g. `&gt; …` in real
    // XML-in-prose) would otherwise slice mid-char and panic. Entity syntax is
    // ASCII, so a valid `&…;` still fits before any such char.
    let mut limit = 12.min(s.len());
    while limit > 0 && !s.is_char_boundary(limit) {
        limit -= 1;
    }
    // `limit` is a char boundary `<= s.len()`, so `.get` yields the window.
    let window = s.get(..limit).unwrap_or("");
    let Some(semi) = window.find(';') else {
        // No terminator in range. If we scanned every byte we have and more may
        // follow, wait; otherwise it is not an entity — a literal `&`.
        return if window.len() == s.len() && !is_final {
            None
        } else {
            Some((1, None))
        };
    };
    // `1` and `semi` (a `find(';')` index into `s`) are char boundaries.
    let body = s.get(1..semi).unwrap_or("");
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

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(source: &str) -> TagKind {
        let (_, RawTag::Element { kind, .. }) = tag_span(source, true).expect("complete element")
        else {
            panic!("not an element");
        };
        kind
    }

    #[test]
    fn element_syntax_has_one_exclusive_kind() {
        assert_eq!(
            core::mem::size_of::<TagKind>(),
            core::mem::size_of::<bool>()
        );
        assert_eq!(kind("<p>"), TagKind::Open);
        assert_eq!(kind("</p>"), TagKind::Close);
        assert_eq!(kind("<br/>"), TagKind::Empty);
        assert_eq!(kind("<img src='cover.jpg' />"), TagKind::Empty);
        assert_eq!(kind("</p/>"), TagKind::Close);
        assert_eq!(kind("<a href=http://example.test/>"), TagKind::Open);
    }
}
