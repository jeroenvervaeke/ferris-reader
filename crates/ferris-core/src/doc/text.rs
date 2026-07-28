//! A plain-text [`Document`]: paragraphs streamed out of a `.txt` file. (An
//! EPUB decodes instead to a structured block cache — see
//! [`super::structured`].)
//!
//! A block is a paragraph — text up to the next blank line (`\n\n`). A single
//! `\n` inside a paragraph is a hard line break, kept in the run. A paragraph
//! longer than the read buffer is split at a word boundary and the tail is
//! flagged `continues` so the paginator does not put a blank line inside it.

use alloc::string::String;

use ferris_hal::Storage;

use super::{Block, DocError, Document, Read, Text};

/// A plain-text document backed by one storage file.
pub struct TextDocument {
    path: String,
}

impl TextDocument {
    #[must_use]
    pub fn new(path: String) -> Self {
        Self { path }
    }
}

impl Document for TextDocument {
    fn block_at<'b>(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        buf: &'b mut [u8],
    ) -> Result<Option<Read<'b>>, DocError> {
        let n = storage.read_at(&self.path, at, buf)?;
        if n == 0 {
            return Ok(None); // nothing at `at`: end of document
        }
        let full = n == buf.len(); // window filled — a paragraph may run past it

        // `read_at` reports `n <= buf.len()`, so this prefix is always in range.
        let body = buf.get(..n).map(valid_prefix).unwrap_or("");

        let (para, consumed, ends_paragraph) = if let Some(p) = body.find("\n\n") {
            // `p` is the byte index of "\n\n": a valid boundary within `body`.
            (body.get(..p).unwrap_or(""), p + 2, true) // skip the blank line
        } else if !full {
            (body, body.len(), true) // last paragraph: window reached EOF
        } else {
            // Paragraph outruns the buffer: split at the last word boundary and
            // flag it as unfinished so the tail reads as a continuation (no
            // blank line between the pieces).
            let split = body
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map(|(i, c)| i + c.len_utf8())
                .filter(|&i| i > 0)
                .unwrap_or(body.len());
            // `split` is a char boundary (`i + len_utf8`) or `body.len()`.
            (body.get(..split).unwrap_or(""), split, false)
        };

        Ok(Some(Read {
            block: Block::Paragraph(Text::plain(para)),
            next: at + consumed as u64,
            page_break_before: None,
            ends_paragraph,
        }))
    }

    fn jump_target(
        &mut self,
        at: u64,
        storage: &mut dyn Storage,
        scratch: &mut [u8],
    ) -> Result<u64, DocError> {
        readable_jump_target(&self.path, at, storage, scratch)
    }
}

/// Find a nearby ASCII boundary in one bounded read. Starting a source-backed
/// page on whitespace is safe even when the requested percentage falls in the
/// middle of a UTF-8 code point or a very long paragraph.
pub(super) fn readable_jump_target(
    path: &str,
    at: u64,
    storage: &mut dyn Storage,
    scratch: &mut [u8],
) -> Result<u64, DocError> {
    if at == 0 || scratch.is_empty() {
        return Ok(0);
    }
    let start = at.saturating_sub((scratch.len() / 2) as u64);
    let n = storage.read_at(path, start, scratch)?;
    let Some(bytes) = scratch.get(..n).filter(|bytes| !bytes.is_empty()) else {
        return Ok(0);
    };
    let wanted = usize::try_from(at.saturating_sub(start))
        .unwrap_or(usize::MAX)
        .min(bytes.len() - 1);
    let boundary = bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| byte.is_ascii_whitespace())
        .min_by_key(|(index, _)| index.abs_diff(wanted))
        .map(|(index, _)| index)
        .or_else(|| {
            bytes
                .iter()
                .enumerate()
                .filter(|(_, byte)| byte.is_ascii())
                .min_by_key(|(index, _)| index.abs_diff(wanted))
                .map(|(index, _)| index)
        })
        .unwrap_or_else(|| {
            let mut index = wanted;
            while index > 0
                && bytes
                    .get(index)
                    .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
            {
                index -= 1;
            }
            index
        });
    Ok(start.saturating_add(boundary as u64))
}

