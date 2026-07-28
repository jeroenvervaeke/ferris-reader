//! Bounded Markdown-to-document adapter.
//!
//! It reads directly from the source file and emits the same borrowed block IR
//! as TXT/EPUB. Source byte offsets remain the canonical positions, so the
//! existing pager and progress store need no Markdown-specific state.

use alloc::string::String;

use ferris_hal::Storage;

use super::{Block, DocError, Document, InlineStyle, ListMarker, Read, Run, Text, MAX_RUNS};

pub struct MarkdownDocument {
    path: String,
}

impl MarkdownDocument {
    #[must_use]
    pub fn new(path: String) -> Self {
        Self { path }
    }
}

impl Document for MarkdownDocument {
    fn block_at<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
    ) -> Result<Option<Read<'b>>, DocError> {
        let mut source_at = at;
        loop {
            let n = storage.read_at(&self.path, source_at, buf)?;
            if n == 0 {
                return Ok(None);
            }
            let full = n == buf.len();
            let valid = super::text::valid_prefix(buf.get(..n).unwrap_or(&[]));
            let Some((start, end, consumed)) = first_nonblank_line(valid) else {
                // Invalid UTF-8 at the front has an empty valid prefix. Drop
                // one bad byte so hostile input cannot pin the pager forever.
                if valid.len() < n {
                    source_at = source_at.saturating_add(valid.len().saturating_add(1) as u64);
                    continue;
                }
                if !full {
                    return Ok(None);
                }
                source_at = source_at.saturating_add(valid.len() as u64);
                continue;
            };
            let next = source_at.saturating_add(consumed as u64);
            let line = valid.get(start..end).unwrap_or("");
            let trimmed = line.trim_start();

            if let Some(fence) = fence_marker(trimmed) {
                if let Some((code_start, code_end, fence_end)) =
                    fenced_body(valid, start, consumed, fence)
                {
                    let len = compact_range(buf, code_start, code_end);
                    let text = plain_prefix(buf, len);
                    return Ok(Some(Read {
                        block: Block::Pre(text),
                        next: source_at.saturating_add(fence_end as u64),
                        page_break_before: None,
                        ends_paragraph: true,
                    }));
                }
                // An oversized or unclosed fence still renders readably and
                // boundedly: this window is preformatted; later windows fall
                // back to ordinary readable text.
                let code_start = consumed.min(valid.len());
                let (code_end, next) = split_window(valid, code_start, source_at, full);
                let (from, to) = if code_start < code_end {
                    (code_start, code_end)
                } else {
                    (start, end)
                };
                let len = compact_range(buf, from, to);
                return Ok(Some(Read {
                    block: Block::Pre(plain_prefix(buf, len)),
                    next,
                    page_break_before: None,
                    ends_paragraph: !full,
                }));
            }

            let (kind, payload_start, payload_end) = classify_line(line, start, end);
            let continuation = full && consumed == valid.len();
            let ends_paragraph = !continuation && following_line_is_blank(valid, consumed);
            let len = compact_range(buf, payload_start, payload_end);
            let text = match kind {
                Kind::Pre => plain_prefix(buf, len),
                _ => styled_prefix(buf, len),
            };
            let block = match kind {
                Kind::Paragraph => Block::Paragraph(text),
                Kind::Heading(level) => Block::Heading { level, text },
                Kind::Quote(depth) => Block::Quote { depth, text },
                Kind::List(marker, depth) => Block::ListItem {
                    marker: Some(marker),
                    depth,
                    text,
                },
                Kind::Pre => Block::Pre(text),
                Kind::Rule => Block::Rule,
            };
            return Ok(Some(Read {
                block,
                next,
                page_break_before: None,
                ends_paragraph,
            }));
        }
    }

    fn jump_target(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        scratch: &mut [u8],
    ) -> Result<u64, DocError> {
        super::text::readable_jump_target(&self.path, at, storage, scratch)
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Paragraph,
    Heading(u8),
    Quote(u8),
    List(ListMarker, u8),
    Pre,
    Rule,
}

fn first_nonblank_line(s: &str) -> Option<(usize, usize, usize)> {
    let mut start = 0;
    while start < s.len() {
        let tail = s.get(start..)?;
        let line_len = tail.find('\n').unwrap_or(tail.len());
        let mut end = start.saturating_add(line_len);
        if s.as_bytes().get(end.wrapping_sub(1)) == Some(&b'\r') {
            end = end.saturating_sub(1);
        }
        let consumed = start
            .saturating_add(line_len)
            .saturating_add(usize::from(line_len < tail.len()));
        if !s.get(start..end).unwrap_or("").trim().is_empty() {
            return Some((start, end, consumed));
        }
        start = consumed;
    }
    None
}

