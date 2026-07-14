//! XHTML → structured blocks: turn EPUB content documents into the block
//! records the reader pages (see [`crate::doc::structured`]).
//!
//! This is deliberately *not* a DOM or an XML parser — the reader needs readable
//! prose with the little structure it renders, so this is a single streaming
//! pass that keeps text, turns block-level elements into [`Block`] boundaries
//! (paragraphs, headings, a rule for `<hr>`), turns inline emphasis
//! (`<b>`/`<i>`/`<em>`/`<code>`) into styled runs, drops every other inline tag
//! and the whole contents of `<head>`/`<script>`/`<style>`, and decodes
//! character entities. Pure: text in, block-record bytes out — no storage, no
//! zip, no rendering.
//!
//! The two decisions are split into extractors so text shape and text styling
//! stay separate: [`structure`] maps a tag to a block boundary, [`inline`] maps
//! it to an [`InlineStyle`] (with the nesting [`StyleStack`]), and [`tokenize`]
//! is the bare lexer both consult.
//!
//! [`Block`]: crate::doc::Block
//! [`InlineStyle`]: crate::doc::InlineStyle
//!
//! It is **streaming** ([`BlockEmitter`]) so the cache builder can feed it a
//! bounded window of freshly-inflated bytes at a time and never hold a whole
//! chapter in RAM (chapters reach 140 KB on the ~380 KB device). A token split
//! across two chunks (`<sp` … `an>`) is carried to the next `push`. The block
//! currently being built is likewise bounded: a paragraph longer than
//! [`MAX_BLOCK_TEXT`] is emitted as several `continues`-flagged records rather
//! than accumulated whole, so a giant `<p>` costs fixed scratch.
//!
//! Whitespace is normalised the way a browser collapses it: any run of source
//! whitespace becomes a single space, structure comes only from block-element
//! boundaries, and a `<br>` is a hard line break kept inside the block's text
//! (exactly what the paginator expects of a run). The tag/entity lexing lives
//! in [`tokenize`].

mod inline;
mod structure;
mod tokenize;

use alloc::string::String;
use alloc::vec::Vec;

use crate::doc::structured::{self, MAX_BLOCK_TEXT};
use crate::doc::InlineStyle;
use inline::StyleStack;
use structure::{BlockKind, SkipKind, Structure};
use tokenize::{entity_span, tag_span, RawTag};

/// A streaming XHTML-to-blocks converter. Feed it chunks with [`push`] and end
/// with [`finish`]; encoded block records are appended to the caller's buffer.
///
/// [`push`]: BlockEmitter::push
/// [`finish`]: BlockEmitter::finish
pub struct BlockEmitter {
    /// `Some` while inside an element whose text content is dropped.
    skip: Option<SkipKind>,
    /// The open inline-emphasis spans — the styling half of the parse, kept apart
    /// from the block text it decorates.
    styles: StyleStack,
    /// Input carried from a previous `push` that ended mid-token.
    carry: String,
    /// The block currently being accumulated.
    cur: CurBlock,
    /// Set if appending a record failed to allocate; the driver turns it into an
    /// `OutOfMemory` notice (mirroring the OPF parser) rather than panicking.
    error: Option<alloc::collections::TryReserveError>,
}