/// The valid UTF-8 prefix of `bytes` (everything up to the first invalid byte,
/// e.g. a window cut mid-character), or `""` if the first byte is already
/// invalid.
pub(super) fn valid_prefix(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or_else(|e| {
        // `valid_up_to()` is always <= `bytes.len()`, and that prefix is valid UTF-8.
        bytes
            .get(..e.valid_up_to())
            .and_then(|prefix| core::str::from_utf8(prefix).ok())
            .unwrap_or("")
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::ToString;

    use super::*;
    use crate::test_support::MemStorage;

    /// Collect all blocks' `(text, ends_paragraph, next_offset)` from the start.
    fn blocks(
        doc: &mut TextDocument,
        storage: &mut MemStorage,
        buf_len: usize,
    ) -> std::vec::Vec<(std::string::String, bool, u64)> {
        let mut out = std::vec::Vec::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; buf_len];
        while let Some(read) = doc.block_at(at, storage, &mut buf).unwrap() {
            let t = read.block.text().unwrap();
            out.push((t.runs[0].text.to_string(), read.ends_paragraph, read.next));
            assert!(read.next > at, "must make progress");
            at = read.next;
        }
        out
    }

    #[test]
    fn splits_paragraphs_on_blank_lines() {
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", b"First para.\n\nSecond para.\n\nThird.");
        let mut doc = TextDocument::new("/b.txt".to_string());
        let got = blocks(&mut doc, &mut storage, 4096);
        let texts: std::vec::Vec<_> = got.iter().map(|(t, _, _)| t.as_str()).collect();
        assert_eq!(texts, ["First para.", "Second para.", "Third."]);
        // Each is a whole paragraph, so each ends one.
        assert!(got.iter().all(|(_, ends, _)| *ends));
    }

    #[test]
    fn keeps_single_newlines_inside_a_paragraph() {
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", b"line one\nline two\n\nnext");
        let mut doc = TextDocument::new("/b.txt".to_string());
        let got = blocks(&mut doc, &mut storage, 4096);
        assert_eq!(got[0].0, "line one\nline two");
        assert_eq!(got[1].0, "next");
    }

    #[test]
    fn long_paragraph_splits_at_a_word_boundary_unfinished() {
        // A paragraph longer than the tiny buffer must split at a space; the
        // non-final pieces are flagged unfinished (no blank line inside).
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", b"alpha bravo charlie delta echo foxtrot");
        let mut doc = TextDocument::new("/b.txt".to_string());
        // buf of 16 forces a mid-paragraph split.
        let got = blocks(&mut doc, &mut storage, 16);
        assert!(got.len() > 1, "should split");
        assert!(!got[0].1, "a split piece does not end the paragraph");
        assert!(got.last().unwrap().1, "the final piece ends it");
        // No word is lost or split mid-word: rejoining reproduces the source.
        let joined: std::string::String = got.iter().map(|(t, _, _)| t.as_str()).collect();
        assert_eq!(
            joined.split_whitespace().collect::<std::vec::Vec<_>>(),
            "alpha bravo charlie delta echo foxtrot"
                .split_whitespace()
                .collect::<std::vec::Vec<_>>()
        );
    }

    #[test]
    fn empty_file_yields_no_blocks() {
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", b"");
        let mut doc = TextDocument::new("/b.txt".to_string());
        assert!(blocks(&mut doc, &mut storage, 4096).is_empty());
    }

    #[test]
    fn jump_target_snaps_a_partial_utf8_offset_to_readable_text() {
        let mut storage = MemStorage::default();
        let body = "before words αβγ after words";
        storage.seed("/b.txt", body.as_bytes());
        let alpha = body.find('α').unwrap() as u64;
        let mut scratch = [0; 32];
        let target = readable_jump_target("/b.txt", alpha + 1, &mut storage, &mut scratch).unwrap();
        let mut doc = TextDocument::new("/b.txt".to_string());
        let read = doc
            .block_at(target, &mut storage, &mut scratch)
            .unwrap()
            .expect("readable target");
        assert!(read.next > target);
    }
}