fn classify_line(line: &str, base: usize, end: usize) -> (Kind, usize, usize) {
    let indent = line.len().saturating_sub(line.trim_start().len());
    let trimmed = line.trim_start();
    let lead = base.saturating_add(indent);

    if indent >= 4 {
        return (Kind::Pre, base.saturating_add(4), end);
    }
    if line.starts_with('\t') {
        return (Kind::Pre, base.saturating_add(1), end);
    }
    if is_rule(trimmed) {
        return (Kind::Rule, end, end);
    }
    let hashes = trimmed.bytes().take_while(|b| *b == b'#').count().min(6);
    if hashes > 0
        && trimmed
            .as_bytes()
            .get(hashes)
            .is_some_and(u8::is_ascii_whitespace)
    {
        let from = lead.saturating_add(hashes).saturating_add(1);
        let to = trim_heading_end(line, base, end);
        return (Kind::Heading(hashes as u8), from.min(to), to);
    }
    if trimmed.starts_with('>') {
        let mut depth = 0usize;
        let mut offset = 0usize;
        while trimmed.as_bytes().get(offset) == Some(&b'>') {
            depth = depth.saturating_add(1);
            offset = offset.saturating_add(1);
            if trimmed.as_bytes().get(offset) == Some(&b' ') {
                offset = offset.saturating_add(1);
            }
        }
        return (
            Kind::Quote(depth.min(u8::MAX as usize) as u8),
            lead.saturating_add(offset).min(end),
            end,
        );
    }
    if let Some((marker, marker_len)) = list_marker(trimmed) {
        return (
            Kind::List(marker, (indent / 2).min(u8::MAX as usize) as u8),
            lead.saturating_add(marker_len).min(end),
            end,
        );
    }
    (Kind::Paragraph, base, end)
}

fn list_marker(s: &str) -> Option<(ListMarker, usize)> {
    if matches!(s.as_bytes().first(), Some(b'-' | b'*' | b'+'))
        && s.as_bytes().get(1).is_some_and(u8::is_ascii_whitespace)
    {
        return Some((ListMarker::Bullet, 2));
    }
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0
        && matches!(s.as_bytes().get(digits), Some(b'.' | b')'))
        && s.as_bytes()
            .get(digits.saturating_add(1))
            .is_some_and(u8::is_ascii_whitespace)
    {
        let ordinal = s
            .get(..digits)
            .and_then(|n| n.parse::<i32>().ok())
            .unwrap_or(1);
        return Some((ListMarker::Ordinal(ordinal), digits.saturating_add(2)));
    }
    None
}

fn is_rule(s: &str) -> bool {
    let mut marker = None;
    let mut count = 0;
    for b in s.bytes().filter(|b| !b.is_ascii_whitespace()) {
        if !matches!(b, b'-' | b'*' | b'_') || marker.is_some_and(|m| m != b) {
            return false;
        }
        marker = Some(b);
        count += 1;
    }
    count >= 3
}

fn trim_heading_end(line: &str, base: usize, end: usize) -> usize {
    let trimmed = line.trim_end();
    let without_hashes = trimmed.trim_end_matches('#').trim_end();
    base.saturating_add(without_hashes.len()).min(end)
}

fn following_line_is_blank(s: &str, at: usize) -> bool {
    let Some(rest) = s.get(at..) else {
        return true;
    };
    rest.is_empty()
        || rest
            .split_once('\n')
            .map(|(line, _)| line.trim().is_empty())
            .unwrap_or_else(|| rest.trim().is_empty())
}

fn fence_marker(s: &str) -> Option<u8> {
    let marker = *s.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    (s.bytes().take_while(|b| *b == marker).count() >= 3).then_some(marker)
}

fn fenced_body(
    s: &str,
    _opening_start: usize,
    opening_end: usize,
    marker: u8,
) -> Option<(usize, usize, usize)> {
    let mut at = opening_end;
    while at < s.len() {
        let tail = s.get(at..)?;
        let line_len = tail.find('\n').unwrap_or(tail.len());
        let end = at.saturating_add(line_len);
        let consumed = end.saturating_add(usize::from(line_len < tail.len()));
        let line = s.get(at..end)?.trim();
        if line.bytes().take_while(|b| *b == marker).count() >= 3
            && line.bytes().all(|b| b == marker || b.is_ascii_whitespace())
        {
            return Some((opening_end, at, consumed));
        }
        at = consumed;
    }
    None
}

fn split_window(s: &str, from: usize, source_at: u64, full: bool) -> (usize, u64) {
    let tail = s.get(from..).unwrap_or("");
    let split = if full {
        tail.char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, c)| from.saturating_add(i).saturating_add(c.len_utf8()))
            .filter(|at| *at > from)
            .unwrap_or(s.len())
    } else {
        s.len()
    };
    (split, source_at.saturating_add(split as u64))
}

