//! The paginator: pack a [`Document`]'s block stream into screen pages against a
//! **height budget** — the reader's page widget.
//!
//! This is the measurable-widget model applied to the most demanding client. It
//! owns the book cursor and the back-navigation stack, streams blocks into a
//! single reused **page buffer**, and *pushes* each block's components (wrapped
//! text lines, an image, a rule) onto the page until the next one would overflow
//! the budget — that overflow is the signal to stop streaming. So a page turn
//! allocates nothing on the hot path (the memory discipline the whole project
//! runs on), and the rendered text borrows the page buffer directly (see
//! [`Pager::item`]).
//!
//! A page's laid-out contents are a list of [`PageItem`]s — each carries the
//! font it measured and lays out with, so the reader renders headings, rules and
//! images alongside body text with the same [`crate::layout`] machinery as every
//! other screen.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

use ferris_hal::{Storage, StorageError};

use super::{Block, Document, ImageRef, Position};
use crate::typography::{text_width, Font, Weight};

/// Most components a page can hold. Comfortably above any device's items-per-page
/// (~15–25 body lines); the height budget stops layout well before this, so it
/// is only a runaway backstop.
const MAX_ITEMS: usize = 64;

/// Height of a horizontal-rule component, in pixels.
const RULE_HEIGHT: u32 = 12;

/// One laid-out component of the current page, borrowed from the reused page
/// buffer. The reader lowers each to a [`crate::layout::Widget`].
pub enum PageItem<'a> {
    /// A wrapped line of text in its role font; an empty string is a blank
    /// spacer between paragraphs.
    Line { text: &'a str, font: Font },
    /// A whole image, laid out scaled-to-width by the layout pass.
    Image(ImageRef),
    /// A horizontal rule.
    Rule,
}

/// A laid-out page of a book, plus the cursor and history to move through it.
pub struct Pager {
    // `Send` so the emulator can drive the app from request threads (matching
    // its `Box<dyn Storage + Send>`); the firmware is single-threaded and
    // doesn't care.
    doc: Box<dyn Document + Send>,
    content_width: u32,
    /// The pixel height one page may fill — the budget components are packed
    /// against.
    page_height: u32,

    /// The current page's text, filtered (`\t`/`\r` → space) and reused every
    /// page — line spans index into this.
    page: Vec<u8>,
    /// One-block read scratch, reused.
    scratch: Vec<u8>,
    /// The current page's laid-out components, reused every page.
    items: Items,

    /// Start of the current page.
    position: Position,
    /// Start of the next page, or `None` if this is the last page.
    next: Option<Position>,
    /// Page-start positions already shown, newest at the back (Prev pops it).
    back: VecDeque<Position>,
    /// Set when a read failed mid-book (card pulled).
    error: Option<StorageError>,
}

/// A placed component; the text-bearing case stores a byte range into
/// [`Pager::page`] (`len == 0` is a blank spacer) plus the font it uses.
#[derive(Clone, Copy)]
enum Placed {
    Line { start: u32, len: u32, font: Font },
    Image(ImageRef),
    Rule,
}

/// The current page's laid-out components, reused every page.
type Items = heapless::Vec<Placed, MAX_ITEMS>;

/// Outcome of placing one block (or spacer) onto the page: either it fit and
/// streaming continues, or the budget is full and the next page begins at the
/// returned position (mid-block for a partially-placed text run).
enum Placement {
    Placed,
    Full(Position),
}

/// Read granularity for one block, and the page-buffer ceiling.
const SCRATCH_BYTES: usize = 8192;