impl BlockEmitter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            skip: None,
            styles: StyleStack::default(),
            carry: String::new(),
            cur: CurBlock::new(BlockKind::Paragraph),
            error: None,
        }
    }

    /// Feed one chunk of XHTML, appending any completed block records to `out`. A
    /// tag or entity cut by the chunk boundary is buffered until the next `push`.
    pub fn push(&mut self, chunk: &str, out: &mut Vec<u8>) {
        self.carry.push_str(chunk);
        let buf = core::mem::take(&mut self.carry);
        let consumed = self.run(&buf, out, false);
        // Keep the unconsumed tail (an incomplete token) for next time.
        self.carry = buf[consumed..].into();
        // An unterminated `<`/`&` (never-closing tag, binary junk) must not grow
        // the carry without bound: past the cap, emit it as literal text.
        if self.carry.len() > MAX_CARRY {
            let stuck = core::mem::take(&mut self.carry);
            if self.skip.is_none() {
                self.push_text(&stuck, out);
            }
        }
    }

    /// Flush any buffered input and the final open block at end of document; a
    /// still-incomplete token is treated as complete (best effort on a truncated
    /// document).
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        let buf = core::mem::take(&mut self.carry);
        self.run(&buf, out, true);
        self.flush_block(out);
    }

    /// Whether a record append ran out of heap during decoding.
    #[must_use]
    pub fn out_of_memory(&self) -> bool {
        self.error.is_some()
    }

    /// Process `s`, returning the number of bytes consumed. With `is_final`
    /// false, stop before a token not yet fully present so the caller can carry
    /// it; with `is_final` true, consume everything.
    fn run(&mut self, s: &str, out: &mut Vec<u8>, is_final: bool) -> usize {
        let mut rest = s;
        let mut consumed = 0;
        while !rest.is_empty() {
            let next = rest.find(['<', '&']).unwrap_or(rest.len());
            if next > 0 {
                if self.skip.is_none() {
                    self.push_text(&rest[..next], out);
                }
                consumed += next;
                rest = &rest[next..];
                continue;
            }
            let span = if rest.as_bytes()[0] == b'<' {
                match tag_span(rest, is_final) {
                    Some((len, tag)) => {
                        self.apply_tag(tag, out);
                        len
                    }
                    None => break, // incomplete tag: wait for more input
                }
            } else {
                match entity_span(rest, is_final) {
                    Some((len, decoded)) => {
                        if self.skip.is_none() {
                            match decoded {
                                Some(ch) => self.push_char(ch, out),
                                None => self.push_text(&rest[..len], out),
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

    fn apply_tag(&mut self, tag: RawTag, out: &mut Vec<u8>) {
        let RawTag::Element { name, closing } = tag else {
            return; // comment / doctype / PI: nothing
        };
        // Inside a skipped element only its own close tag matters.
        if let Some(open) = self.skip {
            if closing && name.eq_ignore_ascii_case(open.name()) {
                self.skip = None;
            }
            return;
        }
        match structure::classify(name, closing) {
            Structure::Skip(kind) => self.skip = Some(kind),
            // A block boundary (open or close) ends the current block and sets
            // the kind of the next one; the writer drops an empty block. Emphasis
            // never crosses the boundary, so any still-open inline span is closed.
            Structure::Block(kind) => {
                self.flush_block(out);
                self.styles.clear();
                self.cur.kind = kind;
            }
            Structure::Rule => {
                self.flush_block(out);
                self.styles.clear();
                self.emit_rule(out);
                self.cur.kind = BlockKind::Paragraph;
            }
            Structure::LineBreak => {
                self.cur.newline = true;
                self.cur.pending_style = self.styles.current();
            }
            // Not a block: an inline-style tag switches emphasis on/off; anything
            // else (an unknown or purely inline element) contributes nothing.
            Structure::NotStructural => {
                if let Some(style) = inline::style_of(name) {
                    if closing {
                        self.styles.pop(style);
                    } else {
                        self.styles.push(style);
                    }
                }
            }
        }
    }

    fn push_text(&mut self, text: &str, out: &mut Vec<u8>) {
        for ch in text.chars() {
            self.push_char(ch, out);
        }
    }

    fn push_char(&mut self, ch: char, out: &mut Vec<u8>) {
        if ch.is_whitespace() {
            // A pending hard break wins over a collapsed space. Remember the
            // emphasis in force *here*, so the separator stays in the run it
            // follows — a space between `</b>` and the next word is not bold.
            if !self.cur.newline {
                self.cur.space = true;
                self.cur.pending_style = self.styles.current();
            }
            return;
        }
        // Flush the pending break/space (in its own emphasis) before the visible
        // char — but never as a leading one (nothing visible emitted yet).
        if self.cur.started {
            if self.cur.newline {
                self.append('\n', self.cur.pending_style, out);
            } else if self.cur.space {
                self.append(' ', self.cur.pending_style, out);
            }
        }
        self.cur.space = false;
        self.cur.newline = false;
        self.append(ch, self.styles.current(), out);
        self.cur.started = true;
    }

    /// Append one styled char to the current block, splitting off a `continues`
    /// record once the block reaches the size cap so its live text stays bounded.
    fn append(&mut self, ch: char, style: InlineStyle, out: &mut Vec<u8>) {
        // Grow the (capped) block buffer fallibly, so a push on the constrained
        // device surfaces an OOM notice rather than panicking (`String::push`
        // cannot fail gracefully). The buffer never exceeds one char past the
        // cap before `split` drains it, so this reserves a fixed small size.
        if self.cur.text.capacity() < MAX_BLOCK_TEXT + MAX_CHAR {
            let want = (MAX_BLOCK_TEXT + MAX_CHAR).saturating_sub(self.cur.text.len());
            if let Err(e) = self.cur.text.try_reserve(want) {
                self.error = Some(e);
                return;
            }
        }
        // Open a new run at this offset if the emphasis just changed (the styling
        // recorded alongside — not inside — the text).
        self.record_mark(style);
        self.cur.text.push(ch);
        if self.cur.text.len() >= MAX_BLOCK_TEXT {
            self.split(out);
        }
    }

    /// Note a style boundary at the current text offset when the emphasis differs
    /// from the run in progress. Coalesced (no boundary when unchanged) and capped
    /// at [`MAX_MARKS`], so a style change per character can't grow the mark list
    /// without bound — past the cap the boundary is dropped and the prior run's
    /// style bleeds, a graceful loss only pathological markup reaches.
    fn record_mark(&mut self, style: InlineStyle) {
        if self.cur.marks.last().map(|&(_, s)| s) == Some(style) {
            return;
        }
        if self.cur.marks.len() >= MAX_MARKS {
            return;
        }
        let at = self.cur.text.len() as u32;
        match self.cur.marks.try_reserve(1) {
            Ok(()) => {
                self.cur.marks.push((at, style));
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Emit the accumulated text as a non-final (`continues`) record and keep the
    /// remainder, so an over-long block spans several records without ever
    /// holding more than one record's worth of text.
    fn split(&mut self, out: &mut Vec<u8>) {
        let (cut, keep) = self.split_point();
        if cut == 0 {
            return; // nothing splittable yet (should not happen at the cap)
        }
        // Rebase the style marks around the same seam as the text: the emitted
        // head keeps marks before `cut`; the retained tail re-bases marks past
        // `keep` to zero and leads with the style in force at the seam.
        let tail_marks = self.tail_marks(keep);
        let tail = self.cur.text.split_off(keep);
        self.cur.text.truncate(cut);
        self.cur.marks.retain(|&(at, _)| (at as usize) < cut);
        self.emit_current(true, out);
        self.cur.text = tail;
        self.cur.marks = tail_marks;
        self.cur.started = !self.cur.text.is_empty();
    }

    /// Build the retained tail's style marks after a [`split`] at `keep`: the
    /// style active at the seam (as the leading `(0, …)` mark) followed by every
    /// original mark past `keep`, re-based to the tail's start.
    ///
    /// [`split`]: Self::split
    fn tail_marks(&mut self, keep: usize) -> Vec<(u32, InlineStyle)> {
        let mut marks = Vec::new();
        if let Err(e) = marks.try_reserve(MAX_MARKS + 1) {
            // Degrade to unstyled tail rather than panic; `run_bounds` reads empty
            // marks as one PLAIN run.
            self.error = Some(e);
            return marks;
        }
        marks.push((0, self.style_at(keep)));
        for &(at, style) in &self.cur.marks {
            if (at as usize) > keep {
                marks.push((at - keep as u32, style));
            }
        }
        marks
    }

    /// The run style in force at byte `offset` — the last mark at or before it.
    fn style_at(&self, offset: usize) -> InlineStyle {
        self.cur
            .marks
            .iter()
            .take_while(|&&(at, _)| (at as usize) <= offset)
            .last()
            .map_or(InlineStyle::PLAIN, |&(_, style)| style)
    }

    /// The byte index to cut the current text at, and where the remainder
    /// resumes — the last whitespace (dropped at the seam) so a word is not
    /// broken, or a hard char-boundary cut for a single over-long word.
    fn split_point(&self) -> (usize, usize) {
        let text = &self.cur.text;
        match text.char_indices().rev().find(|(_, c)| c.is_whitespace()) {
            Some((i, c)) if i > 0 => (i, i + c.len_utf8()),
            _ => {
                let mut j = MAX_BLOCK_TEXT.min(text.len());
                while j > 0 && !text.is_char_boundary(j) {
                    j -= 1;
                }
                (j, j)
            }
        }
    }

    /// Emit the current block if it has visible text, then reset for the next.
    fn flush_block(&mut self, out: &mut Vec<u8>) {
        if self.cur.started {
            self.emit_current(false, out);
        }
        self.cur.text.clear();
        self.cur.marks.clear();
        self.cur.started = false;
        self.cur.space = false;
        self.cur.newline = false;
    }

    fn emit_current(&mut self, continues: bool, out: &mut Vec<u8>) {
        let res = match self.cur.kind {
            BlockKind::Paragraph => {
                structured::write_paragraph(out, &self.cur.text, &self.cur.marks, continues)
            }
            BlockKind::Heading(level) => {
                structured::write_heading(out, level, &self.cur.text, &self.cur.marks, continues)
            }
        };
        if let Err(e) = res {
            self.error = Some(e);
        }
    }

    fn emit_rule(&mut self, out: &mut Vec<u8>) {
        if let Err(e) = structured::write_rule(out) {
            self.error = Some(e);
        }
    }
}

impl Default for BlockEmitter {
    fn default() -> Self {
        Self::new()
    }
}

/// Longest input tail buffered while waiting for a token to close. A real tag or
/// entity is far shorter; the cap only bounds memory against malformed input
/// with a never-closing `<` or `&`.
const MAX_CARRY: usize = 8192;

/// Bytes in the widest UTF-8 char, the headroom [`BlockEmitter::append`] keeps
/// past the block cap so one more push never reallocates.
const MAX_CHAR: usize = 4;

/// Most style boundaries one in-flight block keeps — twice
/// [`MAX_RUNS`](crate::doc::MAX_RUNS), enough headroom that a record's runs are
/// clamped by the writer, not lost here, while still bounding the mark list
/// against markup that flips emphasis on every character.
const MAX_MARKS: usize = 2 * crate::doc::MAX_RUNS;

/// The block currently being accumulated: its kind, its collapsed text with the
/// inline-style boundaries over it, and the pending-whitespace state that
/// collapses source spacing within it.
struct CurBlock {
    kind: BlockKind,
    /// Accumulated run text, kept at or under `MAX_BLOCK_TEXT` by [`split`].
    ///
    /// [`split`]: BlockEmitter::split
    text: String,
    /// Inline-style boundaries over `text`: `(byte offset, style from here on)`,
    /// coalesced and capped at [`MAX_MARKS`]. The styling kept beside the text,
    /// not woven into it, so the whitespace/split logic stays text-only.
    marks: Vec<(u32, InlineStyle)>,
    /// A collapsed space is pending before the next visible char.
    space: bool,
    /// A `<br>` hard break is pending before the next visible char.
    newline: bool,
    /// The emphasis in force when the pending space/break was seen — so a
    /// separator is styled by the run it follows, not the one it precedes.
    pending_style: InlineStyle,
    /// Some visible char has been emitted (leading breaks/spaces are swallowed).
    started: bool,
}

impl CurBlock {
    fn new(kind: BlockKind) -> Self {
        Self {
            kind,
            text: String::new(),
            marks: Vec::new(),
            space: false,
            newline: false,
            pending_style: InlineStyle::PLAIN,
            started: false,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::{String, ToString};
    use std::vec::Vec;

    use super::*;
    use crate::doc::structured::StructuredDocument;
    use crate::doc::{Block, Document};
    use crate::test_support::MemStorage;

    /// One decoded block, flattened for asserting.
    #[derive(Debug, PartialEq, Eq)]
    struct Blk {
        kind: &'static str,
        text: String,
    }

    /// Run the emitter over `input` (as one chunk) and decode the records back
    /// into blocks — the round trip the reader actually performs.
    fn blocks(input: &str) -> Vec<Blk> {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(input, &mut out);
        emitter.finish(&mut out);
        assert!(!emitter.out_of_memory(), "emitter must not OOM in tests");
        decode(&out)
    }

    /// Decode a record buffer via the real [`StructuredDocument`].
    fn decode(bytes: &[u8]) -> Vec<Blk> {
        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", bytes);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut out = Vec::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, &mut storage, &mut buf).unwrap() {
            let (kind, text): (&'static str, String) = match &read.block {
                Block::Paragraph(t) => ("p", t.runs.iter().map(|r| r.text).collect()),
                Block::Heading { level, text } => {
                    let k = match level {
                        1 => "h1",
                        2 => "h2",
                        _ => "h",
                    };
                    (k, text.runs.iter().map(|r| r.text).collect())
                }
                Block::Rule => ("rule", String::new()),
                _ => ("other", String::new()),
            };
            out.push(Blk { kind, text });
            at = read.next;
        }
        out
    }

    fn blk(kind: &'static str, text: &str) -> Blk {
        Blk {
            kind,
            text: text.to_string(),
        }
    }

    #[test]
    fn drops_inline_tags_and_keeps_text() {
        assert_eq!(
            blocks("<p>Hello <em>world</em>.</p>"),
            std::vec![blk("p", "Hello world.")]
        );
    }

    #[test]
    fn each_paragraph_is_its_own_block() {
        assert_eq!(
            blocks("<p>First para.</p><p>Second para.</p>"),
            std::vec![blk("p", "First para."), blk("p", "Second para.")]
        );
    }

    #[test]
    fn br_is_a_single_line_break_within_a_block() {
        assert_eq!(
            blocks("line one<br/>line two"),
            std::vec![blk("p", "line one\nline two")]
        );
    }

    #[test]
    fn collapses_source_whitespace_to_single_spaces() {
        assert_eq!(
            blocks("<p>lots\n   of\t\twhitespace</p>"),
            std::vec![blk("p", "lots of whitespace")]
        );
    }

    #[test]
    fn drops_head_script_and_style_content() {
        let html = "<html><head><title>T</title><style>p{color:red}</style>\
            </head><body><script>alert(1)</script><p>Body only.</p></body></html>";
        assert_eq!(blocks(html), std::vec![blk("p", "Body only.")]);
    }

    #[test]
    fn decodes_named_and_numeric_entities() {
        let html = "<p>Tom &amp; Jerry &#8212; &#x2018;hi&#x2019; &lt;3</p>";
        assert_eq!(
            blocks(html),
            std::vec![blk("p", "Tom & Jerry \u{2014} \u{2018}hi\u{2019} <3")]
        );
    }

    #[test]
    fn unknown_entity_is_left_literal() {
        assert_eq!(
            blocks("a &frobnicate; b"),
            std::vec![blk("p", "a &frobnicate; b")]
        );
        assert_eq!(
            blocks("bare & ampersand"),
            std::vec![blk("p", "bare & ampersand")]
        );
    }

    #[test]
    fn skips_comments_doctype_and_pi() {
        let html = "<?xml version=\"1.0\"?><!DOCTYPE html><!-- a > b comment -->\
            <p>Visible.</p>";
        assert_eq!(blocks(html), std::vec![blk("p", "Visible.")]);
    }

    #[test]
    fn headings_become_heading_blocks_and_list_items_paragraphs() {
        assert_eq!(
            blocks("<h1>Title</h1><ul><li>one</li><li>two</li></ul>"),
            std::vec![blk("h1", "Title"), blk("p", "one"), blk("p", "two")]
        );
    }

    #[test]
    fn heading_level_is_carried_through() {
        assert_eq!(
            blocks("<h2>Subsection</h2><p>body</p>"),
            std::vec![blk("h2", "Subsection"), blk("p", "body")]
        );
    }

    #[test]
    fn hr_becomes_a_rule_block() {
        assert_eq!(
            blocks("<p>above</p><hr/><p>below</p>"),
            std::vec![blk("p", "above"), blk("rule", ""), blk("p", "below")]
        );
    }

    #[test]
    fn leading_and_trailing_whitespace_is_trimmed() {
        assert_eq!(
            blocks("\n\n  <p>  centered content  </p>  \n"),
            std::vec![blk("p", "centered content")]
        );
    }

    #[test]
    fn empty_or_markup_only_yields_no_blocks() {
        assert!(blocks("").is_empty());
        assert!(blocks("<html><head></head><body></body></html>").is_empty());
    }

    #[test]
    fn unterminated_tag_or_entity_does_not_panic() {
        assert_eq!(blocks("<p>text<span"), std::vec![blk("p", "text")]);
        assert_eq!(blocks("text &#x"), std::vec![blk("p", "text &#x")]);
    }

    #[test]
    fn a_paragraph_longer_than_the_cap_splits_into_continuation_records() {
        // Distinct words so a rejoin is unambiguous; long enough to exceed the
        // record cap several times over.
        let body: String = (0..2000).map(|i| std::format!("word{i} ")).collect();
        let html = std::format!("<p>{}</p>", body.trim_end());
        let got = blocks(&html);
        assert!(got.len() > 1, "an over-long paragraph must split");
        assert!(
            got.iter().all(|b| b.kind == "p"),
            "all pieces are paragraphs"
        );
        // No word is lost or broken: rejoining the pieces reproduces the source.
        let joined: String = got
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            joined.split_whitespace().collect::<Vec<_>>(),
            body.split_whitespace().collect::<Vec<_>>()
        );
    }

    /// Feed the document one byte at a time: a token split across every possible
    /// boundary must still decode identically to the one-shot path.
    #[test]
    fn streaming_byte_by_byte_matches_whole() {
        let html = "<h1>Ch. 1</h1><p>Tom &amp; Jerry ran<br/>away &#8212; fast.</p>";
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        for ch in html.chars() {
            let mut buf = [0u8; 4];
            emitter.push(ch.encode_utf8(&mut buf), &mut out);
        }
        emitter.finish(&mut out);
        assert_eq!(
            decode(&out),
            std::vec![
                blk("h1", "Ch. 1"),
                blk("p", "Tom & Jerry ran\naway \u{2014} fast.")
            ]
        );
    }

    /// A tag and an entity split across chunk boundaries are carried, not
    /// corrupted.
    #[test]
    fn token_split_across_chunks_is_carried() {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push("<p>a &amp", &mut out); // entity split here
        emitter.push("; b</p", &mut out); // and the closing tag split here
        emitter.push(">", &mut out);
        emitter.finish(&mut out);
        assert_eq!(decode(&out), std::vec![blk("p", "a & b")]);
    }

    /// Decode `input` into each block's `(text, style)` runs — the styling the
    /// round trip preserves, which [`decode`] flattens away.
    fn styled(input: &str) -> Vec<Vec<(String, crate::doc::InlineStyle)>> {
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push(input, &mut out);
        emitter.finish(&mut out);
        assert!(!emitter.out_of_memory(), "emitter must not OOM in tests");

        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", &out);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut blocks = Vec::new();
        let mut at = 0u64;
        let mut buf = std::vec![0u8; 8192];
        while let Some(read) = doc.block_at(at, &mut storage, &mut buf).unwrap() {
            if let Some(text) = read.block.text() {
                blocks.push(
                    text.runs
                        .iter()
                        .map(|r| (r.text.to_string(), r.style))
                        .collect(),
                );
            }
            at = read.next;
        }
        blocks
    }

    fn run(text: &str, style: crate::doc::InlineStyle) -> (String, crate::doc::InlineStyle) {
        (text.to_string(), style)
    }

    #[test]
    fn inline_emphasis_becomes_styled_runs() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled("<p>plain <b>bold</b> and <em>italic</em>.</p>"),
            std::vec![std::vec![
                run("plain ", InlineStyle::PLAIN),
                run("bold", InlineStyle::BOLD),
                run(" and ", InlineStyle::PLAIN),
                run("italic", InlineStyle::ITALIC),
                run(".", InlineStyle::PLAIN),
            ]]
        );
    }

    #[test]
    fn nested_emphasis_combines_flags() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled("<p><strong>b<em>bi</em></strong></p>"),
            std::vec![std::vec![
                run("b", InlineStyle::BOLD),
                run("bi", InlineStyle::BOLD.with(InlineStyle::ITALIC)),
            ]]
        );
    }

    #[test]
    fn emphasis_does_not_cross_a_paragraph_boundary() {
        use crate::doc::InlineStyle;
        // An unclosed `<b>` must not bleed bold into the following paragraph.
        assert_eq!(
            styled("<p><b>bold</p><p>plain</p>"),
            std::vec![
                std::vec![run("bold", InlineStyle::BOLD)],
                std::vec![run("plain", InlineStyle::PLAIN)],
            ]
        );
    }

    #[test]
    fn a_wholly_plain_paragraph_is_a_single_run() {
        use crate::doc::InlineStyle;
        assert_eq!(
            styled("<p>nothing special here</p>"),
            std::vec![std::vec![run("nothing special here", InlineStyle::PLAIN)]]
        );
    }

    #[test]
    fn emphasis_split_across_chunks_still_styles() {
        use crate::doc::InlineStyle;
        // The `<strong>` open tag is cut by the chunk boundary; the run it opens
        // must still come out bold.
        let mut emitter = BlockEmitter::new();
        let mut out = Vec::new();
        emitter.push("<p>a <stro", &mut out);
        emitter.push("ng>b</strong> c</p>", &mut out);
        emitter.finish(&mut out);

        let mut storage = MemStorage::default();
        storage.seed("/c.fbk", &out);
        let mut doc = StructuredDocument::new("/c.fbk".to_string());
        let mut buf = std::vec![0u8; 8192];
        let read = doc.block_at(0, &mut storage, &mut buf).unwrap().unwrap();
        let runs: Vec<_> = read
            .block
            .text()
            .unwrap()
            .runs
            .iter()
            .map(|r| (r.text.to_string(), r.style))
            .collect();
        assert_eq!(
            runs,
            std::vec![
                run("a ", InlineStyle::PLAIN),
                run("b", InlineStyle::BOLD),
                run(" c", InlineStyle::PLAIN),
            ]
        );
    }

    #[test]
    fn emphasis_survives_a_block_that_splits_at_the_record_cap() {
        use crate::doc::InlineStyle;
        // A paragraph longer than MAX_BLOCK_TEXT forces a mid-block record split;
        // a bold word placed *past* the cap must keep its style through the mark
        // re-basing that split performs on the retained tail.
        let filler: String = (0..1500).map(|i| std::format!("word{i} ")).collect();
        let html = std::format!("<p>{filler}<b>BOLDNEEDLE</b> {filler}</p>");
        let blocks = styled(&html);
        assert!(
            blocks.len() > 1,
            "an over-long paragraph must split records"
        );

        let all_runs: Vec<_> = blocks.into_iter().flatten().collect();
        // The bold word is present, exactly once, and bold.
        let bold_needles: Vec<_> = all_runs
            .iter()
            .filter(|(text, style)| text.contains("BOLDNEEDLE") && *style == InlineStyle::BOLD)
            .collect();
        assert_eq!(
            bold_needles.len(),
            1,
            "the bold word survives the split as a single bold run: {bold_needles:?}"
        );
        // Nothing bled: no plain run wrongly carries the needle, and no other run
        // became bold.
        assert!(
            all_runs
                .iter()
                .all(|(text, style)| (*style == InlineStyle::BOLD) == text.contains("BOLDNEEDLE")),
            "bold is confined to the needle: {all_runs:?}"
        );
    }
}