fn compact_range(buf: &mut [u8], from: usize, to: usize) -> usize {
    let mut write = 0;
    for read in from..to {
        let Some(byte) = buf.get(read).copied() else {
            break;
        };
        let Some(slot) = buf.get_mut(write) else {
            break;
        };
        *slot = byte;
        write += 1;
    }
    write
}

fn plain_prefix(buf: &[u8], len: usize) -> Text<'_> {
    Text::plain(
        buf.get(..len)
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or(""),
    )
}

fn styled_prefix(buf: &mut [u8], len: usize) -> Text<'_> {
    let (len, marks) = compact_inline(buf, len);
    let text = buf
        .get(..len)
        .and_then(|bytes| core::str::from_utf8(bytes).ok())
        .unwrap_or("");
    let mut runs = heapless::Vec::new();
    for (index, (start, style)) in marks.iter().copied().enumerate() {
        let end = marks
            .get(index.saturating_add(1))
            .map(|(next, _)| *next)
            .unwrap_or(text.len());
        if start < end {
            if let Some(span) = text.get(start..end) {
                let _ = runs.push(Run { style, text: span });
            }
        }
    }
    if runs.is_empty() {
        let _ = runs.push(Run {
            style: InlineStyle::PLAIN,
            text,
        });
    }
    Text {
        runs,
        inline_images: heapless::Vec::new(),
    }
}

fn compact_inline(
    buf: &mut [u8],
    len: usize,
) -> (usize, heapless::Vec<(usize, InlineStyle), MAX_RUNS>) {
    let mut marks = heapless::Vec::new();
    let _ = marks.push((0, InlineStyle::PLAIN));
    let mut style = InlineStyle::PLAIN;
    let mut read = 0;
    let mut write = 0;
    while read < len {
        let byte = buf.get(read).copied().unwrap_or_default();
        if byte == b'\\' && read + 1 < len {
            read += 1;
            copy_byte(buf, &mut read, &mut write);
            continue;
        }
        if style.has(InlineStyle::CODE) {
            if byte == b'`' {
                style = InlineStyle::from_bits(style.bits() ^ InlineStyle::CODE.bits());
                push_mark(&mut marks, write, style);
                read += 1;
            } else {
                copy_byte(buf, &mut read, &mut write);
            }
            continue;
        }
        if byte == b'[' {
            if let Some(join) = find_seq(buf, read + 1, len, b"](") {
                if let Some(close) = find_byte(buf, join + 2, len, b')') {
                    copy_span(buf, read + 1, join, &mut write);
                    put_byte(buf, &mut write, b' ');
                    put_byte(buf, &mut write, b'(');
                    copy_span(buf, join + 2, close, &mut write);
                    put_byte(buf, &mut write, b')');
                    read = close + 1;
                    continue;
                }
            }
        }
        let (marker_len, flag) =
            if matches_seq(buf, read, len, b"***") || matches_seq(buf, read, len, b"___") {
                (3, InlineStyle::BOLD.with(InlineStyle::ITALIC))
            } else if matches_seq(buf, read, len, b"**") || matches_seq(buf, read, len, b"__") {
                (2, InlineStyle::BOLD)
            } else if matches!(byte, b'*' | b'_') {
                (1, InlineStyle::ITALIC)
            } else if byte == b'`' {
                (1, InlineStyle::CODE)
            } else {
                (0, InlineStyle::PLAIN)
            };
        if marker_len > 0
            && (style.has(flag)
                || find_seq(
                    buf,
                    read.saturating_add(marker_len),
                    len,
                    buf.get(read..read.saturating_add(marker_len))
                        .unwrap_or(&[]),
                )
                .is_some())
        {
            style = InlineStyle::from_bits(style.bits() ^ flag.bits());
            push_mark(&mut marks, write, style);
            read = read.saturating_add(marker_len);
            continue;
        }
        copy_byte(buf, &mut read, &mut write);
    }
    (write, marks)
}

fn push_mark(
    marks: &mut heapless::Vec<(usize, InlineStyle), MAX_RUNS>,
    at: usize,
    style: InlineStyle,
) {
    if let Some(last) = marks.last_mut() {
        if last.0 == at {
            last.1 = style;
            return;
        }
        if last.1 == style {
            return;
        }
    }
    let _ = marks.push((at, style));
}

fn copy_byte(buf: &mut [u8], read: &mut usize, write: &mut usize) {
    if let Some(byte) = buf.get(*read).copied() {
        put_byte(buf, write, byte);
        *read = read.saturating_add(1);
    }
}

fn copy_span(buf: &mut [u8], from: usize, to: usize, write: &mut usize) {
    for read in from..to {
        if let Some(byte) = buf.get(read).copied() {
            put_byte(buf, write, byte);
        }
    }
}

