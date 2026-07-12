//! The paginator: lay a [`Document`]'s block stream out into screen pages.
//!
//! This is the layout engine the reader activity used to inline. It owns the
//! book cursor and the back-navigation stack, streams blocks into a single
//! reused **page buffer**, and wraps them into fixed-capacity **line spans**
//! (byte ranges into that buffer). So a page turn allocates nothing on the hot
//! path — the memory discipline the whole project runs on — and the rendered
//! line text borrows the page buffer directly (see [`Pager::line`]).

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use super::{Document, Position};
use crate::ui::text;

/// Most lines a page can hold. Comfortably above any device's rows-per-page
/// (~15–25); layout stops at the caller's `lines_per_page` well before this.
const MAX_LINES: usize = 48;

/// A laid-out page of a book, plus the cursor and history to move through it.
pub struct Pager {
    // `Send` so the emulator can drive the app from request threads (matching
    // its `Box<dyn Storage + Send>`); the firmware is single-threaded and
    // doesn't care.
    doc: Box<dyn Document + Send>,
    content_width: u32,
    lines_per_page: usize,

    /// The current page's text, filtered (`\t`/`\r` → space) and reused every
    /// page — line spans index into this.
    page: Vec<u8>,
    /// One-block read scratch, reused.
    scratch: Vec<u8>,
    /// The current page's lines, as byte ranges into `page` (an empty range is a
    /// blank spacer line).
    lines: heapless::Vec<Span, MAX_LINES>,

    /// Start of the current page.
    position: Position,
    /// Start of the next page, or `None` if this is the last page.
    next: Option<Position>,
    /// Page-start positions already shown, newest at the back (Prev pops it).
    back: VecDeque<Position>,
    /// Set when a read failed mid-book (card pulled).
    error: Option<StorageError>,
}

/// A line's byte range within [`Pager::page`]; `len == 0` is a blank spacer.
#[derive(Clone, Copy)]
struct Span {
    start: u32,
    len: u32,
}

/// Read granularity for one block, and the page-buffer ceiling.
const SCRATCH_BYTES: usize = 8192;

impl Pager {
    /// Open `doc` at the start and lay out the first page.
    pub fn open(
        doc: Box<dyn Document + Send>,
        content_width: u32,
        lines_per_page: usize,
        storage: &mut dyn Storage,
    ) -> Self {
        let mut pager = Self {
            doc,
            content_width,
            lines_per_page,
            page: Vec::new(),
            scratch: alloc::vec![0u8; SCRATCH_BYTES],
            lines: heapless::Vec::new(),
            position: Position::default(),
            next: None,
            back: VecDeque::new(),
            error: None,
        };
        pager.layout(storage, Position::default());
        pager
    }

    /// Resume at a saved page start: rebuild the back-stack by replaying page
    /// boundaries from the beginning up to `target`, then lay `target` out. A
    /// `target` past a shrunk book falls back to the start.
    pub fn resume(&mut self, storage: &mut dyn Storage, target: Position) {
        self.back.clear();
        let mut start = Position::default();
        while before(start, target) {
            self.layout(storage, start);
            match self.next {
                Some(next) if !after(next, target) => {
                    push_bounded(&mut self.back, start);
                    start = next;
                }
                // End of book, or the page at `start` already contains `target`.
                _ => break,
            }
        }
        self.layout(storage, start);
        // A saved place past an edited/shrunk book lays out empty: restart.
        if self.error.is_none() && self.lines.is_empty() && start != Position::default() {
            self.back.clear();
            self.layout(storage, Position::default());
        }
    }

    /// The current page's start (persist this to resume here later).
    #[must_use]
    pub fn position(&self) -> Position {
        self.position
    }

    /// Whether the current page is the last one.
    #[must_use]
    pub fn at_end(&self) -> bool {
        self.next.is_none()
    }

    /// Whether the last read failed (card pulled mid-book).
    #[must_use]
    pub fn errored(&self) -> bool {
        self.error.is_some()
    }

    /// The current page's lines, as borrowed text (empty string = blank line).
    pub fn line(&self, index: usize) -> Option<&str> {
        let span = self.lines.get(index)?;
        let bytes = self
            .page
            .get(span.start as usize..(span.start + span.len) as usize)?;
        core::str::from_utf8(bytes).ok()
    }

    /// Number of lines on the current page.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Advance to the next page; a no-op on the last page.
    pub fn next_page(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(next) = self.next else {
            return false;
        };
        push_bounded(&mut self.back, self.position);
        self.layout(storage, next);
        true
    }

