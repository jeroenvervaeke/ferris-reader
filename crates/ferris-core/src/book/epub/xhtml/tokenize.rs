//! The XHTML lexer: scan a `<…>` tag or `&…;` entity at the front of a slice
//! and report the *raw* token — an element name plus open/close, or "ignore" —
//! without allocating and without deciding what the tag *means*. Turning a tag
//! name into block structure or inline styling is the job of the two extractors
//! ([`super::structure`], [`super::inline`]); the streaming assembly that routes
//! between them lives in the parent [`super`] module.

/// A lexed `<…>` tag, before any meaning is attached to its name.
pub enum RawTag<'a> {
    /// An element start or close tag, with its name (`p`, `h2`, `em`, `br`).
    Element { name: &'a str, closing: bool },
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
    let inner = &s[1..body_end];
    let closing = inner.starts_with('/');
    Some((
        end,
        RawTag::Element {
            name: tag_name(inner),
            closing,
        },
    ))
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
