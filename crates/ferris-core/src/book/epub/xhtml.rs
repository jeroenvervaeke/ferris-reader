//! XHTML → plain text: turn EPUB content documents into the flowing text the
//! reader paginates.
//!
//! This is deliberately *not* a DOM or an XML parser — the reader only needs
//! readable prose, so this is a single streaming pass that keeps text, turns
//! block-level elements into paragraph breaks, drops every tag and the whole
//! contents of `<head>`/`<script>`/`<style>`, and decodes character entities.
//! Pure: text in, text out — no storage, no zip, no rendering.
//!
//! It is **streaming** ([`Stripper`]) so the cache builder can feed it a
//! bounded window of freshly-inflated bytes at a time and never hold a whole
//! chapter in RAM (chapters reach 140 KB on the ~380 KB device). A token split
//! across two chunks (`<sp` … `an>`) is carried to the next `push`. A caller
//! with a whole document already in memory just calls `push` once then
//! `finish`.
//!
//! The output's whitespace is normalised the way a browser collapses it: any
//! run of source whitespace becomes a single space, and structure comes only
//! from block-element boundaries (`\n\n` between paragraphs, `\n` for a
//! `<br>`). That matches what the paginator (`wrap_page`) already expects from
//! a `.txt` file, which is exactly what the EPUB cache becomes.

use alloc::string::String;

/// A streaming XHTML-to-text converter. Feed it chunks with [`push`] and end
/// with [`finish`]; decoded text is appended to the caller's buffer.
///
/// [`push`]: Stripper::push
/// [`finish`]: Stripper::finish
#[derive(Default)]
pub struct Stripper {
    /// `Some` while inside an element whose text content is dropped.
    skip: Option<SkipKind>,
    pending: Pending,
    /// Input carried from a previous `push` that ended mid-token.
    carry: String,
}

impl Stripper {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk of XHTML, appending decoded text to `out`. A tag or
    /// entity cut by the chunk boundary is buffered until the next `push`.
    pub fn push(&mut self, chunk: &str, out: &mut String) {
        self.carry.push_str(chunk);
        let buf = core::mem::take(&mut self.carry);
        let consumed = self.run(&buf, out, false);
        // Keep the unconsumed tail (an incomplete token) for next time.
        self.carry = buf[consumed..].into();
        // An unterminated `<`/`&` (never-closing tag, binary junk) must not
        // grow the carry without bound: past the cap, emit it as literal text.
        if self.carry.len() > MAX_CARRY {
            let stuck = core::mem::take(&mut self.carry);
            if self.skip.is_none() {
                self.pending.push_text(&stuck, out);
            }
        }
    }

    /// Flush any buffered input at end of document; a still-incomplete token is
    /// treated as complete (best effort on a truncated document).
    pub fn finish(&mut self, out: &mut String) {
        let buf = core::mem::take(&mut self.carry);
        self.run(&buf, out, true);
    }

    /// Process `s`, returning the number of bytes consumed. With `is_final`
    /// false, stop before a token not yet fully present so the caller can carry
    /// it; with `is_final` true, consume everything.
    fn run(&mut self, s: &str, out: &mut String, is_final: bool) -> usize {
        let mut rest = s;
        let mut consumed = 0;
        while !rest.is_empty() {
            let next = rest.find(['<', '&']).unwrap_or(rest.len());
            if next > 0 {
                if self.skip.is_none() {
                    self.pending.push_text(&rest[..next], out);
                }
                consumed += next;
                rest = &rest[next..];
                continue;
            }
            let span = if rest.as_bytes()[0] == b'<' {
                match tag_span(rest, is_final) {
                    Some((len, tag)) => {
                        apply_tag(tag, &mut self.skip, &mut self.pending);
                        len
                    }
                    None => break, // incomplete tag: wait for more input
                }
            } else {
                match entity_span(rest, is_final) {
                    Some((len, decoded)) => {
                        if self.skip.is_none() {
                            match decoded {
                                Some(ch) => self.pending.push_char(ch, out),
                                None => self.pending.push_text(&rest[..len], out),
                            }
                        }
                        len
                    }
                    None => break, // incomplete entity: wait for more input
                }
            };
            consumed += span;
            rest = &rest[span..];
        }
        consumed
    }
}

/// Longest input tail buffered while waiting for a token to close. A real tag
/// or entity is far shorter; the cap only bounds memory against malformed
/// input with a never-closing `<` or `&`.
const MAX_CARRY: usize = 8192;