fn put_byte(buf: &mut [u8], write: &mut usize, byte: u8) {
    if let Some(slot) = buf.get_mut(*write) {
        *slot = byte;
        *write = write.saturating_add(1);
    }
}

fn find_byte(buf: &[u8], from: usize, to: usize, needle: u8) -> Option<usize> {
    buf.get(from..to)?
        .iter()
        .position(|byte| *byte == needle)
        .map(|offset| from.saturating_add(offset))
}

fn find_seq(buf: &[u8], from: usize, to: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    buf.get(from..to)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from.saturating_add(offset))
}

fn matches_seq(buf: &[u8], at: usize, to: usize, needle: &[u8]) -> bool {
    at.saturating_add(needle.len()) <= to
        && buf.get(at..at.saturating_add(needle.len())) == Some(needle)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;
    use std::vec;

    use super::*;
    use crate::test_support::MemStorage;

    #[test]
    fn streams_common_markdown_into_existing_blocks_and_styles() {
        let source = b"# Heading\n\nParagraph with **bold**, *italic*, `code`, and [site](https://example.com).\n\n- bullet\n2. second\n> quoted\n\n```\nlet x = 1;\n```\n";
        let mut storage = MemStorage::default();
        storage.seed("/book.md", source);
        let mut doc = MarkdownDocument::new("/book.md".to_string());
        let mut buf = vec![0; 8192];
        let mut at = 0;
        let mut seen = std::vec::Vec::new();
        while let Some(read) = doc.block_at(at, &mut storage, &mut buf).unwrap() {
            let kind = match &read.block {
                Block::Heading { level: 1, .. } => "heading",
                Block::Paragraph(_) => "paragraph",
                Block::ListItem {
                    marker: Some(ListMarker::Bullet),
                    ..
                } => "bullet",
                Block::ListItem {
                    marker: Some(ListMarker::Ordinal(2)),
                    ..
                } => "ordinal",
                Block::Quote { .. } => "quote",
                Block::Pre(_) => "pre",
                _ => "other",
            };
            let text = read
                .block
                .text()
                .map(|text| text.runs.iter().map(|run| run.text).collect::<String>())
                .unwrap_or_default();
            if kind == "paragraph" {
                let styles: std::vec::Vec<_> = read
                    .block
                    .text()
                    .unwrap()
                    .runs
                    .iter()
                    .map(|run| run.style)
                    .collect();
                assert!(styles.contains(&InlineStyle::BOLD));
                assert!(styles.contains(&InlineStyle::ITALIC));
                assert!(styles.contains(&InlineStyle::CODE));
                assert!(text.contains("site (https://example.com)"));
            }
            seen.push((kind, text));
            assert!(read.next > at);
            at = read.next;
        }
        assert_eq!(
            seen.iter()
                .map(|(kind, _)| *kind)
                .collect::<std::vec::Vec<_>>(),
            ["heading", "paragraph", "bullet", "ordinal", "quote", "pre"]
        );
        assert_eq!(
            seen.last().map(|(_, text)| text.as_str()),
            Some("let x = 1;\n")
        );
    }

    #[test]
    fn malformed_unicode_and_long_lines_stay_readable_and_make_progress() {
        let mut source = "Unicode Ελληνικά — **unclosed and [bad](link\n\n".repeat(300);
        source.push_str("tail");
        let mut storage = MemStorage::default();
        storage.seed("/book.md", source.as_bytes());
        let mut doc = MarkdownDocument::new("/book.md".to_string());
        let mut buf = vec![0; 127];
        let mut at = 0;
        let mut blocks = 0;
        while let Some(read) = doc.block_at(at, &mut storage, &mut buf).unwrap() {
            assert!(read.next > at);
            at = read.next;
            blocks += 1;
            assert!(blocks < 10_000);
        }
        assert!(blocks > 300);
        assert_eq!(at as usize, source.len());

        storage.seed("/invalid.md", &[0xff, 0xfe, b'#', b' ', b'O', b'k']);
        let mut invalid = MarkdownDocument::new("/invalid.md".to_string());
        let mut at = 0;
        let mut steps = 0;
        while let Some(read) = invalid.block_at(at, &mut storage, &mut buf).unwrap() {
            assert!(read.next > at);
            at = read.next;
            steps += 1;
        }
        assert_eq!(at, 6);
        assert!(steps <= 2);

        storage.seed("/blank-invalid.md", b"\n\xff# Ok");
        let mut blank_invalid = MarkdownDocument::new("/blank-invalid.md".to_string());
        let read = blank_invalid
            .block_at(0, &mut storage, &mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(
            read.block.text().unwrap().runs[0].text,
            "Ok",
            "invalid bytes after blank lines must not truncate the document"
        );
    }
}