    /// Go back to the previous page; a no-op on the first page.
    pub fn prev_page(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(previous) = self.back.pop_back() else {
            return false;
        };
        self.layout(storage, previous);
        true
    }

    /// Lay out the page starting at `from`: stream blocks into `page`, wrap them
    /// into `lines`, and record where the next page begins.
    fn layout(&mut self, storage: &mut dyn Storage, from: Position) {
        self.position = from;
        self.page.clear();
        self.lines.clear();
        self.error = None;
        self.next = None;

        let mut at = from.block;
        let mut within = from.within as usize;
        // No blank line before the first block on the page.
        let mut leading_blank = false;

        while self.lines.len() < self.lines_per_page {
            let Self {
                doc,
                scratch,
                page,
                lines,
                content_width,
                lines_per_page,
                ..
            } = self;

            let read = match doc.block_at(at, storage, scratch) {
                Ok(read) => read,
                Err(super::DocError::Storage(e)) => {
                    self.error = Some(e);
                    self.next = None;
                    return;
                }
            };
            let Some(read) = read else {
                self.next = None; // end of document
                return;
            };

            // Copy this block's text into the page buffer, normalising tabs and
            // stray carriage returns to spaces (byte-for-byte, so offsets — and
            // thus `within` — are preserved) so line spans are clean slices.
            let base = page.len();
            let block_text = read.block.text().map(|t| t.runs[0].text).unwrap_or("");
            for &b in block_text.as_bytes() {
                page.push(if b == b'\t' || b == b'\r' { b' ' } else { b });
            }

            if leading_blank {
                // A blank spacer between paragraphs; it counts as a line.
                let _ = lines.push(Span {
                    start: base as u32,
                    len: 0,
                });
                if lines.len() >= *lines_per_page {
                    // The spacer filled the page; the next page is this block.
                    self.next = Some(Position {
                        block: at,
                        within: within as u32,
                    });
                    return;
                }
            }

            // `page` is filtered UTF-8 and `within` is a line boundary (a char
            // boundary), so this slice is valid.
            let tail = core::str::from_utf8(&page[base + within..]).unwrap_or("");
            let consumed = wrap_block(
                tail,
                base as u32 + within as u32,
                *content_width,
                *lines_per_page - lines.len(),
                lines,
            );
            let block_len = block_text.len();

            if within + consumed < block_len {
                // The page filled inside this block; continue it next page.
                self.next = Some(Position {
                    block: at,
                    within: (within + consumed) as u32,
                });
                return;
            }

            // Whole block laid out: on to the next.
            at = read.next;
            within = 0;
            leading_blank = read.ends_paragraph;
        }

        // Page filled exactly at a block boundary.
        self.next = Some(Position {
            block: at,
            within: within as u32,
        });
    }
}

/// Wrap `text` into line spans appended to `lines`, up to `max_lines`, returning
/// how many bytes of `text` were consumed. Spans are offset by `base` so they
/// index the page buffer. `text` is already tab/CR-free.
fn wrap_block(
    text: &str,
    base: u32,
    max_width: u32,
    max_lines: usize,
    lines: &mut heapless::Vec<Span, MAX_LINES>,
) -> usize {
    let mut pos = 0;
    let mut produced = 0;
    while produced < max_lines && pos < text.len() {
        let (visible, consumed) = measure_line(&text[pos..], max_width);
        let _ = lines.push(Span {
            start: base + pos as u32,
            len: visible as u32,
        });
        pos += consumed;
        produced += 1;
    }
    pos
}

/// Take one display line off the front of `s`: characters up to `max_width`
/// pixels, broken at the last space where possible, else hard-broken inside an
/// over-long word. A `\n` ends the line and is consumed. Returns the line's
/// visible byte length and the bytes of `s` consumed (including any trailing
/// break character). `s` is tab/CR-free.
fn measure_line(s: &str, max_width: u32) -> (usize, usize) {
    let font = text::body_font();
    // Last soft break: (visible bytes to keep, bytes to consume through the space).
    let mut soft: Option<(usize, usize)> = None;

    for (i, ch) in s.char_indices() {
        if ch == '\n' {
            return (i, i + 1);
        }
        let end = i + ch.len_utf8();
        if i > 0 && text::width(&font, &s[..end]) > max_width {
            // `ch` overflows the line; break before it.
            return soft.unwrap_or((i, i));
        }
        if ch == ' ' {
            soft = Some((i, end));
        }
    }
    (s.len(), s.len())
}