/// The three elements whose text content is markup/metadata, not prose.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SkipKind {
    Head,
    Script,
    Style,
}

impl SkipKind {
    fn name(self) -> &'static str {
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

/// The markup constructs this pass distinguishes; everything else is either
/// inline (dropped, no break) or plain text.
enum Tag<'a> {
    /// Start of an element whose content is dropped (`head`/`script`/`style`).
    SkipOpen(SkipKind),
    /// Close tag; carries the name so a `SkipOpen` can be matched.
    Close(&'a str),
    /// A block-level boundary (`<p>`, `</div>`, `<h2>`, `<li>`, …).
    Block,
    /// A `<br>`: a single hard line break.
    LineBreak,
    /// Inline element, comment, doctype, or `<?xml …?>`: contributes nothing.
    Ignore,
}

/// Accumulates output, collapsing whitespace and coalescing breaks so
/// leading/trailing blank space never reaches the page. A pending break wins
/// over a pending space, and breaks cap at two newlines (one blank line).
#[derive(Default)]
struct Pending {
    space: bool,
    newlines: u8,
    /// Nothing visible emitted yet — leading breaks/spaces are swallowed.
    started: bool,
}

impl Pending {
    fn push_text(&mut self, text: &str, out: &mut String) {
        for ch in text.chars() {
            self.push_char(ch, out);
        }
    }

    fn push_char(&mut self, ch: char, out: &mut String) {
        if ch.is_whitespace() {
            if self.newlines == 0 {
                self.space = true;
            }
        } else {
            self.flush(out);
            out.push(ch);
            self.started = true;
        }
    }

    /// Request a paragraph break (`lines` newlines, capped at 2).
    fn request_break(&mut self, lines: u8) {
        self.newlines = self.newlines.max(lines);
    }