impl Pager {
    /// Open `doc` at the start and lay out the first page. `page_height` is the
    /// pixel height available for page content.
    pub fn open(
        doc: Box<dyn Document + Send>,
        content_width: u32,
        page_height: u32,
        storage: &mut dyn Storage,
    ) -> Self {
        let mut pager = Self {
            doc,
            content_width,
            page_height,
            page: Vec::new(),
            scratch: alloc::vec![0u8; SCRATCH_BYTES],
            items: heapless::Vec::new(),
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
        if self.error.is_none() && self.items.is_empty() && start != Position::default() {
            self.back.clear();
            self.layout(storage, Position::default());
        }
    }

    /// Re-lay-out the current page against a cache that has grown — a background
    /// decode appended more sections since the last layout. Appends only add
    /// content *after* the current page start, so `position` and the back-stack
    /// stay valid; only the last page (the one whose `next` was `None`) can gain
    /// lines or make a following page reachable. Returns whether the visible page
    /// changed, so the caller repaints only when something actually appeared.
    /// Meant to be called at the decoded edge ([`at_end`](Self::at_end)).
    pub fn refresh_tail(&mut self, storage: &mut dyn Storage) -> bool {
        let before_items = self.items.len();
        let before_at_end = self.next.is_none();
        self.layout(storage, self.position);
        self.items.len() != before_items || self.next.is_none() != before_at_end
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

    /// Number of laid-out components on the current page.
    #[must_use]
    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    /// The `index`-th laid-out component, borrowing the page buffer for text.
    pub fn item(&self, index: usize) -> Option<PageItem<'_>> {
        match self.items.get(index)? {
            Placed::Line { start, len, font } => {
                let bytes = self.page.get(*start as usize..(*start + *len) as usize)?;
                Some(PageItem::Line {
                    text: core::str::from_utf8(bytes).ok()?,
                    font: *font,
                })
            }
            Placed::Image(image) => Some(PageItem::Image(*image)),
            Placed::Rule => Some(PageItem::Rule),
        }
    }

    /// The `index`-th component's text, if it is a text line (empty string = a
    /// blank spacer). A convenience over [`Pager::item`] for the text-only paths.
    pub fn line(&self, index: usize) -> Option<&str> {
        match self.item(index)? {
            PageItem::Line { text, .. } => Some(text),
            _ => None,
        }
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

    /// Advance, but only onto a *complete* page. With `require_complete` set (a
    /// background decode is still running), a candidate page whose content runs
    /// out early is only the decode frontier — a half-decoded page — so the move
    /// is refused and the reader stays put rather than showing a partial page
    /// that would later fill in. With it clear (the book is fully decoded) the
    /// genuinely-short last page is shown. Returns whether the page advanced.
    pub fn advance_if_complete(
        &mut self,
        storage: &mut dyn Storage,
        require_complete: bool,
    ) -> bool {
        let Some(next) = self.next else {
            return false;
        };
        let previous = self.position;
        self.layout(storage, next);
        // After laying out the candidate page, `self.next` is `Some` exactly when
        // that page filled the height budget (there is a page after it) — i.e. it
        // is a complete page, not the ragged decode frontier.
        if self.next.is_some() || !require_complete {
            push_bounded(&mut self.back, previous);
            true
        } else {
            self.layout(storage, previous); // not a full page yet: stay put
            false
        }
    }

    /// Go back to the previous page; a no-op on the first page.
    pub fn prev_page(&mut self, storage: &mut dyn Storage) -> bool {
        let Some(previous) = self.back.pop_back() else {
            return false;
        };
        self.layout(storage, previous);
        true
    }

    /// Lay out the page starting at `from`: stream blocks in, delegate each to a
    /// `place_*` helper against the height budget, and record where the next page
    /// begins. The helpers do the packing; this loop only streams and stops on
    /// the first [`Placement::Full`]. Allocates nothing (the page buffer and item
    /// list are reused).
    fn layout(&mut self, storage: &mut dyn Storage, from: Position) {
        self.position = from;
        self.page.clear();
        self.items.clear();
        self.error = None;
        self.next = None;

        let mut pack = Packer {
            y: 0,
            budget: self.page_height,
        };
        let mut at = from.block;
        let mut within = from.within as usize;
        // No blank line before the first block on the page.
        let mut leading_blank = false;

        loop {
            if self.items.is_full() {
                self.next = Some(Position {
                    block: at,
                    within: within as u32,
                });
                return;
            }

            let read = match self.doc.block_at(at, storage, &mut self.scratch) {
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
            // Copied out so the borrow of `read` (and thus `scratch`) can end
            // before the next iteration reads the following block.
            let next = read.next;
            let ends_paragraph = read.ends_paragraph;

            // A blank spacer separating this block from the previous paragraph.
            if leading_blank {
                if let Placement::Full(pos) = place_spacer(
                    &mut pack,
                    &mut self.items,
                    self.page.len() as u32,
                    at,
                    within,
                ) {
                    self.next = Some(pos);
                    return;
                }
            }

            let placement = match &read.block {
                // `text().is_some()` covers every text-bearing variant; the arms
                // below cover the rest. The final arm is unreachable, kept total.
                block if block.text().is_some() => place_text(
                    &mut pack,
                    &mut self.page,
                    &mut self.items,
                    block,
                    self.content_width,
                    at,
                    within,
                ),
                Block::Image(image) => {
                    place_image(&mut pack, &mut self.items, *image, self.content_width, at)
                }
                Block::Rule => place_rule(&mut pack, &mut self.items, at),
                _ => Placement::Placed,
            };
            if let Placement::Full(pos) = placement {
                self.next = Some(pos);
                return;
            }

            // Whole block laid out: on to the next.
            at = next;
            within = 0;
            leading_blank = ends_paragraph;
        }
    }
}

/// Place the blank spacer that separates a block from the previous paragraph.
/// `Full` (the page ends before this block) if it does not fit; the spacer is a
/// zero-length [`Placed::Line`] at the current page-buffer end.
fn place_spacer(
    pack: &mut Packer,
    items: &mut Items,
    page_len: u32,
    at: u64,
    within: usize,
) -> Placement {
    let adv = Font::Body.line_advance();
    if !pack.fits(adv) {
        return Placement::Full(Position {
            block: at,
            within: within as u32,
        });
    }
    let _ = items.push(Placed::Line {
        start: page_len,
        len: 0,
        font: Font::Body,
    });
    pack.advance(adv);
    Placement::Placed
}

/// Copy a text block's runs into `page` (normalising tabs / stray CRs to spaces,
/// byte-for-byte so offsets — and thus `within` — are preserved) and wrap it
/// from `within` into budget-limited display lines. `Full` at the first line
/// that would overflow (the next page resumes mid-block at that byte offset).
fn place_text(
    pack: &mut Packer,
    page: &mut Vec<u8>,
    items: &mut Items,
    block: &Block<'_>,
    content_width: u32,
    at: u64,
    within: usize,
) -> Placement {
    let font = block_font(block);
    let base = page.len();
    if let Some(text) = block.text() {
        for run in &text.runs {
            for &b in run.text.as_bytes() {
                page.push(if b == b'\t' || b == b'\r' { b' ' } else { b });
            }
        }
    }
    let block_len = page.len() - base;
    // `page` is filtered UTF-8 and `within` is a line boundary, so this is valid.
    let tail = core::str::from_utf8(&page[base + within..]).unwrap_or("");

    let adv = font.line_advance();
    let mut pos = 0;
    while pos < tail.len() {
        if !pack.fits(adv) || items.is_full() {
            return Placement::Full(Position {
                block: at,
                within: (within + pos) as u32,
            });
        }
        let (visible, consumed) = measure_line(&tail[pos..], content_width, font);
        let _ = items.push(Placed::Line {
            start: (base + within + pos) as u32,
            len: visible as u32,
            font,
        });
        pack.advance(adv);
        pos += consumed;
    }
    debug_assert_eq!(within + pos, block_len, "whole block consumed");
    Placement::Placed
}

/// Place a whole image, laid out scaled-to-width. `Full` if it does not fit
/// (the next page starts at this block).
fn place_image(
    pack: &mut Packer,
    items: &mut Items,
    image: ImageRef,
    content_width: u32,
    at: u64,
) -> Placement {
    let h =
        crate::layout::scaled_image_height(image.width as u32, image.height as u32, content_width);
    if !pack.fits(h) {
        return Placement::Full(Position {
            block: at,
            within: 0,
        });
    }
    let _ = items.push(Placed::Image(image));
    pack.advance(h);
    Placement::Placed
}

/// Place a horizontal rule. `Full` if it does not fit (the next page starts at
/// this block).
fn place_rule(pack: &mut Packer, items: &mut Items, at: u64) -> Placement {
    if !pack.fits(RULE_HEIGHT) {
        return Placement::Full(Position {
            block: at,
            within: 0,
        });
    }
    let _ = items.push(Placed::Rule);
    pack.advance(RULE_HEIGHT);
    Placement::Placed
}

/// The running height cursor for one page: how much vertical space is used and
/// how much the budget allows. The first component on a page always fits (so an
/// oversized image or an over-tall line can never stall paging).
struct Packer {
    y: u32,
    budget: u32,
}

impl Packer {
    /// Whether a component of height `h` fits the remaining budget. The first
    /// component (`y == 0`) always fits, guaranteeing forward progress.
    fn fits(&self, h: u32) -> bool {
        self.y == 0 || self.y + h <= self.budget
    }

    fn advance(&mut self, h: u32) {
        self.y += h;
    }
}

/// The role font a block lays out in.
fn block_font(block: &Block<'_>) -> Font {
    match block {
        Block::Heading { .. } => Font::Heading,
        // Paragraph, list item and quote read as body text for now; distinct
        // list/quote treatment (markers, indent) is a later stage.
        _ => Font::Body,
    }
}

/// Take one display line off the front of `s`: characters up to `max_width`
/// pixels in `font`, broken at the last space where possible, else hard-broken
/// inside an over-long word. A `\n` ends the line and is consumed. Returns the
/// line's visible byte length and the bytes of `s` consumed (including any
/// trailing break character). `s` is tab/CR-free.
fn measure_line(s: &str, max_width: u32, font: Font) -> (usize, usize) {
    // Last soft break: (visible bytes to keep, bytes to consume through the space).
    let mut soft: Option<(usize, usize)> = None;

    for (i, ch) in s.char_indices() {
        if ch == '\n' {
            return (i, i + 1);
        }
        let end = i + ch.len_utf8();
        if i > 0 && text_width(font, Weight::Regular, &s[..end]) > max_width {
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

    /// A page height that holds `rows` body lines exactly — so the tests read as
    /// "this many lines per page" against the new pixel budget.
    fn budget(rows: u32) -> u32 {
        rows * Font::Body.line_advance()
    }

    fn pager(text: &[u8], width: u32, rows: u32) -> (Pager, MemStorage) {
        let mut storage = MemStorage::default();
        storage.seed("/b.txt", text);
        let doc = Box::new(TextDocument::new("/b.txt".to_string()));
        let pager = Pager::open(doc, width, budget(rows), &mut storage);
        (pager, storage)
    }

    /// The current page as a single string, blank lines included.
    fn page(p: &Pager) -> String {
        (0..p.item_count())
            .map(|i| p.line(i).unwrap())
            .collect::<std::vec::Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wraps_words_without_splitting_them() {
        let (p, _) = pager(b"the quick brown fox jumps over the lazy dog", 120, 10);
        for i in 0..p.item_count() {
            assert!(text_width(Font::Body, Weight::Regular, p.line(i).unwrap()) <= 120);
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
    fn refresh_tail_reveals_appended_content() {
        // A one-line book, showing its only (and last) page.
        let (mut p, mut storage) = pager(b"one", 1000, 1);
        assert!(p.at_end());
        assert_eq!(page(&p), "one");

        // A background decode appended more sections: refresh_tail re-lays the
        // current page, reveals that a next page now exists, and reports change.
        storage.seed("/b.txt", b"one\n\ntwo\n\nthree");
        assert!(p.refresh_tail(&mut storage), "appended content revealed");
        assert!(!p.at_end(), "no longer the last page");
        assert_eq!(page(&p), "one", "page start is preserved");
        // Idempotent: with no further growth it reports no change.
        assert!(!p.refresh_tail(&mut storage));
    }

    #[test]
    fn single_newline_is_a_hard_line_break() {
        let (p, _) = pager(b"one\ntwo\n\nfour", 1000, 10);
        assert_eq!(page(&p), "one\ntwo\n\nfour");
    }

    #[test]
    fn hard_breaks_a_word_longer_than_the_line() {
        let (p, _) = pager(b"supercalifragilisticexpialidocious", 80, 10);
        assert!(p.item_count() > 1, "long word must wrap");
        assert_eq!(
            page(&p).replace('\n', ""),
            "supercalifragilisticexpialidocious"
        );
    }

    #[test]
    fn a_page_holds_only_what_the_height_budget_allows() {
        // Six one-word paragraphs, each its own line plus a blank spacer: with a
        // 3-line budget the first page can only hold "a", blank, "b".
        let (p, _) = pager(b"a\n\nb\n\nc\n\nd", 1000, 3);
        assert_eq!(page(&p), "a\n\nb");
        assert!(!p.at_end(), "more pages follow the budget-filled first one");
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
        let mut q = Pager::open(doc, 200, budget(6), &mut s);
        q.resume(&mut s, saved);
        assert_eq!(page(&q), expected, "resume lands on the saved page");
        // And back-navigation works after a resume.
        assert!(q.prev_page(&mut s));
        assert!(q.prev_page(&mut s));
        assert!(!q.prev_page(&mut s), "reached the first page");
    }

    /// A document of one of each non-paragraph block, so the packer's
    /// heading / image / rule arms are exercised (the plain-text and EPUB paths
    /// only ever produce paragraphs today).
    struct MixedDoc;

    impl Document for MixedDoc {
        fn block_at<'b>(
            &mut self,
            at: u64,
            _storage: &mut dyn Storage,
            buf: &'b mut [u8],
        ) -> Result<Option<super::super::Read<'b>>, super::super::DocError> {
            use super::super::{Block, ImageRef, Read, Text};
            let read = |block, next| {
                Some(Read {
                    block,
                    next,
                    ends_paragraph: false, // no blank spacers, so kinds are adjacent
                })
            };
            Ok(match at {
                0 => {
                    let s = b"A Heading";
                    buf[..s.len()].copy_from_slice(s);
                    let text = core::str::from_utf8(&buf[..s.len()]).unwrap();
                    read(
                        Block::Heading {
                            level: 1,
                            text: Text::plain(text),
                        },
                        1,
                    )
                }
                1 => read(Block::Rule, 2),
                2 => read(
                    Block::Image(ImageRef {
                        id: 7,
                        width: 100,
                        height: 60,
                    }),
                    3,
                ),
                3 => {
                    let s = b"body";
                    buf[..s.len()].copy_from_slice(s);
                    let text = core::str::from_utf8(&buf[..s.len()]).unwrap();
                    read(Block::Paragraph(Text::plain(text)), 4)
                }
                _ => None,
            })
        }
    }

    #[test]
    fn packs_headings_rules_and_images_with_their_own_kinds() {
        let mut storage = MemStorage::default();
        let mut p = Pager::open(Box::new(MixedDoc), 400, budget(20), &mut storage);
        p.resume(&mut storage, Position::default());

        let kinds: std::vec::Vec<&str> = (0..p.item_count())
            .map(|i| match p.item(i).unwrap() {
                PageItem::Line {
                    font: Font::Heading,
                    ..
                } => "heading",
                PageItem::Line {
                    font: Font::Body, ..
                } => "body",
                PageItem::Line { .. } => "line",
                PageItem::Image(_) => "image",
                PageItem::Rule => "rule",
            })
            .collect();
        assert_eq!(kinds, ["heading", "rule", "image", "body"]);
        assert!(p.at_end(), "the whole mixed document fits one page");
    }
}