/// Push `value` as the newest history entry, dropping the oldest past the cap.
fn push_bounded(stack: &mut VecDeque<Position>, value: Position) {
    const MAX_BACK: usize = 1024;
    if stack.len() >= MAX_BACK {
        stack.pop_front();
    }
    stack.push_back(value);
}

/// Reading-order comparison of positions (lexicographic on block then offset).
fn before(a: Position, b: Position) -> bool {
    (a.block, a.within) < (b.block, b.within)
}
fn after(a: Position, b: Position) -> bool {
    (a.block, a.within) > (b.block, b.within)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::{String, ToString};

    use super::*;
    use crate::doc::text::TextDocument;
    use crate::test_support::MemStorage;

    fn pager(text: &[u8], width: u32, rows: usize) -> (Pager, MemStorage) {
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", text);
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let pager = Pager::open(doc, width, rows, &mut storage);
        (pager, storage)
    }

    /// The current page as a single string, blank lines included.
    fn page(p: &Pager) -> String {
        (0..p.line_count())
            .map(|i| p.line(i).unwrap())
            .collect::<std::vec::Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wraps_words_without_splitting_them() {
        let (p, _) = pager(b"the quick brown fox jumps over the lazy dog", 120, 10);
        for i in 0..p.line_count() {
            assert!(text::width(&text::body_font(), p.line(i).unwrap()) <= 120);
        }
        let flat = page(&p).replace('\n', " ");
        assert_eq!(
            flat.split_whitespace().collect::<std::vec::Vec<_>>(),
            "the quick brown fox jumps over the lazy dog"
                .split_whitespace()
                .collect::<std::vec::Vec<_>>()
        );
    }

    #[test]
    fn blank_line_separates_paragraphs() {
        let (p, _) = pager(b"one\n\nthree", 1000, 10);
        assert_eq!(page(&p), "one\n\nthree");
        assert!(p.at_end());
    }

    #[test]
    fn single_newline_is_a_hard_line_break() {
        let (p, _) = pager(b"one\ntwo\n\nfour", 1000, 10);
        assert_eq!(page(&p), "one\ntwo\n\nfour");
    }

    #[test]
    fn hard_breaks_a_word_longer_than_the_line() {
        let (p, _) = pager(b"supercalifragilisticexpialidocious", 80, 10);
        assert!(p.line_count() > 1, "long word must wrap");
        assert_eq!(
            page(&p).replace('\n', ""),
            "supercalifragilisticexpialidocious"
        );
    }

    #[test]
    fn pages_forward_and_back_land_on_the_same_pages() {
        let body: String = (0..40)
            .map(|i| std::format!("Paragraph {i} has a fair amount of text to wrap.\n\n"))
            .collect();
        let (mut p, mut s) = pager(body.as_bytes(), 200, 6);
        let p0 = page(&p);
        assert!(p.next_page(&mut s));
        let p1 = page(&p);
        assert_ne!(p0, p1, "next turns the page");
        assert!(p.next_page(&mut s));
        let p2 = page(&p);
        assert!(p.prev_page(&mut s));
        assert_eq!(page(&p), p1, "prev returns to the previous page");
        assert!(p.prev_page(&mut s));
        assert_eq!(page(&p), p0, "prev returns to the first page");
        assert_ne!(p1, p2);
    }

    #[test]
    fn prev_on_the_first_page_is_inert() {
        let (mut p, mut s) = pager(b"only a little text", 500, 10);
        assert!(!p.prev_page(&mut s));
    }

    #[test]
    fn resume_lands_on_the_saved_page_and_back_works() {
        let body: String = (0..40)
            .map(|i| {
                std::format!("Paragraph {i} with enough words to fill several lines here.\n\n")
            })
            .collect();
        let (mut p, mut s) = pager(body.as_bytes(), 200, 6);
        p.next_page(&mut s);
        p.next_page(&mut s);
        let saved = p.position();
        let expected = page(&p);

        // Fresh pager, resume at the saved position.
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let mut q = Pager::open(doc, 200, 6, &mut s);
        q.resume(&mut s, saved);
        assert_eq!(page(&q), expected, "resume lands on the saved page");
        // And back-navigation works after a resume.
        assert!(q.prev_page(&mut s));
        assert!(q.prev_page(&mut s));
        assert!(!q.prev_page(&mut s), "reached the first page");
    }
}