    fn flush(&mut self, out: &mut String) {
        if self.newlines > 0 {
            if self.started {
                for _ in 0..self.newlines.min(2) {
                    out.push('\n');
                }
            }
        } else if self.space && self.started {
            out.push(' ');
        }
        self.space = false;
        self.newlines = 0;
    }
}

fn apply_tag(tag: Tag, skip: &mut Option<SkipKind>, pending: &mut Pending) {
    // Inside a skipped element only its own close tag matters.
    if let Some(open) = *skip {
        if let Tag::Close(name) = tag {
            if name.eq_ignore_ascii_case(open.name()) {
                *skip = None;
            }
        }
        return;
    }
    match tag {
        Tag::SkipOpen(kind) => *skip = Some(kind),
        // Both a block open and a block close request the break (`classify`
        // maps closing block names to `Block` too), coalesced by the writer, so
        // a block is always separated from its neighbours.
        Tag::Block => pending.request_break(2),
        Tag::LineBreak => pending.request_break(1),
        Tag::Close(_) | Tag::Ignore => {}
    }
}

/// Classify the tag starting at `s[0] == '<'`. Returns how many bytes it spans
/// and its meaning, or `None` when the tag is not yet complete and `is_final`
/// is false (the caller then carries it to the next chunk).
fn tag_span(s: &str, is_final: bool) -> Option<(usize, Tag<'_>)> {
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

/// The element name at the start of a tag body (after any leading `/`),
/// bounded to ASCII letters/digits — `p`, `h2`, `br`, `div`.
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
    if name.eq_ignore_ascii_case("br") {
        return Tag::LineBreak;
    }
    if is_block(name) {
        return Tag::Block;
    }
    if closing {
        Tag::Close(name)
    } else {
        Tag::Ignore
    }
}

/// Block-level elements: their boundaries become paragraph breaks. Both open
/// and close map to a break (coalesced), so a block is always separated from
/// its neighbours regardless of which side carries text.
fn is_block(name: &str) -> bool {
    const BLOCK: &[&str] = &[
        "p",
        "div",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "li",
        "ul",
        "ol",
        "dl",
        "dd",
        "dt",
        "blockquote",
        "pre",
        "hr",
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

/// Decode the entity at `s[0] == '&'`. Returns the bytes consumed and the
/// decoded char (`None` = keep the literal text), or `None` when the entity is
/// not yet complete and `is_final` is false. Bounded scan for the `;` so a bare
/// `&` in prose costs O(1).
fn entity_span(s: &str, is_final: bool) -> Option<(usize, Option<char>)> {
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

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;

    use super::*;

    /// Whole-document convenience: drive the streaming stripper to completion on
    /// one input, the way a caller with the document already in memory would.
    fn to_text(input: &str) -> String {
        let mut stripper = Stripper::new();
        let mut out = String::new();
        stripper.push(input, &mut out);
        stripper.finish(&mut out);
        out
    }

    #[test]
    fn drops_tags_and_keeps_text() {
        assert_eq!(to_text("<p>Hello <em>world</em>.</p>"), "Hello world.");
    }

    #[test]
    fn separates_paragraphs_with_a_blank_line() {
        assert_eq!(
            to_text("<p>First para.</p><p>Second para.</p>"),
            "First para.\n\nSecond para."
        );
    }

    #[test]
    fn br_is_a_single_line_break() {
        assert_eq!(to_text("line one<br/>line two"), "line one\nline two");
    }

    #[test]
    fn collapses_source_whitespace_to_single_spaces() {
        assert_eq!(
            to_text("<p>lots\n   of\t\twhitespace</p>"),
            "lots of whitespace"
        );
    }

    #[test]
    fn drops_head_script_and_style_content() {
        let html = "<html><head><title>T</title><style>p{color:red}</style>\
            </head><body><script>alert(1)</script><p>Body only.</p></body></html>";
        assert_eq!(to_text(html), "Body only.");
    }

    #[test]
    fn decodes_named_and_numeric_entities() {
        let html = "<p>Tom &amp; Jerry &#8212; &#x2018;hi&#x2019; &lt;3</p>";
        assert_eq!(to_text(html), "Tom & Jerry \u{2014} \u{2018}hi\u{2019} <3");
    }

    #[test]
    fn unknown_entity_is_left_literal() {
        assert_eq!(to_text("a &frobnicate; b"), "a &frobnicate; b");
        assert_eq!(to_text("bare & ampersand"), "bare & ampersand");
    }

    #[test]
    fn skips_comments_doctype_and_pi() {
        let html = "<?xml version=\"1.0\"?><!DOCTYPE html><!-- a > b comment -->\
            <p>Visible.</p>";
        assert_eq!(to_text(html), "Visible.");
    }

    #[test]
    fn headings_and_list_items_break_as_paragraphs() {
        assert_eq!(
            to_text("<h1>Title</h1><ul><li>one</li><li>two</li></ul>"),
            "Title\n\none\n\ntwo"
        );
    }

    #[test]
    fn leading_and_trailing_whitespace_is_trimmed() {
        assert_eq!(
            to_text("\n\n  <p>  centered content  </p>  \n"),
            "centered content"
        );
    }

    #[test]
    fn empty_or_markup_only_yields_empty_string() {
        assert_eq!(to_text(""), "");
        assert_eq!(to_text("<html><head></head><body></body></html>"), "");
    }

    #[test]
    fn unterminated_tag_or_entity_does_not_panic() {
        // A document truncated mid-token still terminates cleanly: a dangling
        // tag contributes nothing, a dangling entity is kept as literal text.
        assert_eq!(to_text("<p>text<span"), "text");
        assert_eq!(to_text("text &#x"), "text &#x");
    }

    /// Feed the document one byte at a time: a token split across every
    /// possible boundary must still decode identically to the one-shot path.
    #[test]
    fn streaming_byte_by_byte_matches_whole() {
        let html = "<h1>Ch. 1</h1><p>Tom &amp; Jerry ran<br/>away &#8212; fast.</p>";
        let mut stripper = Stripper::new();
        let mut out = String::new();
        for ch in html.chars() {
            let mut buf = [0u8; 4];
            stripper.push(ch.encode_utf8(&mut buf), &mut out);
        }
        stripper.finish(&mut out);
        assert_eq!(out, to_text(html));
        assert_eq!(out, "Ch. 1\n\nTom & Jerry ran\naway \u{2014} fast.");
    }

    /// A tag and an entity split across a two-chunk boundary are carried, not
    /// corrupted.
    #[test]
    fn token_split_across_two_chunks_is_carried() {
        let mut stripper = Stripper::new();
        let mut out = String::new();
        stripper.push("<p>a &amp", &mut out); // entity split here
        stripper.push("; b</p", &mut out); // and the closing tag split here
        stripper.push(">", &mut out);
        stripper.finish(&mut out);
        assert_eq!(out, "a & b");
    }
}
